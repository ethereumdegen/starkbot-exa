//! The deployment-wide scheduler lease cannot be monopolized by one project: a run that
//! reaches its wall-clock limit is stopped, releases the lease, and the fair queue serves
//! another project's waiting run next, against real Postgres.
use super::test_support::Fixture;
use crate::scheduler::{claim, finish, supervise};
use axum::http::StatusCode;
use serde_json::json;
use starkbot_agent::RunOutcome;
use starkbot_core::{Policy, RunStatus};
use std::time::Duration;
use tokio::time::Instant;
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

async fn queue(f: &Fixture, project: Uuid, key: &str, session: Uuid) -> Uuid {
    let (status, accepted) = f
        .request(
            "POST",
            &format!("/api/v2/projects/{project}/sessions/{session}/messages"),
            Some(key),
            Some(json!({"message":"run the day-long integration build"})),
        )
        .await;
    assert_eq!(status, StatusCode::ACCEPTED, "{accepted}");
    serde_json::from_value(accepted["run_id"].clone()).unwrap()
}

#[tokio::test]
#[ignore = "requires isolated PostgreSQL TEST_DATABASE_URL with CREATEDB/CREATEROLE"]
async fn postgres_run_over_time_limit_releases_lease_to_another_projects_queued_run() {
    let f = Fixture::new().await;
    let long_session = f.session().await;
    let long_run = queue(&f, f.project_id, &f.key, long_session).await;
    // The same tenant queues more work, older than the other project's run.
    let follow_up = f.session().await;
    queue(&f, f.project_id, &f.key, follow_up).await;

    let other = f.project().await;
    let other_actor = f.actor(other, "admin", "admin").await;
    let connection = Uuid::new_v4();
    let ciphertext = crate::integrations::encrypt_secret(
        &f.state,
        other,
        connection,
        "openai",
        "sk-test_other_project_connection_1234567890",
    )
    .unwrap();
    sqlx::query("INSERT INTO project_integrations(id,project_id,kind,name,secret_ciphertext) VALUES($1,$2,'openai','Other project connection',$3)")
        .bind(connection).bind(other).bind(ciphertext).execute(&f.pool).await.unwrap();
    let (status, created) = f
        .request(
            "POST",
            &format!("/api/v2/projects/{other}/sessions"),
            Some(&other_actor.key),
            Some(json!({"provider":"openai","model":"test-model","policy":Policy::default()})),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED, "{created}");
    let other_session: Uuid = serde_json::from_value(created["id"].clone()).unwrap();
    let waiting = queue(&f, other, &other_actor.key, other_session).await;

    let (claimed, fence) = claim(&f.state).await.unwrap().unwrap();
    assert_eq!(fence.run_id, long_run);
    assert!(
        claim(&f.state).await.unwrap().is_none(),
        "the held lease blocks every other project"
    );

    // Like a build/test poll of a day-long remote job: it only stops when cancelled.
    let mut config = (*f.state.config).clone();
    config.max_run_secs = 60;
    let mut state = f.state.clone();
    state.config = std::sync::Arc::new(config);
    let cancel = CancellationToken::new();
    let observed = cancel.clone();
    let polling = async move {
        observed.cancelled().await;
        Ok::<_, anyhow::Error>(RunOutcome {
            status: RunStatus::Cancelled,
            final_text: String::new(),
            error: Some("Cancelled; remote job status is reported by tool results".into()),
        })
    };
    let started = Instant::now();
    let (outcome, over_budget) = supervise(
        polling,
        &cancel,
        &state.shutdown,
        started + Duration::from_millis(200),
        Duration::from_secs(5),
    )
    .await;
    assert!(over_budget, "the run is stopped at its time limit");
    assert!(started.elapsed() < Duration::from_secs(5));
    finish(&state, claimed.id, &fence, outcome, true).await.unwrap();

    let (status, error): (String, Option<String>) =
        sqlx::query_as("SELECT status,error FROM runs WHERE id=$1")
            .bind(long_run)
            .fetch_one(&f.pool)
            .await
            .unwrap();
    assert_eq!(status, "failed");
    let error = error.unwrap();
    assert!(
        error.contains("60-second execution time limit") && error.contains("send a new message"),
        "{error}"
    );
    assert!(fence.check().await.is_err(), "the stopped run no longer holds the lease");

    let (_, next) = claim(&f.state).await.unwrap().unwrap();
    assert_eq!(next.project_id, other);
    assert_eq!(
        next.run_id, waiting,
        "the other project is served before the same tenant's older queued run"
    );
    f.cleanup().await;
}
