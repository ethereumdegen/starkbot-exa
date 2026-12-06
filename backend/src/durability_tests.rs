//! Durability and operations: queued inputs are not starved by blocked sessions, the
//! heartbeat survives a busy writer and records a lost lease as a failure, an exhausted
//! budget ends runs and refuses requeues, retention and the idle WAL checkpoint, shutdown
//! drain, and reusing a revoked secret's name.
use crate::{
    auth_tests::Auth,
    db,
    exec_tests::Exec,
    scheduler::{self, Stop},
    storage,
};
use axum::http::StatusCode;
use serde_json::json;
use starkbot_agent::RunOutcome;
use starkbot_core::{Policy, RunStatus};
use std::time::Duration;
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

const EXPIRED: &str = "2000-01-01T00:00:00.000000Z";

async fn pending_input(x: &Exec, session: Uuid) -> Uuid {
    let id = Uuid::new_v4();
    let p = &x.principal;
    sqlx::query("INSERT INTO pending_inputs(id,session_id,user_id,user_version,credential_id,credential_kind,message,created_at) VALUES($1,$2,$3,$4,$5,$6,'queued work',$7)")
        .bind(db::id(id)).bind(db::id(session)).bind(db::id(p.user_id)).bind(p.user_version)
        .bind(db::id(p.credential_id)).bind(&p.credential_kind).bind(db::ts(db::now()))
        .execute(&x.f.state.db.writer).await.unwrap();
    id
}
async fn run_row(x: &Exec, run: Uuid) -> (String, Option<String>) {
    sqlx::query_as("SELECT status,error FROM runs WHERE id=$1").bind(db::id(run)).fetch_one(&x.f.state.db.reader).await.unwrap()
}
async fn end_reason(x: &Exec, run: Uuid) -> Option<String> {
    sqlx::query_scalar("SELECT json_extract(data,'$.reason') FROM events WHERE run_id=$1 AND kind='run_end' ORDER BY id DESC LIMIT 1")
        .bind(db::id(run)).fetch_one(&x.f.state.db.reader).await.unwrap()
}
async fn exhaust_budget(x: &Exec, run: Uuid) {
    x.exec("UPDATE settings SET budget='{\"monthly_token_limit\":100}'", &[]).await;
    x.exec("UPDATE runs SET usage='{\"input_tokens\":60,\"output_tokens\":40}' WHERE id=$1", &[&run.to_string()]).await;
}

#[tokio::test]
async fn sessions_with_unresolved_effects_do_not_starve_other_queued_inputs() {
    let x = Exec::new().await;
    // 4 sessions, each blocked by an indeterminate remote effect, with 25 queued inputs
    // each: 100 blocked inputs at the head of the queue.
    for _ in 0..4 {
        let session = x.session(Policy::requested()).await;
        let run = x.ended_run(session, "failed").await;
        sqlx::query("INSERT INTO tool_invocations(run_id,call_id,call,digest,permission,state,fence,created_at) VALUES($1,'c1','{}','d','write','indeterminate',1,$2)")
            .bind(db::id(run)).bind(db::ts(db::now())).execute(&x.f.state.db.writer).await.unwrap();
        for _ in 0..25 {
            pending_input(&x, session).await;
        }
    }
    tokio::time::sleep(Duration::from_millis(2)).await;
    let free = x.session(Policy::requested()).await;
    let input = pending_input(&x, free).await;
    let (claimed, fence) = scheduler::claim(&x.f.state).await.unwrap().expect("the unblocked session's input runs");
    assert_eq!(claimed.id, free);
    let consumed: (String, Option<String>) = sqlx::query_as("SELECT status,run_id FROM pending_inputs WHERE id=$1")
        .bind(db::id(input)).fetch_one(&x.f.state.db.reader).await.unwrap();
    assert_eq!(consumed, ("consumed".into(), Some(fence.run_id.to_string())));
    let blocked: i64 = sqlx::query_scalar("SELECT count(*) FROM pending_inputs WHERE status='pending'").fetch_one(&x.f.state.db.reader).await.unwrap();
    assert_eq!(blocked, 100, "blocked sessions keep their inputs queued");
}

#[tokio::test]
async fn the_heartbeat_waits_for_a_busy_writer_instead_of_cancelling_the_run() {
    let x = Exec::new().await;
    let session = x.session(Policy::requested()).await;
    let (runtime, run) = x.runtime(session).await;
    let cancel = CancellationToken::new();
    let heartbeat = scheduler::heartbeat(runtime.fence.clone(), cancel.clone(), x.f.state.shutdown.clone());
    // A long write transaction (a large command, a slow fsync) holds the single writer
    // for longer than the old 3-second renewal timeout.
    let held = x.f.state.db.write().await.unwrap();
    tokio::time::sleep(Duration::from_millis(4500)).await;
    held.rollback().await.unwrap();
    tokio::time::sleep(Duration::from_millis(2500)).await;
    assert!(!cancel.is_cancelled(), "a renewal waiting on the writer is not a lost lease");
    assert_eq!(heartbeat.stop().await, None);
    runtime.fence.check().await.expect("the lease is still held");
    assert_eq!(run_row(&x, run).await.0, "running");
}

#[tokio::test]
async fn a_lost_lease_fails_the_run_with_a_reason() {
    let x = Exec::new().await;
    let session = x.session(Policy::requested()).await;
    let (runtime, run) = x.runtime(session).await;
    let fence = runtime.fence.clone();
    x.exec("UPDATE scheduler_lease SET expires_at=$1", &[EXPIRED]).await;
    let cancel = CancellationToken::new();
    let heartbeat = scheduler::heartbeat(fence.clone(), cancel.clone(), x.f.state.shutdown.clone());
    tokio::time::timeout(Duration::from_secs(5), cancel.cancelled()).await.expect("a lost lease stops the run");
    assert_eq!(heartbeat.stop().await, Some(Stop::LeaseLost));
    assert!(scheduler::fail_lost_lease(&x.f.state, session, &fence).await.unwrap());
    let (status, error) = run_row(&x, run).await;
    assert_eq!(status, "failed", "never a plain cancellation");
    assert!(error.as_deref().unwrap().starts_with("lease lost: "), "{error:?}");
    assert_eq!(end_reason(&x, run).await.as_deref(), Some("lease_lost"));
    let holder: Option<String> = sqlx::query_scalar("SELECT holder FROM scheduler_lease").fetch_one(&x.f.state.db.reader).await.unwrap();
    assert!(holder.is_none(), "the lease is free");

    // Another claim took the lease over: that holder owns the run, nothing is recorded.
    let other = x.session(Policy::requested()).await;
    let (stale, other_run) = x.runtime(other).await;
    x.exec("UPDATE scheduler_lease SET expires_at=$1", &[EXPIRED]).await;
    let _current = x.claim(other, other_run).await;
    assert!(!scheduler::fail_lost_lease(&x.f.state, other, &stale.fence).await.unwrap());
    assert_eq!(run_row(&x, other_run).await.0, "running");
}

#[tokio::test]
async fn an_exhausted_budget_fails_the_run_rejects_queued_inputs_and_refuses_requeues() {
    let x = Exec::new().await;
    let session = x.session(Policy::requested()).await;
    let (runtime, run) = x.runtime(session).await;
    let waiting = x.session(Policy::requested()).await;
    let input = pending_input(&x, waiting).await;
    exhaust_budget(&x, run).await;
    // The next model turn's effect check fails mid-run.
    let error = runtime.fence.effect_check().await.unwrap_err();
    scheduler::finish(&x.f.state, session, &runtime.fence, Err(error), false).await.unwrap();
    let (status, error) = run_row(&x, run).await;
    assert_eq!(status, "failed", "not parked awaiting input");
    assert!(error.as_deref().unwrap().starts_with("budget_exhausted: "), "{error:?}");
    assert_eq!(end_reason(&x, run).await.as_deref(), Some("budget_exhausted"));
    // The queued input is rejected with the reason instead of waiting silently.
    assert!(scheduler::claim(&x.f.state).await.unwrap().is_none());
    let status: String = sqlx::query_scalar("SELECT status FROM pending_inputs WHERE id=$1").bind(db::id(input)).fetch_one(&x.f.state.db.reader).await.unwrap();
    assert_eq!(status, "rejected");
    let notices: i64 = sqlx::query_scalar("SELECT count(*) FROM realtime_events WHERE kind='session.input_rejected' AND json_extract(data,'$.reason')='budget_exhausted'")
        .fetch_one(&x.f.state.db.reader).await.unwrap();
    assert_eq!(notices, 2, "bot and session streams");

    // A run parked before the budget ran out cannot be steered back into the queue.
    x.exec("UPDATE settings SET budget='{\"monthly_token_limit\":null}'", &[]).await;
    let parked_session = x.session(Policy::requested()).await;
    let (parked, parked_run) = x.runtime(parked_session).await;
    let outcome = Ok(RunOutcome { status: RunStatus::AwaitingInput, final_text: String::new(), error: None });
    scheduler::finish(&x.f.state, parked_session, &parked.fence, outcome, false).await.unwrap();
    assert_eq!(run_row(&x, parked_run).await.0, "awaiting_input");
    exhaust_budget(&x, run).await;
    let steer = format!("/api/v3/bots/{}/runs/{parked_run}/steer", x.bot);
    let (status, body) = x.api("POST", &steer, Auth::Browser(&x.admin), Some(json!({"message":"go on"}))).await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
    assert_eq!(body["error"]["code"], "budget_exhausted");
    assert_eq!(run_row(&x, parked_run).await.0, "awaiting_input");
    assert_eq!(x.count("SELECT count(*) FROM steering WHERE run_id=$1", parked_run).await, 0, "nothing was recorded");
}

#[tokio::test]
async fn an_exhausted_budget_rejects_the_steering_a_finished_run_would_have_continued_with() {
    let x = Exec::new().await;
    let session = x.session(Policy::requested()).await;
    let (runtime, run) = x.runtime(session).await;
    // Steering arrived while the run finished: it would be requeued to consume it.
    x.exec("INSERT INTO steering(run_id,message,created_at) VALUES($1,'one more thing',$2)", &[run.to_string().as_str(), db::ts(db::now()).as_str()]).await;
    exhaust_budget(&x, run).await;
    let outcome = Ok(RunOutcome { status: RunStatus::Succeeded, final_text: "done".into(), error: None });
    scheduler::finish(&x.f.state, session, &runtime.fence, outcome, false).await.unwrap();
    assert_eq!(run_row(&x, run).await.0, "failed");
    assert_eq!(end_reason(&x, run).await.as_deref(), Some("budget_exhausted"));
    assert_eq!(x.count("SELECT count(*) FROM steering WHERE run_id=$1 AND NOT consumed", run).await, 0, "no steering is left pending");
    assert_eq!(x.count("SELECT count(*) FROM events WHERE run_id=$1 AND kind='steering_rejected' AND json_extract(data,'$.reason')='budget_exhausted'", run).await, 1);
    let notices: i64 = sqlx::query_scalar("SELECT count(*) FROM realtime_events WHERE kind='session.input_rejected' AND json_extract(data,'$.steering_ids[0]') IS NOT NULL")
        .fetch_one(&x.f.state.db.reader).await.unwrap();
    assert_eq!(notices, 2, "bot and session streams");
}

#[tokio::test]
async fn retention_prunes_expired_and_old_rows_and_keeps_audit() {
    let x = Exec::new().await;
    let now = db::now();
    let old = |days: i64| db::ts(now - chrono::Duration::days(days));
    let user: String = sqlx::query_scalar("SELECT id FROM users LIMIT 1").fetch_one(&x.f.state.db.reader).await.unwrap();
    let w = &x.f.state.db.writer;
    for (expires, token) in [(EXPIRED.to_owned(), "expired"), (db::ts(now + chrono::Duration::days(1)), "live")] {
        sqlx::query("INSERT INTO auth_sessions(id,user_id,token_hash,csrf_hash,expires_at,created_at) VALUES($1,$2,$3,'c',$4,$5)")
            .bind(db::id(Uuid::new_v4())).bind(&user).bind(token).bind(&expires).bind(old(40)).execute(w).await.unwrap();
    }
    // More old receipts than one batch: retention loops in short transactions.
    for (count, age) in [(1201, 31), (3, 29)] {
        for _ in 0..count {
            sqlx::query("INSERT INTO command_receipts(actor_id,command_id,request_digest,result,created_at) VALUES($1,$2,'d','{}',$3)")
                .bind(&user).bind(Uuid::new_v4().to_string()).bind(old(age)).execute(w).await.unwrap();
        }
    }
    let session = x.session(Policy::requested()).await;
    let finished = x.ended_run(session, "succeeded").await;
    let (_, running) = x.runtime(x.session(Policy::requested()).await).await;
    for (run, kind, age) in [(finished, "text_delta", 8), (finished, "text_delta", 6), (finished, "run_end", 8), (running, "text_delta", 8)] {
        sqlx::query("INSERT INTO events(run_id,kind,data,created_at) VALUES($1,$2,'{\"text\":\"x\"}',$3)")
            .bind(db::id(run)).bind(kind).bind(old(age)).execute(w).await.unwrap();
    }
    sqlx::query("INSERT INTO verification(id,identifier,code_hash,expires_at) VALUES('v1','a@example.com','h','2000-01-01T00:00:00Z')").execute(w).await.unwrap();
    sqlx::query("INSERT INTO audit_log(user_id,action,resource_id,data,created_at) VALUES($1,'old','r','{}',$2)").bind(&user).bind(old(400)).execute(w).await.unwrap();
    let audit: i64 = sqlx::query_scalar("SELECT count(*) FROM audit_log").fetch_one(&x.f.state.db.reader).await.unwrap();

    let retained = storage::retain(&x.f.state, now).await.unwrap();
    assert!(retained.auth_sessions >= 1 && retained.futureauth_verifications >= 1, "{retained:?}");
    assert_eq!((retained.command_receipts, retained.text_deltas), (1201, 1), "{retained:?}");
    let reader = &x.f.state.db.reader;
    let count = |sql: &'static str| async move { sqlx::query_scalar::<_, i64>(sql).fetch_one(reader).await.unwrap() };
    assert_eq!(count("SELECT count(*) FROM auth_sessions WHERE token_hash IN ('expired','live')").await, 1);
    assert_eq!(count("SELECT count(*) FROM command_receipts").await, 3);
    assert_eq!(count("SELECT count(*) FROM verification WHERE id='v1'").await, 0);
    assert_eq!(count("SELECT count(*) FROM audit_log").await, audit, "audit is kept");
    let kinds: Vec<String> = sqlx::query_scalar("SELECT kind||'@'||run_id FROM events WHERE created_at<$1 ORDER BY id")
        .bind(old(7)).fetch_all(&x.f.state.db.reader).await.unwrap();
    assert_eq!(kinds, [format!("run_end@{finished}"), format!("text_delta@{running}")], "only finished runs' old deltas go");

    // The idle checkpoint waits while a run holds the lease, then truncates the WAL.
    assert!(!storage::checkpoint_when_idle(&x.f.state.db).await.unwrap());
    x.exec("UPDATE scheduler_lease SET expires_at=NULL,holder=NULL", &[]).await;
    assert!(storage::checkpoint_when_idle(&x.f.state.db).await.unwrap());
    assert_eq!(storage::database_bytes(&x.f.state.config.data_dir).1, 0, "the WAL was truncated");
}

#[tokio::test]
async fn shutdown_drain_waits_for_the_worker_then_closes_the_database() {
    let x = Exec::new().await;
    let state = x.f.state.clone();
    crate::worker::start(state.clone());
    x.exec("UPDATE settings SET updated_at=$1", &[&db::ts(db::now())]).await;
    let database = state.config.data_dir.join(db::DATABASE_FILE);
    assert!(storage::wal_path(&database).exists());
    assert!(crate::worker::drain(&state, Duration::from_secs(10)).await, "the worker stopped");
    assert!(state.scheduler_done.is_cancelled());
    assert!(!storage::wal_path(&database).exists(), "closing checkpointed and removed the WAL");
    assert!(state.db.write().await.is_err(), "the pools are closed");
}

#[tokio::test]
async fn a_revoked_secret_name_can_be_used_again() {
    let x = Exec::new().await;
    let admin = Auth::Browser(&x.admin);
    let created = x.ok("POST", "/api/v3/secrets", admin, Some(json!({"name":"DEPLOY_TOKEN","value":"first-value"})), StatusCode::CREATED).await;
    let (status, _) = x.api("POST", "/api/v3/secrets", admin, Some(json!({"name":"DEPLOY_TOKEN","value":"dup"}))).await;
    assert_eq!(status, StatusCode::CONFLICT, "live names stay unique");
    let id = created["id"].as_str().unwrap();
    x.ok("DELETE", &format!("/api/v3/secrets/{id}"), admin, None, StatusCode::NO_CONTENT).await;
    let again = x.ok("POST", "/api/v3/secrets", admin, Some(json!({"name":"DEPLOY_TOKEN","value":"second-value"})), StatusCode::CREATED).await;
    assert_ne!(again["id"], created["id"]);
    let listed = x.ok("GET", "/api/v3/secrets", admin, None, StatusCode::OK).await;
    assert_eq!(listed.as_array().unwrap().len(), 1);
    let rows: i64 = sqlx::query_scalar("SELECT count(*) FROM secret_entries WHERE name='DEPLOY_TOKEN'").fetch_one(&x.f.state.db.reader).await.unwrap();
    assert_eq!(rows, 2, "the revoked entry is kept for audit");
}
