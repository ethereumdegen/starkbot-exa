//! The disk under `DATA_DIR`: database, WAL and free space ([`report`], shown by
//! `/health/ready` and `GET /api/v3/admin/storage`), Litestream replication status, and
//! the hourly retention job ([`start`]): expired sessions and verification codes, old
//! command receipts and finished runs' `text_delta` events, then a WAL checkpoint while
//! no run executes. Audit tables (`audit_log`, `collaboration_audit`,
//! `secret_access_audit`) are kept. Every delete is a small batch in its own short write
//! transaction, so runs and requests never wait long on the writer.
use crate::{
    AppState,
    auth::{ApiResult, Principal},
    db::{self, DATABASE_FILE, Db},
};
use anyhow::Context;
use axum::{Json, extract::State};
use chrono::{DateTime, Utc};
use serde_json::{Value, json};
use sqlx::Row;
use std::{
    path::{Path, PathBuf},
    sync::LazyLock,
    time::Duration,
};
use tokio::io::{AsyncReadExt, AsyncWriteExt};

/// Readiness reports `disk_low` below this share of free space (percent).
pub const DISK_LOW_PERCENT: u64 = 10;
/// How often retention and the idle WAL checkpoint run.
pub const RETENTION_INTERVAL: Duration = Duration::from_secs(3600);
/// Command receipts (idempotent replay of collaboration commands) are kept this long.
pub const RECEIPT_DAYS: i64 = 30;
/// A finished run's `text_delta` events are kept this long; its messages keep the text.
pub const TEXT_DELTA_DAYS: i64 = 7;
/// Litestream replication is stale when its last sync is older than this, or unknown for
/// this long after the server started.
pub const REPLICATION_STALE_SECS: i64 = 300;
/// Environment variable naming Litestream's status socket (`unix:///path`); set by the
/// container entrypoint only when Litestream wraps the server.
pub const LITESTREAM_STATUS_ENV: &str = "LITESTREAM_STATUS_URL";
const BATCH: i64 = 500;
const MAX_BATCHES: usize = 200;

/// When this process started serving (first touched by [`start`]).
static STARTED: LazyLock<std::time::Instant> = LazyLock::new(std::time::Instant::now);

/// Free and total bytes of the filesystem holding a path.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Disk {
    pub free: u64,
    pub total: u64,
}
impl Disk {
    pub fn low(&self) -> bool {
        self.total > 0 && u128::from(self.free) * 100 < u128::from(self.total) * u128::from(DISK_LOW_PERCENT)
    }
}

/// The filesystem holding `dir` (statvfs: space available to unprivileged users).
pub fn disk(dir: &Path) -> std::io::Result<Disk> {
    #[cfg(test)]
    if let Some(disk) = tests::disk_override(dir) {
        return Ok(disk);
    }
    let stat = rustix::fs::statvfs(dir)?;
    Ok(Disk {
        free: stat.f_bavail.saturating_mul(stat.f_frsize),
        total: stat.f_blocks.saturating_mul(stat.f_frsize),
    })
}

fn file_len(path: &Path) -> u64 {
    std::fs::metadata(path).map(|m| m.len()).unwrap_or(0)
}
/// `(starkbot.db, starkbot.db-wal)` sizes in bytes; 0 when a file is absent.
pub fn database_bytes(data_dir: &Path) -> (u64, u64) {
    let database = data_dir.join(DATABASE_FILE);
    (file_len(&database), file_len(&wal_path(&database)))
}
pub fn wal_path(database: &Path) -> PathBuf {
    let mut name = database.as_os_str().to_owned();
    name.push("-wal");
    PathBuf::from(name)
}

/// Whether a snapshot of the database fits on the disk holding `dir`: the database and
/// WAL size plus 10 %.
pub fn room_for_snapshot(data_dir: &Path, dir: &Path) -> std::io::Result<(bool, u64, u64)> {
    let (database, wal) = database_bytes(data_dir);
    let need = (database + wal).saturating_add((database + wal) / 10);
    let free = disk(dir)?.free;
    Ok((free >= need, need, free))
}

/// Database, WAL and disk figures plus replication status (the readiness and admin
/// storage JSON). Never fails: unknown figures are `null`.
pub async fn report(data_dir: &Path) -> Value {
    let (database, wal) = database_bytes(data_dir);
    let disk = disk(data_dir).ok();
    let replication = replication(data_dir, db::now()).await;
    json!({
        "database_bytes": database,
        "wal_bytes": wal,
        "disk_free_bytes": disk.map(|d| d.free),
        "disk_total_bytes": disk.map(|d| d.total),
        "disk_low": disk.is_some_and(|d| d.low()),
        "replication_stale": replication.stale,
        "replication": {
            "enabled": replication.enabled,
            "status": replication.status,
            "last_sync_at": replication.last_sync_at.map(db::ts),
            "lag_seconds": replication.lag_seconds,
        },
    })
}

/// Litestream replication as seen through its status socket.
#[derive(Debug, Default, PartialEq)]
pub struct Replication {
    pub enabled: bool,
    pub status: Option<String>,
    pub last_sync_at: Option<DateTime<Utc>>,
    pub lag_seconds: Option<i64>,
    pub stale: bool,
}

/// Reads `${LITESTREAM_STATUS_URL}`; disabled when unset.
pub async fn replication(data_dir: &Path, now: DateTime<Utc>) -> Replication {
    let url = std::env::var(LITESTREAM_STATUS_ENV).ok().filter(|v| !v.trim().is_empty());
    replication_from(url.as_deref(), &data_dir.join(DATABASE_FILE), now).await
}

pub(crate) async fn replication_from(url: Option<&str>, database: &Path, now: DateTime<Utc>) -> Replication {
    let Some(url) = url else {
        return Replication::default();
    };
    let status = tokio::time::timeout(Duration::from_secs(1), litestream_status(url, database))
        .await
        .map_err(anyhow::Error::from)
        .and_then(|result| result);
    let (status, last_sync_at) = match status {
        Ok(found) => found,
        Err(error) => {
            tracing::debug!(error=%format!("{error:#}"),"litestream status unavailable");
            (None, None)
        }
    };
    let lag_seconds = last_sync_at.map(|at| (now - at).num_seconds().max(0));
    let started = STARTED.elapsed();
    let stale = match lag_seconds {
        Some(lag) => lag > REPLICATION_STALE_SECS,
        None => started.as_secs() > REPLICATION_STALE_SECS as u64,
    };
    Replication { enabled: true, status, last_sync_at, lag_seconds, stale }
}

/// `GET /list` over Litestream's unix control socket; the entry for `database`.
async fn litestream_status(url: &str, database: &Path) -> anyhow::Result<(Option<String>, Option<DateTime<Utc>>)> {
    let path = url.strip_prefix("unix://").context("LITESTREAM_STATUS_URL must be unix:///path")?;
    let mut stream = tokio::net::UnixStream::connect(path).await.with_context(|| format!("connecting {path}"))?;
    stream.write_all(b"GET /list HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n").await?;
    let mut response = Vec::new();
    stream.take(1 << 20).read_to_end(&mut response).await?;
    let split = response.windows(4).position(|w| w == b"\r\n\r\n").context("malformed HTTP response")?;
    let head = String::from_utf8_lossy(&response[..split]).to_ascii_lowercase();
    anyhow::ensure!(head.split_whitespace().nth(1) == Some("200"), "status {}", head.lines().next().unwrap_or(""));
    let mut body = response[split + 4..].to_vec();
    if head.contains("transfer-encoding: chunked") {
        body = dechunk(&body)?;
    }
    let list: Value = serde_json::from_slice(&body).context("litestream /list is not JSON")?;
    let databases = list["databases"].as_array().cloned().unwrap_or_default();
    let entry = databases
        .iter()
        .find(|d| d["path"].as_str().is_some_and(|p| Path::new(p) == database))
        .or_else(|| databases.iter().find(|d| d["path"].as_str().is_some_and(|p| p.ends_with(DATABASE_FILE))))
        .context("database not listed by litestream")?;
    let last = entry["last_sync_at"]
        .as_str()
        .and_then(|text| DateTime::parse_from_rfc3339(text).ok())
        .map(|at| at.with_timezone(&Utc))
        // Go's zero time means "never synced".
        .filter(|at| at.timestamp() > 0);
    Ok((entry["status"].as_str().map(str::to_owned), last))
}

fn dechunk(mut bytes: &[u8]) -> anyhow::Result<Vec<u8>> {
    let mut out = Vec::new();
    loop {
        let line = bytes.windows(2).position(|w| w == b"\r\n").context("malformed chunk")?;
        let size = usize::from_str_radix(String::from_utf8_lossy(&bytes[..line]).split(';').next().unwrap_or("").trim(), 16)?;
        bytes = &bytes[line + 2..];
        if size == 0 {
            return Ok(out);
        }
        anyhow::ensure!(bytes.len() >= size, "truncated chunk");
        out.extend_from_slice(&bytes[..size]);
        bytes = bytes.get(size + 2..).unwrap_or_default();
    }
}

// ── retention ────────────────────────────────────────────────────────────────

/// Rows removed by one [`retain`] pass.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct Retained {
    pub auth_sessions: u64,
    pub command_receipts: u64,
    pub text_deltas: u64,
    pub futureauth_sessions: u64,
    pub futureauth_verifications: u64,
}

/// Starts the hourly retention job (first pass a minute after boot). Call from `lib::app`.
pub fn start(state: AppState) {
    LazyLock::force(&STARTED);
    tokio::spawn(async move {
        let mut tick = tokio::time::interval_at(tokio::time::Instant::now() + Duration::from_secs(60), RETENTION_INTERVAL);
        tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        loop {
            tokio::select! {
                _ = state.shutdown.cancelled() => break,
                _ = tick.tick() => {
                    match retain(&state, db::now()).await {
                        Ok(retained) => tracing::info!(?retained, "retention pass"),
                        Err(error) => tracing::warn!(error=%format!("{error:#}"), "retention pass failed"),
                    }
                    if let Err(error) = checkpoint_when_idle(&state.db).await {
                        tracing::warn!(error=%format!("{error:#}"), "WAL checkpoint failed");
                    }
                }
            }
        }
    });
}

/// One retention pass at `now`.
pub async fn retain(state: &AppState, now: DateTime<Utc>) -> anyhow::Result<Retained> {
    let mut retained = Retained {
        auth_sessions: batches(
            &state.db,
            "DELETE FROM auth_sessions WHERE id IN (SELECT id FROM auth_sessions WHERE expires_at<$1 ORDER BY expires_at LIMIT $2)",
            db::ts(now),
        )
        .await
        .context("expired browser sessions")?,
        command_receipts: batches(
            &state.db,
            "DELETE FROM command_receipts WHERE rowid IN (SELECT rowid FROM command_receipts WHERE created_at<$1 ORDER BY created_at LIMIT $2)",
            db::ts(now - chrono::Duration::days(RECEIPT_DAYS)),
        )
        .await
        .context("command receipts")?,
        text_deltas: batches(
            &state.db,
            "DELETE FROM events WHERE id IN (SELECT e.id FROM events e JOIN runs r ON r.id=e.run_id
               WHERE e.kind='text_delta' AND e.created_at<$1 AND r.status IN ('succeeded','failed','cancelled')
               ORDER BY e.created_at LIMIT $2)",
            db::ts(now - chrono::Duration::days(TEXT_DELTA_DAYS)),
        )
        .await
        .context("text_delta events")?,
        ..Retained::default()
    };
    // futureauth's own short autocommit deletes (never inside one of ours).
    let (sessions, verifications) = state
        .futureauth
        .cleanup_expired()
        .await
        .map_err(|error| anyhow::anyhow!("futureauth cleanup: {error}"))?;
    retained.futureauth_sessions = sessions;
    retained.futureauth_verifications = verifications;
    Ok(retained)
}

/// Runs `sql` (binds: cutoff, batch size) in short write transactions until a batch
/// deletes fewer than [`BATCH`] rows, at most [`MAX_BATCHES`] per pass.
async fn batches(db: &Db, sql: &str, cutoff: String) -> anyhow::Result<u64> {
    let mut total = 0;
    for _ in 0..MAX_BATCHES {
        let mut tx = db.write().await?;
        let removed = sqlx::query(sql).bind(&cutoff).bind(BATCH).execute(&mut *tx).await?.rows_affected();
        tx.commit().await?;
        total += removed;
        if removed < BATCH as u64 {
            break;
        }
        tokio::task::yield_now().await;
    }
    Ok(total)
}

/// `PRAGMA wal_checkpoint(TRUNCATE)` unless a run holds the scheduler lease. `true` when
/// the checkpoint completed (no reader kept it from resetting the WAL).
pub async fn checkpoint_when_idle(db: &Db) -> anyhow::Result<bool> {
    let busy: bool = sqlx::query_scalar("SELECT COALESCE(expires_at>$1,0) FROM scheduler_lease WHERE singleton=1")
        .bind(db::ts(db::now()))
        .fetch_one(&db.reader)
        .await?;
    if busy {
        return Ok(false);
    }
    let row = sqlx::query("PRAGMA wal_checkpoint(TRUNCATE)").fetch_one(&db.writer).await?;
    Ok(row.try_get::<i64, _>(0)? == 0)
}

// ── route ────────────────────────────────────────────────────────────────────

/// Database, WAL and disk usage, replication status and the retention policy. Admins only.
#[utoipa::path(
    get, path="/api/v3/admin/storage",
    responses(
        (status=200,description="{database_bytes, wal_bytes, disk_free_bytes, disk_total_bytes, disk_low, replication_stale, replication:{enabled,status,last_sync_at,lag_seconds}, retention:{...}}",body=Value),
        (status=401,description="Authentication required"),
        (status=403,description="Admin role with admin authority required"),
    ),
    security(("cookie"=[]),("bearer"=[])),
    tag="Admin"
)]
pub async fn admin_storage(State(state): State<AppState>, principal: Principal) -> ApiResult<Json<Value>> {
    principal.admin()?;
    let mut report = report(&state.config.data_dir).await;
    report["retention"] = json!({
        "interval_seconds": RETENTION_INTERVAL.as_secs(),
        "command_receipts_days": RECEIPT_DAYS,
        "text_delta_events_days": TEXT_DELTA_DAYS,
        "kept": ["audit_log","collaboration_audit","secret_access_audit","messages","runs"],
    });
    Ok(Json(report))
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use std::sync::Mutex;

    static DISKS: Mutex<Vec<(PathBuf, Disk)>> = Mutex::new(Vec::new());

    /// Pretends the filesystem under `dir` has `disk` (test isolation: per data dir).
    pub(crate) fn set_disk(dir: &Path, disk: Disk) {
        let mut disks = DISKS.lock().unwrap();
        disks.retain(|(path, _)| path != dir);
        disks.push((dir.to_owned(), disk));
    }
    pub(super) fn disk_override(dir: &Path) -> Option<Disk> {
        DISKS.lock().unwrap().iter().find(|(path, _)| dir.starts_with(path)).map(|(_, disk)| *disk)
    }

    #[test]
    fn disk_low_below_ten_percent() {
        assert!(Disk { free: 9, total: 100 }.low());
        assert!(!Disk { free: 10, total: 100 }.low());
        assert!(!Disk { free: 0, total: 0 }.low());
        let real = disk(&std::env::temp_dir()).unwrap();
        assert!(real.total > 0 && real.free <= real.total, "{real:?}");
    }

    #[test]
    fn chunked_bodies_decode() {
        assert_eq!(dechunk(b"4\r\nab{}\r\n3;x=1\r\n123\r\n0\r\n\r\n").unwrap(), b"ab{}123");
    }

    /// A fake Litestream control socket answering `GET /list` with `body`. Unix socket
    /// paths are short (104 bytes on macOS), so it lives in /tmp, not the test's data dir.
    async fn serve_list(body: String, chunked: bool) -> (String, crate::db::tests::TempDir) {
        let dir = crate::db::tests::TempDir(PathBuf::from(format!("/tmp/sb-{}", &uuid::Uuid::new_v4().simple().to_string()[..8])));
        std::fs::create_dir_all(&dir.0).unwrap();
        let socket = dir.0.join("ls.sock");
        let listener = tokio::net::UnixListener::bind(&socket).unwrap();
        tokio::spawn(async move {
            while let Ok((mut stream, _)) = listener.accept().await {
                let mut request = vec![0u8; 1024];
                let read = stream.read(&mut request).await.unwrap();
                assert!(String::from_utf8_lossy(&request[..read]).starts_with("GET /list HTTP/1.1\r\n"));
                let response = if chunked {
                    format!("HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n{:x}\r\n{body}\r\n0\r\n\r\n", body.len())
                } else {
                    format!("HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{body}", body.len())
                };
                stream.write_all(response.as_bytes()).await.unwrap();
            }
        });
        (format!("unix://{}", socket.display()), dir)
    }

    #[tokio::test]
    async fn replication_reports_lag_and_staleness_from_the_litestream_socket() {
        let dir = crate::db::tests::TempDir::new();
        let database = dir.0.join(DATABASE_FILE);
        let now = DateTime::parse_from_rfc3339("2026-12-05T23:40:00Z").unwrap().with_timezone(&Utc);
        assert_eq!(replication_from(None, &database, now).await, Replication::default(), "disabled without the variable");
        let body = json!({"databases":[{"path":"/elsewhere/other.db","status":"replicating","last_sync_at":"2026-12-05T00:00:00Z"},
            {"path":database.display().to_string(),"status":"replicating","last_sync_at":"2026-12-05T18:39:41.113826-05:00"}]});
        let (url, _socket_dir) = serve_list(body.to_string(), false).await;
        let fresh = replication_from(Some(&url), &database, now).await;
        assert_eq!((fresh.enabled, fresh.lag_seconds, fresh.stale, fresh.status.as_deref()), (true, Some(18), false, Some("replicating")));
        let later = replication_from(Some(&url), &database, now + chrono::Duration::minutes(6)).await;
        assert_eq!((later.lag_seconds, later.stale), (Some(378), true), "a frozen last sync is stale after 5 minutes");

        let (chunked, _chunked_dir) = serve_list(body.to_string(), true).await;
        assert_eq!(replication_from(Some(&chunked), &database, now).await.lag_seconds, Some(18));
        // An absent socket is unknown (not stale right after start), never an error.
        let missing = replication_from(Some("unix:///nonexistent/litestream.sock"), &database, now).await;
        assert!(missing.enabled && missing.last_sync_at.is_none() && missing.lag_seconds.is_none());
    }
}
