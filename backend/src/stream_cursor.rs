//! `x-stream-cursor` on realtime snapshots. A client that renders a snapshot subscribes to
//! its stream with `after` = this cursor, so it only receives later events instead of
//! replaying the stream's whole retained history.
//!
//! The cursor is the stream head (`outbox::head`) read *before* the handler takes its own
//! snapshot: every event at or below it is already reflected in the response, and an event
//! committed in between is replayed once more (the client reloads; harmless). It is set only
//! on successful `GET`s, so it never reveals a position to a caller the handler refused.
use crate::{AppState, db, outbox};
use axum::{
    extract::{Request, State},
    http::{HeaderValue, Method},
    middleware::Next,
    response::Response,
};
use uuid::Uuid;

pub const HEADER: &str = "x-stream-cursor";

/// Which stream a snapshot route belongs to.
#[derive(Debug, PartialEq)]
enum Target {
    Stream(&'static str, Uuid),
    /// A run's approvals or trace: the run's session stream.
    Run(Uuid),
}

/// Snapshot routes the web client subscribes from (see `web/src`, `useResource`). Channel,
/// board and note snapshots already carry `cursor` in their body.
fn target(path: &str) -> Option<Target> {
    let parts: Vec<&str> = path.strip_prefix("/api/v3/")?.split('/').collect();
    let id = |value: &str| value.parse::<Uuid>().ok();
    Some(match parts.as_slice() {
        ["bots"] | ["channels"] | ["boards"] | ["members"] | ["integrations"] => Target::Stream("instance", db::INSTANCE),
        ["bots", bot, "sessions"] | ["bots", bot, "sessions", "read-state"] | ["bots", bot, "workspace"] => Target::Stream("bot", id(bot)?),
        ["bots", _, "sessions", session] | ["bots", _, "sessions", session, "runs" | "messages" | "inputs" | "todo" | "plans" | "unresolved" | "checkouts"] => {
            Target::Stream("session", id(session)?)
        }
        ["bots", _, "runs", run, "approvals" | "trace"] => Target::Run(id(run)?),
        _ => return None,
    })
}

async fn head(state: &AppState, target: Target) -> anyhow::Result<Option<i64>> {
    let mut tx = state.db.read().await?;
    let (stream, resource) = match target {
        Target::Stream(stream, resource) => (stream, resource),
        Target::Run(run) => {
            let session: Option<String> = sqlx::query_scalar("SELECT session_id FROM runs WHERE id=$1").bind(db::id(run)).fetch_optional(&mut *tx).await?;
            let Some(session) = session.and_then(|value| value.parse().ok()) else { return Ok(None) };
            ("session", session)
        }
    };
    let position = outbox::head(&mut tx, stream, resource).await?;
    tx.commit().await?;
    Ok(Some(position))
}

/// Middleware: adds `x-stream-cursor` to successful snapshot `GET`s.
pub async fn layer(State(state): State<AppState>, request: Request, next: Next) -> Response {
    let target = (request.method() == Method::GET).then(|| target(request.uri().path())).flatten();
    let Some(target) = target else { return next.run(request).await };
    // Unreadable head: serve the snapshot without a cursor (the client then replays).
    let position = head(&state, target).await.unwrap_or_else(|error| {
        tracing::warn!(%error, "stream cursor read failed");
        None
    });
    let mut response = next.run(request).await;
    if let Some(position) = position.filter(|_| response.status().is_success()) {
        response.headers_mut().insert(HEADER, HeaderValue::from(position));
    }
    response
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn snapshot_routes_map_to_their_streams() {
        let (bot, session, run) = (Uuid::new_v4(), Uuid::new_v4(), Uuid::new_v4());
        for path in ["/api/v3/bots", "/api/v3/channels", "/api/v3/boards", "/api/v3/members", "/api/v3/integrations"] {
            assert_eq!(target(path), Some(Target::Stream("instance", db::INSTANCE)), "{path}");
        }
        for suffix in ["sessions", "sessions/read-state", "workspace"] {
            assert_eq!(target(&format!("/api/v3/bots/{bot}/{suffix}")), Some(Target::Stream("bot", bot)), "{suffix}");
        }
        for suffix in ["", "/runs", "/messages", "/inputs", "/todo", "/plans", "/unresolved", "/checkouts"] {
            assert_eq!(target(&format!("/api/v3/bots/{bot}/sessions/{session}{suffix}")), Some(Target::Stream("session", session)), "{suffix}");
        }
        assert_eq!(target(&format!("/api/v3/bots/{bot}/runs/{run}/approvals")), Some(Target::Run(run)));
        assert_eq!(target(&format!("/api/v3/bots/{bot}/runs/{run}/trace")), Some(Target::Run(run)));
        for path in ["/api/v3/me", "/api/v3/bots/x/sessions/y", &format!("/api/v3/bots/{bot}/sessions/{session}/diff"), &format!("/api/v3/channels/{session}")] {
            assert_eq!(target(path), None, "{path}");
        }
    }
}
