//! Eval-run uploads: control keys write their own runs, members read them, finished
//! runs are immutable, and nothing crosses projects.
use super::test_support::Fixture;
use axum::http::StatusCode;
use serde_json::{Value, json};
use uuid::Uuid;

fn results(suite: &str, cases: usize) -> Value {
    json!({
        "suite": suite,
        "target": {"url": "https://starkbot.example", "bot_id": Uuid::nil()},
        "totals": {"cases": cases, "passed": 0, "failed": 0},
        "cases": (0..cases).map(|i| json!({"id": format!("case-{i}"), "passed": null, "attempts": []})).collect::<Vec<_>>(),
    })
}

#[tokio::test]
#[ignore = "requires isolated PostgreSQL TEST_DATABASE_URL with CREATEDB/CREATEROLE"]
async fn eval_runs_are_written_by_their_credential_and_read_by_members() {
    let f = Fixture::new().await;
    let member = f.actor(f.project_id, "member", "control").await;
    let viewer = f.actor(f.project_id, "viewer", "read").await;
    let viewer_control = f.additional_key(&viewer, "control").await;

    let (status, created) = f.request("POST", "/eval-runs", Some(&member.key), Some(json!({"suite":"smoke","status":"running","results":results("smoke",2)}))).await;
    assert_eq!(status, StatusCode::CREATED, "{created}");
    assert_eq!(created["status"], "running");
    assert_eq!(created["totals"]["cases"], 2);
    let id = created["id"].as_str().unwrap().to_owned();
    let path = format!("/eval-runs/{id}");

    // Viewers and read keys see everything but write nothing.
    for key in [&viewer.key, &f.read_key] {
        let (status, list) = f.request("GET", "/eval-runs", Some(key), None).await;
        assert_eq!(status, StatusCode::OK, "{list}");
        assert_eq!(list[0]["id"], id.as_str());
        assert_eq!(list[0]["suite"], "smoke");
        assert!(list[0].get("results").is_none(), "summaries omit the document");
        let (status, run) = f.request("GET", &path, Some(key), None).await;
        assert_eq!(status, StatusCode::OK, "{run}");
        assert_eq!(run["results"]["cases"][1]["id"], "case-1");
        assert_eq!(run["created_by"], member.user_id.to_string());
    }
    for key in [&viewer.key, &viewer_control, &f.read_key] {
        assert_eq!(f.request("POST", "/eval-runs", Some(key), Some(json!({"suite":"x","status":"running","results":results("x",1)}))).await.0, StatusCode::FORBIDDEN);
        assert_eq!(f.request("PUT", &path, Some(key), Some(json!({"status":"passed","results":results("smoke",2)}))).await.0, StatusCode::FORBIDDEN);
    }
    // Another member's credential (even the creator's other key) cannot touch it; an admin can.
    let other = f.actor(f.project_id, "member", "control").await;
    assert_eq!(f.request("PUT", &path, Some(&other.key), Some(json!({"status":"failed","results":results("smoke",2)}))).await.0, StatusCode::FORBIDDEN);
    let second_key = f.additional_key(&member, "control").await;
    assert_eq!(f.request("PUT", &path, Some(&second_key), Some(json!({"status":"failed","results":results("smoke",2)}))).await.0, StatusCode::FORBIDDEN);
    let mut partial = results("smoke", 2);
    partial["cases"][0]["attempts"] = json!([{"attempt":1,"session_id":Uuid::new_v4()}]);
    let (status, updated) = f.request("PUT", &path, Some(&member.key), Some(json!({"status":"running","results":partial}))).await;
    assert_eq!(status, StatusCode::OK, "{updated}");
    let (status, updated) = f.request("PUT", &path, Some(&f.key), Some(json!({"status":"passed","results":results("smoke",2)}))).await;
    assert_eq!(status, StatusCode::OK, "{updated}");
    assert_eq!(updated["status"], "passed");

    // Finished runs are immutable, even for their creator.
    let (status, body) = f.request("PUT", &path, Some(&member.key), Some(json!({"status":"running","results":results("smoke",2)}))).await;
    assert_eq!(status, StatusCode::CONFLICT, "{body}");
    let (_, run) = f.request("GET", &path, Some(&member.key), None).await;
    assert_eq!(run["status"], "passed");

    // Shape and status validation.
    for body in [
        json!({"suite":"x","status":"running","results":{"cases":[]}}),
        json!({"suite":"x","status":"running","results":{"totals":{},"cases":{}}}),
        json!({"suite":"x","status":"done","results":results("x",1)}),
        json!({"suite":"","status":"running","results":results("x",1)}),
        json!({"suite":"x".repeat(201),"status":"running","results":results("x",1)}),
    ] {
        assert_eq!(f.request("POST", "/eval-runs", Some(&member.key), Some(body)).await.0, StatusCode::BAD_REQUEST);
    }
    assert_eq!(f.request("GET", "/eval-runs/00000000-0000-0000-0000-000000000000", Some(&member.key), None).await.0, StatusCode::NOT_FOUND);
}

#[tokio::test]
#[ignore = "requires isolated PostgreSQL TEST_DATABASE_URL with CREATEDB/CREATEROLE"]
async fn eval_runs_are_isolated_per_project() {
    let f = Fixture::new().await;
    let (status, created) = f.request("POST", "/eval-runs", Some(&f.key), Some(json!({"suite":"smoke","status":"running","results":results("smoke",1)}))).await;
    assert_eq!(status, StatusCode::CREATED, "{created}");
    let id = created["id"].as_str().unwrap().to_owned();

    let foreign = f.project().await;
    let outsider = f.actor(foreign, "admin", "admin").await;
    let (status, list) = f.request("GET", &format!("/api/v2/projects/{foreign}/eval-runs"), Some(&outsider.key), None).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(list, json!([]));
    for (method, body) in [("GET", None), ("PUT", Some(json!({"status":"failed","results":results("smoke",1)})))] {
        assert_eq!(f.request(method, &format!("/api/v2/projects/{foreign}/eval-runs/{id}"), Some(&outsider.key), body).await.0, StatusCode::NOT_FOUND);
    }
    // Keys never reach another project's runs.
    assert_eq!(f.request("GET", &format!("/api/v2/projects/{}/eval-runs", f.project_id), Some(&outsider.key), None).await.0, StatusCode::FORBIDDEN);

    // RLS: the runtime role sees only the transaction's project.
    let mut tx = f.runtime.begin().await.unwrap();
    sqlx::query("SELECT set_config('app.project_id',$1,true)").bind(foreign.to_string()).execute(&mut *tx).await.unwrap();
    let visible: i64 = sqlx::query_scalar("SELECT count(*) FROM eval_runs").fetch_one(&mut *tx).await.unwrap();
    assert_eq!(visible, 0);
    let forged = sqlx::query("INSERT INTO eval_runs(id,project_id,suite,status,results) VALUES($1,$2,'x','running','{\"cases\":[],\"totals\":{}}')")
        .bind(Uuid::new_v4()).bind(f.project_id).execute(&mut *tx).await;
    assert!(forged.is_err(), "RLS refuses rows for another project");
}

#[tokio::test]
#[ignore = "requires isolated PostgreSQL TEST_DATABASE_URL with CREATEDB/CREATEROLE"]
async fn eval_run_results_are_limited_to_four_mebibytes() {
    let f = Fixture::new().await;
    // Well above the global 96 KiB request limit, well below the eval limit.
    let mut large = results("large", 1);
    large["cases"][0]["reference"] = json!("r".repeat(512 * 1024));
    let (status, created) = f.request("POST", "/eval-runs", Some(&f.key), Some(json!({"suite":"large","status":"running","results":large}))).await;
    assert_eq!(status, StatusCode::CREATED, "{created}");
    let path = format!("/eval-runs/{}", created["id"].as_str().unwrap());

    let mut oversized = results("large", 1);
    oversized["cases"][0]["reference"] = json!("r".repeat(crate::evals::MAX_RESULTS));
    assert_eq!(f.request("POST", "/eval-runs", Some(&f.key), Some(json!({"suite":"large","status":"running","results":oversized.clone()}))).await.0, StatusCode::PAYLOAD_TOO_LARGE);
    assert_eq!(f.request("PUT", &path, Some(&f.key), Some(json!({"status":"passed","results":oversized.clone()}))).await.0, StatusCode::PAYLOAD_TOO_LARGE);
    // The table enforces the limit regardless of the API.
    let direct = sqlx::query("INSERT INTO eval_runs(id,project_id,suite,status,results) VALUES($1,$2,'x','running',$3)")
        .bind(Uuid::new_v4()).bind(f.project_id).bind(&oversized).execute(&f.pool).await;
    assert!(direct.is_err());
    let (_, run) = f.request("GET", &path, Some(&f.key), None).await;
    assert_eq!(run["status"], "running", "a refused update leaves the run unchanged");
}
