//! Eval-suite runs. `starkbot-evals suite` creates a `running` run with a project
//! API key, replaces its results document after every attempt (and at least once a
//! minute as a heartbeat), and finishes it with the final results.json; project
//! members read them in the bot's Evals page. A `running` run that stops hearing
//! from its harness for [`ABANDON_AFTER_MINUTES`] is marked `abandoned`, a final
//! status like `passed`/`failed`/`error`.
use crate::{
    AppState,
    auth::{ApiError, ApiResult, Principal},
};
use axum::{
    Json, Router,
    extract::{DefaultBodyLimit, Path, Query, State},
    http::StatusCode,
    routing::get,
};
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use sqlx::{Row, postgres::PgRow};
use uuid::Uuid;

/// Largest accepted results document (serialized JSON bytes); the table enforces it too.
pub const MAX_RESULTS: usize = 4 * 1024 * 1024;
/// Statuses a harness may set; only the server sets `abandoned`.
const STATUSES: [&str; 4] = ["running", "passed", "failed", "error"];
/// A `running` run whose `updated_at` (refreshed by every upload, including the
/// harness's one-minute heartbeat) is older than this is `abandoned`: its harness
/// was killed, crashed or went offline. Ten heartbeats of slack ride out slow
/// uploads and brief outages.
pub const ABANDON_AFTER_MINUTES: u32 = 10;

pub fn router() -> Router<AppState> {
    // Results documents far exceed the global request body limit.
    let limit = DefaultBodyLimit::max(MAX_RESULTS + 64 * 1024);
    Router::new()
        .route("/eval-runs", get(list).post(create).layer(limit))
        .route("/eval-runs/{id}", get(detail).put(update).layer(limit))
}

#[derive(utoipa::OpenApi)]
#[openapi(
    paths(create, update, list, detail),
    components(schemas(CreateEvalRun, UpdateEvalRun, EvalRunSummary, EvalRun))
)]
pub struct EvalDoc;

#[derive(Deserialize)]
struct ResourcePath {
    id: Uuid,
}

#[derive(Deserialize, utoipa::IntoParams)]
struct ListQuery {
    /// Maximum runs returned (1..=100, default 50).
    limit: Option<i64>,
}

#[derive(Deserialize, utoipa::ToSchema)]
#[serde(deny_unknown_fields)]
pub struct CreateEvalRun {
    /// Suite name, 1..=200 characters.
    suite: String,
    /// `running` while the harness is still executing cases.
    status: String,
    /// results.json document: an object with a `cases` array and a `totals` object.
    #[schema(value_type = Object)]
    results: Value,
}

#[derive(Deserialize, utoipa::ToSchema)]
#[serde(deny_unknown_fields)]
pub struct UpdateEvalRun {
    status: String,
    #[schema(value_type = Object)]
    results: Value,
}

#[derive(Serialize, utoipa::ToSchema)]
pub struct EvalRunSummary {
    id: Uuid,
    suite: String,
    /// `running`, `passed`, `failed`, `error`, or `abandoned` (set by the server
    /// when the harness stops reporting).
    status: String,
    /// Why the run ended without a verdict: the harness's `results.error` for
    /// `error`, the missed-heartbeat explanation for `abandoned`.
    reason: Option<String>,
    /// `results.totals`.
    #[schema(value_type = Object)]
    totals: Value,
    /// `results.jev_usage`, when reported.
    #[schema(value_type = Object)]
    jev_usage: Value,
    created_at: DateTime<Utc>,
    updated_at: DateTime<Utc>,
}

#[derive(Serialize, utoipa::ToSchema)]
pub struct EvalRun {
    id: Uuid,
    project_id: Uuid,
    suite: String,
    status: String,
    /// As in the summary.
    reason: Option<String>,
    #[schema(value_type = Object)]
    results: Value,
    created_by: Option<Uuid>,
    created_at: DateTime<Utc>,
    updated_at: DateTime<Utc>,
}

fn status(value: &str) -> ApiResult<()> {
    if STATUSES.contains(&value) {
        Ok(())
    } else {
        Err(ApiError::bad("status must be running, passed, failed or error"))
    }
}

fn too_large() -> ApiError {
    ApiError::new(
        StatusCode::PAYLOAD_TOO_LARGE,
        "payload_too_large",
        format!("results must not exceed {MAX_RESULTS} bytes"),
    )
}

/// Minimal shape check: the UI relies on `cases` and `totals`, nothing else.
fn results(value: &Value) -> ApiResult<()> {
    if !value.is_object() || !value["cases"].is_array() || !value["totals"].is_object() {
        return Err(ApiError::bad(
            "results must be an object with a cases array and a totals object",
        ));
    }
    if serde_json::to_vec(value).map_or(true, |bytes| bytes.len() > MAX_RESULTS) {
        return Err(too_large());
    }
    Ok(())
}

/// The table's size check measures Postgres' own JSON rendering, which can be
/// slightly larger than the request's; report it as the same limit.
fn stored(error: sqlx::Error) -> ApiError {
    match &error {
        sqlx::Error::Database(db) if db.code().as_deref() == Some("23514") => too_large(),
        _ => error.into(),
    }
}

fn summary(row: &PgRow) -> ApiResult<EvalRunSummary> {
    let status: String = row.try_get("status")?;
    Ok(EvalRunSummary {
        id: row.try_get("id")?,
        suite: row.try_get("suite")?,
        reason: reason(&status, row.try_get("error")?),
        status,
        totals: row.try_get::<Option<Value>, _>("totals")?.unwrap_or(Value::Null),
        jev_usage: row
            .try_get::<Option<Value>, _>("jev_usage")?
            .unwrap_or(Value::Null),
        created_at: row.try_get("created_at")?,
        updated_at: row.try_get("updated_at")?,
    })
}

fn reason(status: &str, error: Option<String>) -> Option<String> {
    match status {
        "abandoned" => Some(abandoned()),
        "error" => error,
        _ => None,
    }
}

fn abandoned() -> String {
    format!(
        "the harness stopped reporting (no upload or heartbeat for {ABANDON_AFTER_MINUTES} minutes): it was killed, crashed or went offline; results end at its last upload"
    )
}

/// Persist `abandoned` on this project's stale `running` runs (only `id`'s, when
/// given) before reading or updating them, so every response agrees with the
/// threshold. `updated_at` stays the harness's last contact. Rows locked by an
/// in-flight update are skipped: that update refreshes them.
async fn abandon_stale(
    connection: &mut sqlx::PgConnection,
    project_id: Uuid,
    id: Option<Uuid>,
) -> ApiResult<()> {
    sqlx::query(&format!(
        "UPDATE eval_runs SET status='abandoned' WHERE id IN (SELECT id FROM eval_runs WHERE project_id=$1 AND ($2::uuid IS NULL OR id=$2) AND status='running' AND updated_at < now() - interval '{ABANDON_AFTER_MINUTES} minutes' FOR UPDATE SKIP LOCKED)"
    ))
    .bind(project_id)
    .bind(id)
    .execute(connection)
    .await?;
    Ok(())
}

const SUMMARY: &str = "id,suite,status,results->>'error' AS error,results->'totals' AS totals,results->'jev_usage' AS jev_usage,created_at,updated_at";

/// Start a run (normally `running`). Control authority required.
#[utoipa::path(
    post, path="/api/v2/projects/{project_id}/eval-runs",
    params(("project_id"=Uuid,Path)), request_body=CreateEvalRun,
    responses(
        (status=201,body=EvalRunSummary),
        (status=400,description="Invalid suite, status or results shape"),
        (status=403,description="Project control authority required"),
        (status=413,description="Results document exceeds 4 MiB")
    ),
    tag="Evals", security(("bearer"=[]))
)]
async fn create(
    State(state): State<AppState>,
    principal: Principal,
    Json(input): Json<CreateEvalRun>,
) -> ApiResult<(StatusCode, Json<EvalRunSummary>)> {
    principal.control()?;
    let suite = input.suite.trim();
    if suite.is_empty() || suite.chars().count() > 200 || suite.chars().any(char::is_control) {
        return Err(ApiError::bad("suite must contain 1..200 printable characters"));
    }
    status(&input.status)?;
    results(&input.results)?;
    let mut tx = principal.transaction(&state).await?;
    let row = sqlx::query(&format!("INSERT INTO eval_runs(id,project_id,suite,status,results,created_by,credential_id) VALUES($1,$2,$3,$4,$5,$6,$7) RETURNING {SUMMARY}"))
        .bind(Uuid::new_v4()).bind(principal.project_id).bind(suite).bind(&input.status).bind(&input.results)
        .bind(principal.user_id).bind(principal.credential_id)
        .fetch_one(&mut *tx).await.map_err(stored)?;
    let run = summary(&row)?;
    tx.commit().await?;
    Ok((StatusCode::CREATED, Json(run)))
}

/// Replace a running run's results and status. Only the creating credential or a
/// project admin may update; finished and abandoned runs are immutable. A harness
/// that comes back after its run was abandoned (e.g. a laptop waking from sleep)
/// is refused too: viewers already saw the run end, and reviving it would let a
/// final status flip back to `running`.
#[utoipa::path(
    put, path="/api/v2/projects/{project_id}/eval-runs/{id}",
    params(("project_id"=Uuid,Path),("id"=Uuid,Path)), request_body=UpdateEvalRun,
    responses(
        (status=200,body=EvalRunSummary),
        (status=403,description="Only the creating credential or a project admin"),
        (status=404,description="No such run in this project"),
        (status=409,description="The run already finished or was abandoned"),
        (status=413,description="Results document exceeds 4 MiB")
    ),
    tag="Evals", security(("bearer"=[]))
)]
async fn update(
    State(state): State<AppState>,
    principal: Principal,
    Path(ResourcePath { id }): Path<ResourcePath>,
    Json(input): Json<UpdateEvalRun>,
) -> ApiResult<Json<EvalRunSummary>> {
    principal.control()?;
    status(&input.status)?;
    results(&input.results)?;
    let mut tx = principal.transaction(&state).await?;
    abandon_stale(&mut tx, principal.project_id, Some(id)).await?;
    let current = sqlx::query("SELECT status,credential_id FROM eval_runs WHERE id=$1 AND project_id=$2 FOR UPDATE")
        .bind(id).bind(principal.project_id).fetch_optional(&mut *tx).await?
        .ok_or_else(ApiError::not_found)?;
    if current.try_get::<Option<Uuid>, _>("credential_id")? != Some(principal.credential_id)
        && principal.role != "admin"
    {
        return Err(ApiError::forbidden());
    }
    match current.try_get::<String, _>("status")?.as_str() {
        "running" => {}
        "abandoned" => {
            tx.commit().await?;
            return Err(ApiError::conflict(format!(
                "eval run was abandoned: {}",
                abandoned()
            )));
        }
        _ => return Err(ApiError::conflict("eval run already finished")),
    }
    let row = sqlx::query(&format!("UPDATE eval_runs SET status=$3,results=$4,updated_at=now() WHERE id=$1 AND project_id=$2 RETURNING {SUMMARY}"))
        .bind(id).bind(principal.project_id).bind(&input.status).bind(&input.results)
        .fetch_one(&mut *tx).await.map_err(stored)?;
    let run = summary(&row)?;
    tx.commit().await?;
    Ok(Json(run))
}

/// Newest runs first, without their results documents. Stale `running` runs are
/// marked `abandoned` first.
#[utoipa::path(
    get, path="/api/v2/projects/{project_id}/eval-runs",
    params(("project_id"=Uuid,Path),ListQuery),
    responses((status=200,body=[EvalRunSummary])),
    tag="Evals", security(("bearer"=[]))
)]
async fn list(
    State(state): State<AppState>,
    principal: Principal,
    Query(query): Query<ListQuery>,
) -> ApiResult<Json<Vec<EvalRunSummary>>> {
    let mut tx = principal.transaction(&state).await?;
    abandon_stale(&mut tx, principal.project_id, None).await?;
    let rows = sqlx::query(&format!("SELECT {SUMMARY} FROM eval_runs WHERE project_id=$1 ORDER BY created_at DESC,id DESC LIMIT $2"))
        .bind(principal.project_id).bind(query.limit.unwrap_or(50).clamp(1, 100))
        .fetch_all(&mut *tx).await?;
    tx.commit().await?;
    Ok(Json(rows.iter().map(summary).collect::<Result<_, _>>()?))
}

/// One run with its results document (`abandoned` once stale, as in the list).
#[utoipa::path(
    get, path="/api/v2/projects/{project_id}/eval-runs/{id}",
    params(("project_id"=Uuid,Path),("id"=Uuid,Path)),
    responses((status=200,body=EvalRun),(status=404,description="No such run in this project")),
    tag="Evals", security(("bearer"=[]))
)]
async fn detail(
    State(state): State<AppState>,
    principal: Principal,
    Path(ResourcePath { id }): Path<ResourcePath>,
) -> ApiResult<Json<EvalRun>> {
    let mut tx = principal.transaction(&state).await?;
    abandon_stale(&mut tx, principal.project_id, Some(id)).await?;
    let row = sqlx::query("SELECT * FROM eval_runs WHERE id=$1 AND project_id=$2")
        .bind(id).bind(principal.project_id).fetch_optional(&mut *tx).await?
        .ok_or_else(ApiError::not_found)?;
    tx.commit().await?;
    let status: String = row.try_get("status")?;
    let results: Value = row.try_get("results")?;
    Ok(Json(EvalRun {
        id: row.try_get("id")?,
        project_id: row.try_get("project_id")?,
        suite: row.try_get("suite")?,
        reason: reason(&status, results["error"].as_str().map(str::to_owned)),
        status,
        results,
        created_by: row.try_get("created_by")?,
        created_at: row.try_get("created_at")?,
        updated_at: row.try_get("updated_at")?,
    }))
}
