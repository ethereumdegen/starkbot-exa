//! Consistent single-file snapshots of the live database, optionally with the generated
//! keys file: `web backup` writes files (default `${DATA_DIR}/backups`), and admins
//! download the same snapshot as a tar from `GET /api/v3/admin/backup`.
//!
//! The snapshot is `VACUUM INTO` on a read-only connection: one read transaction in WAL
//! mode, so the server keeps writing meanwhile and the copy is exactly the last committed
//! state when the snapshot began (uncommitted and later writes are not in it). It is a
//! complete, compacted database file that opens on its own (no `-wal` sidecar).
use crate::{
    AppState,
    auth::{self, ApiError, ApiResult, Principal},
    db::DATABASE_FILE,
    keys::{self, KEYS_FILE},
};
use anyhow::Context;
use axum::{
    Router,
    body::{Body, Bytes},
    extract::{Query, State},
    http::{StatusCode, header},
    response::Response,
    routing::get,
};
use futures_util::Stream;
use serde::Deserialize;
use sqlx::{
    SqlitePool,
    sqlite::{SqliteConnectOptions, SqlitePoolOptions},
};
use std::{
    io::Write,
    path::{Path, PathBuf},
    time::Duration,
};
use tokio::io::AsyncReadExt;

/// Default output directory of `web backup`, under `DATA_DIR`.
pub const BACKUPS_DIR: &str = "backups";
/// The tar member explaining which encryption keys a backup does not carry.
pub const NOTICE_FILE: &str = "BACKUP_NOTICE.txt";
const KEY_NAMES: [&str; 2] = ["INTEGRATION_ENCRYPTION_KEY", "SECRET_STORE_ENCRYPTION_KEY"];
const CHUNK: u64 = 64 * 1024;

/// Writes a snapshot of the database behind `executor` to `dest` (created with mode 0600
/// and synced; it must not exist yet). Removes `dest` and any `-journal` it left on failure.
pub async fn snapshot<'c, E>(executor: E, dest: &Path) -> anyhow::Result<()>
where
    E: sqlx::Executor<'c, Database = sqlx::Sqlite>,
{
    let target = dest.to_str().context("backup path is not valid UTF-8")?.to_owned();
    // VACUUM INTO accepts an existing empty file, which fixes the permissions up front.
    create_private(dest, b"")?;
    let result = async {
        sqlx::query("VACUUM INTO $1")
            .bind(&target)
            .execute(executor)
            .await
            .with_context(|| format!("writing snapshot {}", dest.display()))?;
        std::fs::File::open(dest)?.sync_all()?;
        Ok(())
    }
    .await;
    if result.is_err() {
        let _ = std::fs::remove_file(dest);
        let _ = std::fs::remove_file(format!("{target}-journal"));
    }
    result
}

/// A read-only connection to `${data_dir}/starkbot.db` for a separate process (the
/// server may be running); never creates or migrates the database.
pub async fn open(data_dir: &Path) -> anyhow::Result<SqlitePool> {
    let path = data_dir.join(DATABASE_FILE);
    anyhow::ensure!(path.is_file(), "no database at {}", path.display());
    SqlitePoolOptions::new()
        .max_connections(1)
        .connect_with(
            SqliteConnectOptions::new()
                .filename(&path)
                .read_only(true)
                .busy_timeout(Duration::from_secs(5)),
        )
        .await
        .with_context(|| format!("opening {}", path.display()))
}

/// What [`to_dir`] wrote.
#[derive(Debug)]
pub struct Written {
    pub database: PathBuf,
    /// The copy of `keys.json`, when requested and present.
    pub keys: Option<PathBuf>,
    /// Encryption keys the written files do not carry (see [`notice`]).
    pub keys_not_saved: Vec<&'static str>,
}

/// `web backup`: a snapshot of `${data_dir}/starkbot.db` as `starkbot-<UTC time>.db` in
/// `output` (created 0700), plus `keys-<UTC time>.json` (0600) when `include_keys` and
/// `keys.json` exists. `env_integration`/`env_secret_store` are the environment's key
/// values (they win over the file, as at boot), used to report keys the files miss.
pub async fn to_dir(
    data_dir: &Path,
    output: &Path,
    include_keys: bool,
    env_integration: Option<&str>,
    env_secret_store: Option<&str>,
) -> anyhow::Result<Written> {
    let pool = open(data_dir).await?;
    let stamp = chrono::Utc::now().format("%Y%m%dT%H%M%S%.3fZ");
    let database = output.join(format!("starkbot-{stamp}.db"));
    let result = match create_private_dir(output) {
        Ok(()) => snapshot(&pool, &database).await,
        Err(error) => Err(error),
    };
    pool.close().await;
    result?;
    let stored = read_keys(data_dir)?;
    let (keys, keys_not_saved) = if include_keys {
        let keys = match &stored {
            Some(bytes) => {
                let path = output.join(format!("keys-{stamp}.json"));
                create_private(&path, bytes)?;
                Some(path)
            }
            None => None,
        };
        (keys, keys::not_in_file(stored.as_deref(), env_integration, env_secret_store))
    } else {
        (None, KEY_NAMES.to_vec())
    };
    Ok(Written { database, keys, keys_not_saved })
}

/// The warning for a backup that does not carry `missing` keys; `None` when complete.
pub fn notice(missing: &[&str]) -> Option<String> {
    (!missing.is_empty()).then(|| {
        format!(
            "This backup does not contain {}. Connection secrets and Secrets Store values in \
             starkbot.db are encrypted with these keys: keep their current values (from \
             DATA_DIR/keys.json or the environment) with this backup, or a restore cannot \
             decrypt them.\n",
            missing.join(" and ")
        )
    })
}

fn read_keys(data_dir: &Path) -> anyhow::Result<Option<Vec<u8>>> {
    let path = data_dir.join(KEYS_FILE);
    match std::fs::read(&path) {
        Ok(bytes) => Ok(Some(bytes)),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error).with_context(|| format!("reading {}", path.display())),
    }
}

fn create_private(path: &Path, bytes: &[u8]) -> anyhow::Result<()> {
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
    let mut file = options.open(path).with_context(|| format!("creating {}", path.display()))?;
    file.write_all(bytes)?;
    file.sync_all()?;
    Ok(())
}

pub(crate) fn create_private_dir(path: &Path) -> anyhow::Result<()> {
    let mut builder = std::fs::DirBuilder::new();
    builder.recursive(true);
    #[cfg(unix)]
    std::os::unix::fs::DirBuilderExt::mode(&mut builder, 0o700);
    builder.create(path).with_context(|| format!("creating {}", path.display()))
}

// ── tar ──────────────────────────────────────────────────────────────────────

/// A ustar member header. Sizes beyond the 11-digit octal field use the GNU base-256 form.
fn tar_header(name: &str, size: u64, mode: u32, mtime: u64) -> [u8; 512] {
    fn octal(field: &mut [u8], value: u64) {
        let width = field.len() - 1;
        field[..width].copy_from_slice(format!("{value:0width$o}").as_bytes());
    }
    let mut header = [0u8; 512];
    header[..name.len()].copy_from_slice(name.as_bytes());
    octal(&mut header[100..108], u64::from(mode));
    octal(&mut header[108..116], 0);
    octal(&mut header[116..124], 0);
    if size < 8u64.pow(11) {
        octal(&mut header[124..136], size);
    } else {
        header[124] = 0x80;
        header[128..136].copy_from_slice(&size.to_be_bytes());
    }
    octal(&mut header[136..148], mtime);
    header[148..156].fill(b' ');
    header[156] = b'0';
    header[257..263].copy_from_slice(b"ustar\0");
    header[263..265].copy_from_slice(b"00");
    let sum: u32 = header.iter().map(|&b| u32::from(b)).sum();
    header[148..156].copy_from_slice(format!("{sum:06o}\0 ").as_bytes());
    header
}
fn tar_padding(size: u64) -> usize {
    ((512 - size % 512) % 512) as usize
}

/// `starkbot.db` streamed from `file` (`size` bytes), then the small `members`, then the
/// end-of-archive blocks. `hold` is dropped when the stream ends or is dropped.
fn tar_stream<H: Send + 'static>(
    mut file: tokio::fs::File,
    size: u64,
    mtime: u64,
    members: Vec<(&'static str, Vec<u8>, u32)>,
    hold: H,
) -> (u64, impl Stream<Item = std::io::Result<Bytes>>) {
    let mut suffix = vec![0u8; tar_padding(size)];
    for (name, bytes, mode) in members {
        suffix.extend_from_slice(&tar_header(name, bytes.len() as u64, mode, mtime));
        suffix.extend_from_slice(&bytes);
        suffix.resize(suffix.len() + tar_padding(bytes.len() as u64), 0);
    }
    suffix.resize(suffix.len() + 1024, 0);
    let length = 512 + size + suffix.len() as u64;
    let header = tar_header(DATABASE_FILE, size, 0o600, mtime);
    let stream = async_stream::try_stream! {
        let _hold = hold;
        yield Bytes::copy_from_slice(&header);
        let mut remaining = size;
        while remaining > 0 {
            let mut chunk = vec![0u8; CHUNK.min(remaining) as usize];
            let read = file.read(&mut chunk).await?;
            if read == 0 {
                Err(std::io::Error::new(std::io::ErrorKind::UnexpectedEof, "backup snapshot ended early"))?;
            }
            chunk.truncate(read);
            remaining -= read as u64;
            yield Bytes::from(chunk);
        }
        yield Bytes::from(suffix);
    };
    (length, stream)
}

// ── route ────────────────────────────────────────────────────────────────────

#[derive(Deserialize, utoipa::IntoParams)]
#[into_params(parameter_in = Query)]
pub struct BackupQuery {
    /// Also include `keys.json` (the generated encryption keys). Default false: the tar
    /// then carries `BACKUP_NOTICE.txt` instead, because restored connection secrets and
    /// Secrets Store values need those keys.
    #[serde(default)]
    pub include_keys: bool,
}

#[derive(utoipa::OpenApi)]
#[openapi(paths(download, crate::storage::admin_storage))]
pub struct BackupDoc;

pub fn router() -> Router<AppState> {
    Router::new()
        .route("/api/v3/admin/backup", get(download))
        .route("/api/v3/admin/storage", get(crate::storage::admin_storage))
}

/// Data directories with an admin download in progress (one at a time per instance).
static DOWNLOADS: std::sync::Mutex<Vec<PathBuf>> = std::sync::Mutex::new(Vec::new());
/// The download slot of one data directory, released on drop (when the response body
/// finishes or is abandoned: the unlinked snapshot occupies the disk until then).
struct DownloadSlot(PathBuf);
impl DownloadSlot {
    fn take(data_dir: &Path) -> Option<Self> {
        let mut busy = DOWNLOADS.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        if busy.iter().any(|dir| dir == data_dir) {
            return None;
        }
        busy.push(data_dir.to_owned());
        Some(Self(data_dir.to_owned()))
    }
}
impl Drop for DownloadSlot {
    fn drop(&mut self) {
        DOWNLOADS.lock().unwrap_or_else(std::sync::PoisonError::into_inner).retain(|dir| dir != &self.0);
    }
}

/// Download a consistent snapshot of the instance database as a tar: `starkbot.db`, plus
/// `keys.json` with `include_keys=true`, plus `BACKUP_NOTICE.txt` naming any encryption key
/// the archive does not carry (environment-provided keys are never included). Admins only.
/// The snapshot is staged in `${DATA_DIR}/backups`, so it needs free space of the database
/// size plus 10 %; one download runs at a time.
#[utoipa::path(
    get, path="/api/v3/admin/backup",
    params(BackupQuery),
    responses(
        (status=200,description="application/x-tar attachment: starkbot.db, optional keys.json, optional BACKUP_NOTICE.txt",content_type="application/x-tar"),
        (status=401,description="Authentication required"),
        (status=403,description="Admin role with admin authority required"),
        (status=409,description="Another backup download is in progress"),
        (status=503,description="The snapshot could not be written"),
        (status=507,description="`insufficient_storage`: not enough free disk space to stage the snapshot"),
    ),
    security(("cookie"=[]),("bearer"=[])),
    tag="Admin"
)]
pub async fn download(
    State(state): State<AppState>,
    principal: Principal,
    Query(query): Query<BackupQuery>,
) -> ApiResult<Response> {
    principal.admin()?;
    let failed = |error: anyhow::Error| {
        tracing::warn!(error=%format!("{error:#}"),"backup download failed");
        ApiError::unavailable("backup snapshot could not be written")
    };
    let slot = DownloadSlot::take(&state.config.data_dir)
        .ok_or_else(|| ApiError::conflict("another backup download is in progress; retry when it finishes"))?;
    let dir = state.config.data_dir.join(BACKUPS_DIR);
    create_private_dir(&dir).map_err(failed)?;
    let (room, need, free) = crate::storage::room_for_snapshot(&state.config.data_dir, &dir)
        .context("reading free disk space")
        .map_err(failed)?;
    if !room {
        return Err(ApiError::new(
            StatusCode::INSUFFICIENT_STORAGE,
            "insufficient_storage",
            format!("a backup needs {need} bytes of free disk space to stage the snapshot; {free} are free"),
        ));
    }
    let temporary = dir.join(format!(".download-{}.db", uuid::Uuid::new_v4()));
    snapshot(&state.db.reader, &temporary).await.map_err(failed)?;
    let file = tokio::fs::File::open(&temporary).await;
    // The open handle keeps the unlinked snapshot readable until the response ends, so
    // an aborted download leaves nothing behind.
    let _ = tokio::fs::remove_file(&temporary).await;
    let file = file.context("opening the snapshot").map_err(failed)?;
    let size = file.metadata().await.context("reading the snapshot size").map_err(failed)?.len();
    let stored = read_keys(&state.config.data_dir).map_err(failed)?;
    let mut members = vec![];
    let missing = if query.include_keys {
        let missing = keys::not_in_file(
            stored.as_deref(),
            Some(&state.config.encryption_key),
            Some(&state.config.secrets_encryption_key),
        );
        if let Some(bytes) = stored {
            members.push((KEYS_FILE, bytes, 0o600));
        }
        missing
    } else {
        KEY_NAMES.to_vec()
    };
    if let Some(text) = notice(&missing) {
        members.push((NOTICE_FILE, text.into_bytes(), 0o644));
    }
    let now = chrono::Utc::now();
    let (length, stream) = tar_stream(file, size, now.timestamp().max(0) as u64, members, slot);
    let response = Response::builder()
        .status(StatusCode::OK)
        .header(header::CONTENT_TYPE, "application/x-tar")
        .header(header::CONTENT_LENGTH, length)
        .header(
            header::CONTENT_DISPOSITION,
            format!("attachment; filename=\"starkbot-backup-{}.tar\"", now.format("%Y%m%dT%H%M%SZ")),
        )
        .body(Body::from_stream(stream))
        .map_err(|error| failed(error.into()))?;
    Ok(auth::private_response(response).await)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        auth_tests::{Auth, Browser, Fixture, PUBLIC_URL},
        db::tests::TempDir,
    };
    use axum::http::Request;
    use serde_json::json;
    use std::collections::BTreeMap;
    use tower::ServiceExt;

    /// The members of a tar archive by name.
    fn untar(mut bytes: &[u8]) -> BTreeMap<String, (u32, Vec<u8>)> {
        let mut members = BTreeMap::new();
        while bytes.len() >= 512 && bytes[..512].iter().any(|&b| b != 0) {
            let header = &bytes[..512];
            let text = |range: std::ops::Range<usize>| {
                String::from_utf8(header[range].iter().copied().take_while(|&b| b != 0 && b != b' ').collect()).unwrap()
            };
            let name = text(0..100);
            let mode = u32::from_str_radix(&text(100..108), 8).unwrap();
            let size = usize::from_str_radix(&text(124..136), 8).unwrap();
            let sum: u32 = header.iter().enumerate().map(|(i, &b)| if (148..156).contains(&i) { 32 } else { u32::from(b) }).sum();
            assert_eq!(u32::from_str_radix(&text(148..156), 8).unwrap(), sum, "{name}: checksum");
            assert_eq!(&header[257..263], b"ustar\0");
            members.insert(name, (mode, bytes[512..512 + size].to_vec()));
            bytes = &bytes[512 + size + tar_padding(size as u64)..];
        }
        assert_eq!(bytes, [0u8; 1024], "end-of-archive blocks");
        members
    }

    async fn get(f: &Fixture, path: &str, auth: Auth<'_>) -> (StatusCode, header::HeaderMap, Vec<u8>) {
        let mut request = Request::builder().uri(path);
        match auth {
            Auth::None => {}
            Auth::Browser(browser) => {
                request = request
                    .header(header::COOKIE, format!("starkbot_session={}", browser.token))
                    .header(header::ORIGIN, PUBLIC_URL);
            }
            Auth::Key(key) => request = request.header(header::AUTHORIZATION, format!("Bearer {key}")),
        }
        let response = f.app.clone().oneshot(request.body(Body::empty()).unwrap()).await.unwrap();
        let status = response.status();
        let headers = response.headers().clone();
        let bytes = axum::body::to_bytes(response.into_body(), 64 << 20).await.unwrap();
        (status, headers, bytes.to_vec())
    }

    async fn key(f: &Fixture, browser: &Browser, scope: &str) -> String {
        let (status, _, created) =
            f.call("POST", "/api/v3/keys", Auth::Browser(browser), Some(json!({"name":scope,"scope":scope}))).await;
        assert_eq!(status, StatusCode::OK, "{created}");
        created["key"].as_str().unwrap().to_owned()
    }

    async fn bot_names(database: &Path) -> Vec<String> {
        let pool = SqlitePoolOptions::new()
            .connect_with(SqliteConnectOptions::new().filename(database).read_only(true))
            .await
            .unwrap();
        let check: String = sqlx::query_scalar("PRAGMA integrity_check").fetch_one(&pool).await.unwrap();
        assert_eq!(check, "ok");
        let names = sqlx::query_scalar("SELECT name FROM bots ORDER BY name").fetch_all(&pool).await.unwrap();
        pool.close().await;
        names
    }

    async fn create_bot(f: &Fixture, admin: &Browser, name: &str) {
        let (status, _, body) =
            f.call("POST", "/api/v3/bots", Auth::Browser(admin), Some(json!({"name":name,"color":"#336699"}))).await;
        assert_eq!(status, StatusCode::CREATED, "{body}");
    }

    #[tokio::test]
    async fn admin_download_is_a_consistent_snapshot_of_the_live_database() {
        let f = Fixture::new(&[]).await;
        let admin = f.admin().await;
        create_bot(&f, &admin, "Committed").await;
        // A write transaction stays open (uncommitted) for the whole download: the
        // snapshot neither waits for the writer nor sees its row.
        let mut writer = f.state.db.write().await.unwrap();
        sqlx::query("UPDATE bots SET name='Uncommitted'").execute(&mut *writer).await.unwrap();
        let (status, headers, body) = get(&f, "/api/v3/admin/backup", Auth::Browser(&admin)).await;
        assert_eq!(status, StatusCode::OK, "{}", String::from_utf8_lossy(&body));
        assert_eq!(headers[header::CONTENT_TYPE], "application/x-tar");
        assert_eq!(headers[header::CONTENT_LENGTH], body.len().to_string());
        assert_eq!(headers[header::CACHE_CONTROL], "no-store");
        assert!(headers[header::CONTENT_DISPOSITION].to_str().unwrap().starts_with("attachment; filename=\"starkbot-backup-"));
        writer.rollback().await.unwrap();
        let members = untar(&body);
        assert_eq!(members.keys().collect::<Vec<_>>(), [NOTICE_FILE, DATABASE_FILE], "keys excluded by default");
        let notice = String::from_utf8(members[NOTICE_FILE].1.clone()).unwrap();
        assert!(notice.contains("INTEGRATION_ENCRYPTION_KEY and SECRET_STORE_ENCRYPTION_KEY"), "{notice}");
        let (mode, database) = &members[DATABASE_FILE];
        assert_eq!(*mode, 0o600);
        let dir = TempDir::new();
        let restored = dir.0.join(DATABASE_FILE);
        std::fs::write(&restored, database).unwrap();
        assert_eq!(bot_names(&restored).await, ["Committed"]);
        // The restored file is a working instance database.
        let db = crate::db::Db::open(&dir.0).await.unwrap();
        let admins: i64 = sqlx::query_scalar("SELECT count(*) FROM users WHERE role='admin'").fetch_one(&db.reader).await.unwrap();
        assert_eq!(admins, 1);
        // Nothing is left behind in DATA_DIR.
        let leftovers = std::fs::read_dir(f.state.config.data_dir.join(BACKUPS_DIR)).unwrap().count();
        assert_eq!(leftovers, 0);

        // With the generated keys (none from the environment here): no notice.
        let (status, _, body) = get(&f, "/api/v3/admin/backup?include_keys=true", Auth::Browser(&admin)).await;
        assert_eq!(status, StatusCode::OK);
        let members = untar(&body);
        assert_eq!(members.keys().collect::<Vec<_>>(), [KEYS_FILE, DATABASE_FILE]);
        let keys_json = std::fs::read(f.state.config.data_dir.join(KEYS_FILE)).unwrap();
        assert_eq!(members[KEYS_FILE], (0o600, keys_json));
    }

    #[tokio::test]
    async fn only_admins_with_admin_authority_may_download() {
        let f = Fixture::new(&[("ALLOWED_EMAIL_DOMAINS", "example.com")]).await;
        let admin = f.admin().await;
        let (status, _, _) = get(&f, "/api/v3/admin/backup", Auth::None).await;
        assert_eq!(status, StatusCode::UNAUTHORIZED);
        let (status, body, member) = f.sign_in("member@example.com").await;
        assert_eq!(status, StatusCode::OK, "{body}");
        let member = member.unwrap();
        let (status, _, body) = get(&f, "/api/v3/admin/backup", Auth::Browser(&member)).await;
        assert_eq!(status, StatusCode::FORBIDDEN);
        assert_eq!(serde_json::from_slice::<serde_json::Value>(&body).unwrap()["error"]["code"], "forbidden");
        let member_key = key(&f, &member, "control").await;
        assert_eq!(get(&f, "/api/v3/admin/backup", Auth::Key(&member_key)).await.0, StatusCode::FORBIDDEN);
        sqlx::query("UPDATE users SET role='viewer',version=version+1 WHERE email='member@example.com'")
            .execute(&f.state.db.writer)
            .await
            .unwrap();
        assert_eq!(get(&f, "/api/v3/admin/backup", Auth::Browser(&member)).await.0, StatusCode::FORBIDDEN);
        // An admin's key needs admin scope.
        for scope in ["read", "control"] {
            let key = key(&f, &admin, scope).await;
            assert_eq!(get(&f, "/api/v3/admin/backup", Auth::Key(&key)).await.0, StatusCode::FORBIDDEN, "{scope} key");
        }
        let key = key(&f, &admin, "admin").await;
        let (status, _, body) = get(&f, "/api/v3/admin/backup", Auth::Key(&key)).await;
        assert_eq!(status, StatusCode::OK);
        assert!(untar(&body).contains_key(DATABASE_FILE));
    }

    #[tokio::test]
    async fn command_backup_of_a_running_instance_writes_snapshot_and_keys() {
        let f = Fixture::new(&[]).await;
        let admin = f.admin().await;
        create_bot(&f, &admin, "Live").await;
        let data_dir = f.state.config.data_dir.clone();
        let out = TempDir::new();
        let output = out.0.join("nested");
        // The server's pools stay open: this is a second connection, as `web backup` is.
        let written = to_dir(&data_dir, &output, true, None, None).await.unwrap();
        assert_eq!(bot_names(&written.database).await, ["Live"]);
        let keys = written.keys.as_ref().expect("keys copied");
        assert_eq!(std::fs::read(keys).unwrap(), std::fs::read(data_dir.join(KEYS_FILE)).unwrap());
        assert!(written.keys_not_saved.is_empty(), "{:?}", written.keys_not_saved);
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = |path: &Path| std::fs::metadata(path).unwrap().permissions().mode() & 0o777;
            assert_eq!((mode(&output), mode(&written.database), mode(keys)), (0o700, 0o600, 0o600));
        }
        // An environment key differs from the file: the copy cannot restore it. Built at
        // runtime so the source holds no key-shaped literal for secret scanners.
        let env_key = {
            use base64::{Engine, engine::general_purpose::STANDARD};
            STANDARD.encode(b"ABCDEFGHIJKLMNOPQRSTUVWXYZ012345")
        };
        let other = to_dir(&data_dir, &out.0.join("env"), true, Some(&env_key), None).await.unwrap();
        assert_eq!(other.keys_not_saved, ["INTEGRATION_ENCRYPTION_KEY"]);
        let db_only = to_dir(&data_dir, &out.0.join("db-only"), false, None, None).await.unwrap();
        assert!(db_only.keys.is_none());
        assert_eq!(db_only.keys_not_saved, KEY_NAMES);
        assert!(notice(&db_only.keys_not_saved).is_some() && notice(&[]).is_none());
        // A missing database is an error, never created.
        let empty = TempDir::new();
        assert!(to_dir(&empty.0, &out.0.join("none"), false, None, None).await.is_err());
        assert!(!empty.0.join(DATABASE_FILE).exists());
    }

    #[tokio::test]
    async fn download_needs_free_space_and_runs_one_at_a_time() {
        use crate::storage::{Disk, tests::set_disk};
        let f = Fixture::new(&[]).await;
        let admin = f.admin().await;
        let data_dir = f.state.config.data_dir.clone();
        set_disk(&data_dir, Disk { free: 1024, total: 1 << 30 });
        let (status, _, body) = get(&f, "/api/v3/admin/backup", Auth::Browser(&admin)).await;
        assert_eq!(status, StatusCode::INSUFFICIENT_STORAGE, "{}", String::from_utf8_lossy(&body));
        assert_eq!(serde_json::from_slice::<serde_json::Value>(&body).unwrap()["error"]["code"], "insufficient_storage");
        assert_eq!(std::fs::read_dir(data_dir.join(BACKUPS_DIR)).unwrap().count(), 0, "nothing staged");

        set_disk(&data_dir, Disk { free: 1 << 40, total: 1 << 41 });
        let busy = DownloadSlot::take(&data_dir).expect("free slot");
        let (status, _, body) = get(&f, "/api/v3/admin/backup", Auth::Browser(&admin)).await;
        assert_eq!(status, StatusCode::CONFLICT, "{}", String::from_utf8_lossy(&body));
        drop(busy);
        let (status, _, body) = get(&f, "/api/v3/admin/backup", Auth::Browser(&admin)).await;
        assert_eq!(status, StatusCode::OK);
        assert!(untar(&body).contains_key(DATABASE_FILE));
        assert!(DownloadSlot::take(&data_dir).is_some(), "the finished download released its slot");
    }

    #[tokio::test]
    async fn failed_snapshot_removes_the_file_and_its_journal() {
        let f = Fixture::new(&[]).await;
        let pool = open(&f.state.config.data_dir).await.unwrap();
        pool.close().await;
        let dir = TempDir::new();
        let dest = dir.0.join("snapshot.db");
        std::fs::write(dir.0.join("snapshot.db-journal"), b"partial").unwrap();
        assert!(snapshot(&pool, &dest).await.is_err());
        assert_eq!(std::fs::read_dir(&dir.0).unwrap().count(), 0, "no snapshot or -journal left");
    }

    #[tokio::test]
    async fn admin_storage_reports_database_wal_and_disk() {
        let f = Fixture::new(&[("ALLOWED_EMAIL_DOMAINS", "example.com")]).await;
        let admin = f.admin().await;
        crate::storage::tests::set_disk(&f.state.config.data_dir, crate::storage::Disk { free: 5, total: 100 });
        let (status, _, body) = get(&f, "/api/v3/admin/storage", Auth::Browser(&admin)).await;
        assert_eq!(status, StatusCode::OK);
        let report: serde_json::Value = serde_json::from_slice(&body).unwrap();
        assert!(report["database_bytes"].as_u64().unwrap() > 0, "{report}");
        assert!(report["wal_bytes"].is_u64());
        assert_eq!((report["disk_free_bytes"].as_u64(), report["disk_low"].as_bool()), (Some(5), Some(true)));
        assert_eq!(report["replication"]["enabled"], false);
        assert_eq!(report["replication_stale"], false);
        assert_eq!(report["retention"]["command_receipts_days"], 30);
        let (_, _, member) = f.sign_in("member@example.com").await;
        let (status, _, _) = get(&f, "/api/v3/admin/storage", Auth::Browser(&member.unwrap())).await;
        assert_eq!(status, StatusCode::FORBIDDEN);
    }
}
