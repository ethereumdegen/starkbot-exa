//! The scheduler lease on SQLite: claim, fencing, heartbeat renewal, expiry and recovery,
//! the fair queue across bots, authority re-checks and the token budget.
use crate::{
    auth::{self, Principal},
    auth_tests::Fixture,
    db::{self, RowExt},
    scheduler::{self, claim, finish},
    store::{self, Fence},
};
use serde_json::json;
use starkbot_agent::RunOutcome;
use starkbot_core::RunStatus;
use std::time::Duration;
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

async fn principal(f: &Fixture) -> Principal {
    f.admin().await;
    let mut tx = f.state.db.read().await.unwrap();
    let id = sqlx::query("SELECT id FROM auth_sessions ORDER BY created_at DESC LIMIT 1")
        .fetch_one(&mut *tx)
        .await
        .unwrap()
        .uuid("id")
        .unwrap();
    let principal = Principal::resolve(&mut tx, id, "session").await.unwrap().unwrap();
    tx.commit().await.unwrap();
    principal
}
async fn bot(f: &Fixture) -> Uuid {
    let id = Uuid::new_v4();
    let now = db::ts(db::now());
    let mut tx = f.state.db.write().await.unwrap();
    sqlx::query("INSERT INTO bots(id,name,color,created_at,updated_at) VALUES($1,'bot','#7c9cff',$2,$2)")
        .bind(db::id(id)).bind(&now).execute(&mut *tx).await.unwrap();
    sqlx::query("INSERT INTO integrations(id,kind,name,secret_ciphertext,created_at) VALUES($1,'openai','OpenAI','ciphertext',$2) ON CONFLICT DO NOTHING")
        .bind(db::id(Uuid::new_v4())).bind(&now).execute(&mut *tx).await.unwrap();
    tx.commit().await.unwrap();
    id
}
async fn session(f: &Fixture, bot: Uuid) -> starkbot_core::Session {
    let id = Uuid::new_v4();
    let now = db::ts(db::now());
    let mut tx = f.state.db.write().await.unwrap();
    sqlx::query("INSERT INTO sessions(id,bot_id,provider,model,policy,updated_at,created_at) VALUES($1,$2,'openai','test-model','{}',$3,$3)")
        .bind(db::id(id)).bind(db::id(bot)).bind(&now).execute(&mut *tx).await.unwrap();
    let row = sqlx::query("SELECT * FROM sessions WHERE id=$1").bind(db::id(id)).fetch_one(&mut *tx).await.unwrap();
    tx.commit().await.unwrap();
    store::session(&row).unwrap()
}
/// Queues a run with its user message, as message submission does.
async fn queue(f: &Fixture, principal: &Principal, session: &starkbot_core::Session) -> Uuid {
    let mut tx = principal.write(&f.state).await.unwrap();
    let run = store::insert_run(&mut tx, session, principal, None).await.unwrap();
    let message = serde_json::to_value(starkbot_core::Message::text("user", "hello")).unwrap();
    sqlx::query("INSERT INTO messages(session_id,run_id,user_id,message,created_at) VALUES($1,$2,$3,$4,$5)")
        .bind(db::id(session.id)).bind(db::id(run)).bind(db::id(principal.user_id)).bind(&message).bind(db::ts(db::now()))
        .execute(&mut *tx).await.unwrap();
    tx.commit().await.unwrap();
    // Distinct creation times keep the queue order deterministic.
    tokio::time::sleep(Duration::from_millis(2)).await;
    run
}
async fn status(f: &Fixture, run: Uuid) -> (String, Option<String>) {
    let row = sqlx::query("SELECT r.status,s.run_status FROM runs r JOIN sessions s ON s.id=r.session_id WHERE r.id=$1")
        .bind(db::id(run)).fetch_one(&f.state.db.reader).await.unwrap();
    (sqlx::Row::get(&row, "status"), sqlx::Row::get(&row, "run_status"))
}
async fn expire_lease(f: &Fixture) {
    sqlx::query("UPDATE scheduler_lease SET expires_at='2000-01-01T00:00:00.000000Z'")
        .execute(&f.state.db.writer).await.unwrap();
}
fn done(status: RunStatus) -> anyhow::Result<RunOutcome> {
    Ok(RunOutcome { status, final_text: "done".into(), error: None })
}

#[tokio::test]
async fn claim_fences_renews_expires_recovers_and_finishes() {
    let f = Fixture::new(&[]).await;
    let principal = principal(&f).await;
    let bot = bot(&f).await;
    let session = session(&f, bot).await;
    let run = queue(&f, &principal, &session).await;
    assert_eq!(status(&f, run).await, ("queued".into(), Some("queued".into())));

    let (claimed, fence) = claim(&f.state).await.unwrap().expect("the queued run is claimed");
    assert_eq!((claimed.id, fence.run_id, fence.token), (session.id, run, 1));
    assert_eq!(status(&f, run).await, ("running".into(), Some("running".into())));
    let context: String = sqlx::query_scalar("SELECT context FROM sessions WHERE id=$1").bind(db::id(session.id)).fetch_one(&f.state.db.reader).await.unwrap();
    assert_eq!(serde_json::from_str::<serde_json::Value>(&context).unwrap().as_array().unwrap().len(), 1);
    assert!(claim(&f.state).await.unwrap().is_none(), "the held lease admits no second run");
    fence.check().await.unwrap();
    fence.effect_check().await.unwrap();

    let before: String = sqlx::query_scalar("SELECT expires_at FROM scheduler_lease").fetch_one(&f.state.db.reader).await.unwrap();
    tokio::time::sleep(Duration::from_millis(5)).await;
    assert!(scheduler::renew(&fence).await.unwrap());
    let after: String = sqlx::query_scalar("SELECT expires_at FROM scheduler_lease").fetch_one(&f.state.db.reader).await.unwrap();
    assert!(after > before, "renewal extends the lease ({before} -> {after})");

    // An expired lease fences the holder and cannot be renewed.
    expire_lease(&f).await;
    let error = fence.check().await.unwrap_err().to_string();
    assert!(error.contains("lease lost"), "{error}");
    assert!(!scheduler::renew(&fence).await.unwrap());
    // The next claim recovers the same running run with a new token.
    let (_, recovered) = claim(&f.state).await.unwrap().expect("an expired lease is reclaimed");
    assert_eq!(recovered.run_id, run);
    assert_eq!(recovered.token, 2);
    assert!(fence.check().await.is_err(), "the old holder stays fenced");
    recovered.check().await.unwrap();
    // A stale token on the run row fences even a valid lease.
    let stale = Fence { token: 1, ..recovered.clone() };
    assert!(stale.check().await.is_err());
    let context: String = sqlx::query_scalar("SELECT context FROM sessions WHERE id=$1").bind(db::id(session.id)).fetch_one(&f.state.db.reader).await.unwrap();
    assert_eq!(serde_json::from_str::<serde_json::Value>(&context).unwrap().as_array().unwrap().len(), 1, "recovery does not re-append the message");

    finish(&f.state, session.id, &recovered, done(RunStatus::Succeeded), false).await.unwrap();
    assert_eq!(status(&f, run).await, ("succeeded".into(), Some("succeeded".into())));
    let free: Option<String> = sqlx::query_scalar("SELECT expires_at FROM scheduler_lease").fetch_one(&f.state.db.reader).await.unwrap();
    assert!(free.is_none(), "finish frees the lease");
    assert!(recovered.check().await.is_err());
    assert!(claim(&f.state).await.unwrap().is_none(), "nothing left to run");
    let kinds: Vec<String> = sqlx::query_scalar("SELECT kind FROM events WHERE run_id=$1 ORDER BY id").bind(db::id(run)).fetch_all(&f.state.db.reader).await.unwrap();
    assert_eq!(kinds, ["run_start", "run_start", "run_end"]);
    let outbox: i64 = f.count("SELECT count(*) FROM realtime_outbox WHERE stream IN ('bot','session')").await;
    assert_eq!(outbox, 6, "each event notifies the bot and session streams");
}

#[tokio::test]
async fn the_fair_queue_serves_the_least_recently_served_bot_first() {
    let f = Fixture::new(&[]).await;
    let principal = principal(&f).await;
    let busy = bot(&f).await;
    let waiting = bot(&f).await;
    let first = queue(&f, &principal, &session(&f, busy).await).await;
    let older = queue(&f, &principal, &session(&f, busy).await).await;
    let other = queue(&f, &principal, &session(&f, waiting).await).await;
    let (claimed, fence) = claim(&f.state).await.unwrap().unwrap();
    assert_eq!(fence.run_id, first, "oldest run first while no bot has been served");
    finish(&f.state, claimed.id, &fence, done(RunStatus::Succeeded), true).await.unwrap();
    let (failed, error) = sqlx::query_as::<_, (String, Option<String>)>("SELECT status,error FROM runs WHERE id=$1")
        .bind(db::id(first)).fetch_one(&f.state.db.reader).await.unwrap();
    assert_eq!(failed, "failed", "a run over its time limit fails instead of requeueing");
    assert!(error.unwrap().contains("execution time limit"));
    let (served, next) = claim(&f.state).await.unwrap().unwrap();
    assert_eq!(next.run_id, other, "the never-served bot goes before the served bot's older run");
    finish(&f.state, served.id, &next, done(RunStatus::Succeeded), false).await.unwrap();
    let (_, last) = claim(&f.state).await.unwrap().unwrap();
    assert_eq!(last.run_id, older);
}

#[tokio::test]
async fn claim_cancels_runs_whose_authority_was_revoked() {
    let f = Fixture::new(&[]).await;
    let principal = principal(&f).await;
    let session = session(&f, bot(&f).await).await;
    let run = queue(&f, &principal, &session).await;
    let mut tx = f.state.db.write().await.unwrap();
    auth::change_authority(&mut tx, principal.user_id, Some("viewer"), None, &db::ts(db::now())).await.unwrap();
    tx.commit().await.unwrap();
    assert!(claim(&f.state).await.unwrap().is_none());
    assert_eq!(status(&f, run).await, ("cancelled".into(), Some("cancelled".into())));
    let reason: String = sqlx::query_scalar("SELECT json_extract(data,'$.reason') FROM events WHERE run_id=$1 AND kind='run_end'")
        .bind(db::id(run)).fetch_one(&f.state.db.reader).await.unwrap();
    assert_eq!(reason, "authority_revoked");
    let free: Option<String> = sqlx::query_scalar("SELECT expires_at FROM scheduler_lease").fetch_one(&f.state.db.reader).await.unwrap();
    assert!(free.is_none(), "the lease was never taken");
}

#[tokio::test]
async fn pending_inputs_are_promoted_then_claimed() {
    let f = Fixture::new(&[]).await;
    let principal = principal(&f).await;
    let session = session(&f, bot(&f).await).await;
    let input = Uuid::new_v4();
    sqlx::query("INSERT INTO pending_inputs(id,session_id,user_id,user_version,credential_id,credential_kind,message,created_at) VALUES($1,$2,$3,$4,$5,'session','queued work',$6)")
        .bind(db::id(input)).bind(db::id(session.id)).bind(db::id(principal.user_id)).bind(principal.user_version)
        .bind(db::id(principal.credential_id)).bind(db::ts(db::now()))
        .execute(&f.state.db.writer).await.unwrap();
    let (claimed, fence) = claim(&f.state).await.unwrap().expect("the promoted input runs");
    assert_eq!(claimed.id, session.id);
    let (status, run): (String, Option<String>) = sqlx::query_as("SELECT status,run_id FROM pending_inputs WHERE id=$1")
        .bind(db::id(input)).fetch_one(&f.state.db.reader).await.unwrap();
    assert_eq!(status, "consumed");
    assert_eq!(run, Some(fence.run_id.to_string()));
}

#[tokio::test]
async fn heartbeat_cancels_on_request_and_on_a_lost_lease() {
    let f = Fixture::new(&[]).await;
    let principal = principal(&f).await;
    let session = session(&f, bot(&f).await).await;
    let run = queue(&f, &principal, &session).await;
    let (_, fence) = claim(&f.state).await.unwrap().unwrap();

    let cancel = CancellationToken::new();
    let heartbeat = scheduler::heartbeat(fence.clone(), cancel.clone(), f.state.shutdown.clone());
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert!(!cancel.is_cancelled(), "a healthy run keeps going");
    sqlx::query("UPDATE runs SET cancel_requested=1 WHERE id=$1").bind(db::id(run)).execute(&f.state.db.writer).await.unwrap();
    tokio::time::timeout(Duration::from_secs(5), cancel.cancelled()).await.expect("a cancellation request stops the run");
    heartbeat.stop().await;
    fence.check().await.expect("the lease was still renewed");

    sqlx::query("UPDATE runs SET cancel_requested=0 WHERE id=$1").bind(db::id(run)).execute(&f.state.db.writer).await.unwrap();
    expire_lease(&f).await;
    let cancel = CancellationToken::new();
    let heartbeat = scheduler::heartbeat(fence.clone(), cancel.clone(), f.state.shutdown.clone());
    tokio::time::timeout(Duration::from_secs(5), cancel.cancelled()).await.expect("a lost lease stops the run");
    heartbeat.stop().await;

    // Shutdown release frees the lease but leaves the run recoverable.
    let (_, recovered) = claim(&f.state).await.unwrap().unwrap();
    scheduler::release(&recovered).await.unwrap();
    assert!(recovered.check().await.is_err());
    let (_, again) = claim(&f.state).await.unwrap().unwrap();
    assert_eq!((again.run_id, again.token), (run, recovered.token + 1));
}

#[tokio::test]
async fn an_exhausted_budget_blocks_new_effects_but_not_cleanup() {
    let f = Fixture::new(&[]).await;
    let principal = principal(&f).await;
    let session = session(&f, bot(&f).await).await;
    let run = queue(&f, &principal, &session).await;
    let (_, fence) = claim(&f.state).await.unwrap().unwrap();
    fence.effect_check().await.unwrap();
    sqlx::query("UPDATE settings SET budget=$1").bind(json!({"monthly_token_limit":100})).execute(&f.state.db.writer).await.unwrap();
    sqlx::query("UPDATE runs SET usage=$2 WHERE id=$1").bind(db::id(run)).bind(json!({"input_tokens":60,"output_tokens":40}))
        .execute(&f.state.db.writer).await.unwrap();
    let error = fence.effect_check().await.unwrap_err().to_string();
    assert!(error.contains("budget"), "{error}");
    fence.check().await.expect("fenced cleanup still works");
}
