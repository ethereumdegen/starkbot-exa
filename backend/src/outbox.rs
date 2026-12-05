//! Durable realtime events, written inside the domain transaction that caused them.
//! A stream head's position increments in the same write transaction, so positions follow
//! commit order (the single writer serializes every transaction). The publisher and the
//! WebSocket catch-up that read these rows live in `realtime.rs`.
use crate::db;
use serde_json::{Value, json};
use sqlx::SqliteConnection;
use uuid::Uuid;

/// The largest realtime frame; event payloads keep 1 KiB for the envelope.
pub const MAX_EVENT: usize = 256 * 1024;

/// Streams and their resources: `instance` (the nil UUID), `bot`, `channel`, `board`, `session`.
pub fn valid_stream(stream: &str, resource_id: Uuid) -> bool {
    match stream {
        "instance" => resource_id == db::INSTANCE,
        "bot" | "channel" | "board" | "session" => !resource_id.is_nil(),
        _ => false,
    }
}

/// Appends an event to `stream`/`resource_id` and its outbox row; returns the envelope.
pub async fn emit(
    tx: &mut SqliteConnection,
    stream: &str,
    resource_id: Uuid,
    kind: &str,
    data: Value,
) -> anyhow::Result<Value> {
    anyhow::ensure!(valid_stream(stream, resource_id), "invalid realtime resource stream");
    anyhow::ensure!(!kind.is_empty() && kind.len() <= 120, "invalid realtime event kind");
    // Reserve space for the envelope before any durable mutation in this helper.
    anyhow::ensure!(
        serde_json::to_vec(&data)?.len() <= MAX_EVENT - 1024,
        "realtime event payload exceeds frame limit"
    );
    let id = Uuid::new_v4();
    let created_at = db::now();
    let stamp = db::ts(created_at);
    sqlx::query("INSERT INTO realtime_heads(stream,resource_id) VALUES($1,$2) ON CONFLICT DO NOTHING")
        .bind(stream)
        .bind(db::id(resource_id))
        .execute(&mut *tx)
        .await?;
    let position: i64 = sqlx::query_scalar(
        "UPDATE realtime_heads SET position=position+1 WHERE stream=$1 AND resource_id=$2 AND position<9223372036854775806 RETURNING position",
    )
    .bind(stream)
    .bind(db::id(resource_id))
    .fetch_one(&mut *tx)
    .await?;
    sqlx::query("INSERT INTO realtime_events(id,stream,resource_id,position,kind,data,created_at) VALUES($1,$2,$3,$4,$5,$6,$7)")
        .bind(db::id(id))
        .bind(stream)
        .bind(db::id(resource_id))
        .bind(position)
        .bind(kind)
        .bind(&data)
        .bind(&stamp)
        .execute(&mut *tx)
        .await?;
    sqlx::query("INSERT INTO realtime_outbox(event_id,stream,resource_id,position,created_at) VALUES($1,$2,$3,$4,$5)")
        .bind(db::id(id))
        .bind(stream)
        .bind(db::id(resource_id))
        .bind(position)
        .bind(&stamp)
        .execute(&mut *tx)
        .await?;
    Ok(json!({"id":id,"stream":stream,"resource_id":resource_id,"position":position.to_string(),
        "kind":kind,"data":data,"created_at":created_at}))
}

/// A stream's current position (0 before its first event), read in the same transaction
/// as a domain snapshot so the client can resume from it.
pub async fn head(tx: &mut SqliteConnection, stream: &str, resource_id: Uuid) -> anyhow::Result<i64> {
    anyhow::ensure!(valid_stream(stream, resource_id), "invalid realtime resource stream");
    Ok(sqlx::query_scalar("SELECT position FROM realtime_heads WHERE stream=$1 AND resource_id=$2")
        .bind(stream)
        .bind(db::id(resource_id))
        .fetch_optional(&mut *tx)
        .await?
        .unwrap_or(0))
}
