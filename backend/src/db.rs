//! The SQLite database: `${DATA_DIR}/starkbot.db` in WAL mode, one writer connection and a
//! read-only pool. Every transaction that writes starts with `BEGIN IMMEDIATE` on the
//! writer ([`Db::write`]): writes are serialized by the pool and never fail with a lock
//! upgrade (`SQLITE_BUSY`). Never hold a write transaction across network I/O, and never
//! open a second write transaction (or call futureauth) while holding one: the writer has
//! exactly one connection, so that waits until the acquire timeout.
//!
//! Commits are durable across a host crash (`synchronous=FULL`), the WAL is truncated
//! back to [`JOURNAL_SIZE_LIMIT`] after checkpoints, and a writer connection that SQLite
//! left outside the transaction sqlx believes is open (an automatic rollback after
//! `SQLITE_FULL` or `SQLITE_IOERR`) is replaced instead of refusing every later write.
use anyhow::{Context, bail};
use chrono::{DateTime, SecondsFormat, Utc};
use sqlx::{
    Connection, Row, Sqlite, SqliteConnection, SqlitePool, Transaction,
    sqlite::{SqliteConnectOptions, SqliteJournalMode, SqlitePoolOptions, SqliteRow, SqliteSynchronous},
};
use std::{path::Path, time::Duration};
use uuid::{Uuid, fmt::Hyphenated};

pub static MIGRATOR: sqlx::migrate::Migrator = sqlx::migrate!("./migrations");
pub const DATABASE_FILE: &str = "starkbot.db";
/// The resource of the `instance` realtime stream.
pub const INSTANCE: Uuid = Uuid::nil();
/// How long a writer waits for the single write connection.
const WRITE_ACQUIRE: Duration = Duration::from_secs(30);
const READ_CONNECTIONS: u32 = 8;
/// The WAL is truncated to this size after a checkpoint (`PRAGMA journal_size_limit`).
pub const JOURNAL_SIZE_LIMIT: u64 = 64 * 1024 * 1024;
/// Pre-migration snapshots kept in `${DATA_DIR}/backups`, counting a new one.
pub const PRE_MIGRATE_KEEP: usize = 2;
/// `backups/replaced-<time>` directories (databases a restore drop replaced) kept.
pub const REPLACED_KEEP: usize = 2;
/// Free space a pre-migration snapshot needs, as a percentage of the database and WAL
/// size: the copy itself plus room for the migration to grow the live database.
const PRE_MIGRATE_HEADROOM_PERCENT: u64 = 120;

pub type Tx = Transaction<'static, Sqlite>;

#[derive(Clone, Debug)]
pub struct Db {
    pub writer: SqlitePool,
    pub reader: SqlitePool,
}

fn options(path: &Path) -> SqliteConnectOptions {
    SqliteConnectOptions::new()
        .filename(path)
        .journal_mode(SqliteJournalMode::Wal)
        .synchronous(SqliteSynchronous::Full)
        .foreign_keys(true)
        .busy_timeout(Duration::from_secs(5))
        .pragma("journal_size_limit", JOURNAL_SIZE_LIMIT.to_string())
}

impl Db {
    /// Opens (creating when missing) `${data_dir}/starkbot.db` and applies migrations
    /// (after a snapshot when the database already has data, see [`migrate`]).
    pub async fn open(data_dir: &Path) -> anyhow::Result<Self> {
        std::fs::create_dir_all(data_dir)
            .with_context(|| format!("creating DATA_DIR {}", data_dir.display()))?;
        let path = data_dir.join(DATABASE_FILE);
        if let Err(error) = prune_replaced(&data_dir.join(crate::backup::BACKUPS_DIR), REPLACED_KEEP) {
            tracing::warn!(error=%format!("{error:#}"), "could not prune old replaced-* restore directories");
        }
        migrate(data_dir, &path).await?;
        let writer = SqlitePoolOptions::new()
            .max_connections(1)
            .min_connections(1)
            .acquire_timeout(WRITE_ACQUIRE)
            .idle_timeout(None)
            .max_lifetime(None)
            .before_acquire(|connection, _| Box::pin(async move { Ok(writer_usable(connection)) }))
            .connect_with(options(&path))
            .await
            .with_context(|| format!("opening {}", path.display()))?;
        let reader = SqlitePoolOptions::new()
            .max_connections(READ_CONNECTIONS)
            .min_connections(0)
            .acquire_timeout(Duration::from_secs(10))
            .connect_with(options(&path).read_only(true))
            .await
            .with_context(|| format!("opening {} for reading", path.display()))?;
        Ok(Self { writer, reader })
    }
    /// A write transaction: `BEGIN IMMEDIATE` on the single writer connection.
    pub async fn write(&self) -> sqlx::Result<Tx> {
        self.writer.begin_with("BEGIN IMMEDIATE").await
    }
    /// A read transaction: one consistent snapshot on the read pool.
    pub async fn read(&self) -> sqlx::Result<Tx> {
        self.reader.begin().await
    }
    /// Closes the readers, then the writer: the last connection to close checkpoints the
    /// WAL and removes the `-wal` and `-shm` files. Waits for checked-out connections.
    pub async fn close(&self) {
        self.reader.close().await;
        self.writer.close().await;
    }
}

/// Checked (after the pool's ping, which runs any rollback a dropped transaction queued)
/// each time the writer is handed out. On `SQLITE_FULL`/`SQLITE_IOERR` SQLite rolls the
/// transaction back itself, sqlx's own ROLLBACK then fails and its transaction depth stays
/// at 1, so every later `BEGIN` would be refused until a restart. Such a connection is
/// closed and a fresh one opened.
fn writer_usable(connection: &mut SqliteConnection) -> bool {
    let usable = !connection.is_in_transaction();
    if !usable {
        tracing::warn!("replacing the database writer connection: it was left inside a failed transaction (disk full or I/O error)");
    }
    usable
}

/// Applies pending migrations on a dedicated connection with foreign keys off (so a
/// migration may rebuild a referenced table), then requires `PRAGMA foreign_key_check`
/// to be clean. Refuses a database migrated by a newer build. Before migrating a
/// database that already has data, snapshots it to
/// `${DATA_DIR}/backups/pre-migrate-<from>-to-<to>-<time>.db` when the disk has room
/// ([`pre_migrate_snapshot`]).
async fn migrate(data_dir: &Path, path: &Path) -> anyhow::Result<()> {
    let mut connection = SqliteConnection::connect_with(&options(path).create_if_missing(true).foreign_keys(false))
        .await
        .with_context(|| format!("opening {}", path.display()))?;
    let result = migrate_on(&mut connection, data_dir).await;
    let _ = connection.close().await;
    result
}

async fn migrate_on(connection: &mut SqliteConnection, data_dir: &Path) -> anyhow::Result<()> {
    let tracked: bool = sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type='table' AND name='_sqlx_migrations')")
        .fetch_one(&mut *connection)
        .await?;
    let applied: Vec<i64> = if tracked {
        sqlx::query_scalar("SELECT version FROM _sqlx_migrations ORDER BY version").fetch_all(&mut *connection).await?
    } else {
        Vec::new()
    };
    let known: Vec<i64> = MIGRATOR.iter().map(|migration| migration.version).collect();
    if let Some(newer) = applied.iter().copied().filter(|version| !known.contains(version)).max() {
        bail!(
            "this database was upgraded by a newer starkbot-exa (migration {newer}; this build knows up to {}); restore the pre-migrate snapshot from {} or run a newer image",
            known.iter().max().copied().unwrap_or(0),
            data_dir.join(crate::backup::BACKUPS_DIR).display()
        );
    }
    let pending: Vec<i64> = known.iter().copied().filter(|version| !applied.contains(version)).collect();
    if let (Some(from), Some(to)) = (applied.iter().max(), pending.iter().max()) {
        pre_migrate_snapshot(connection, data_dir, *from, *to).await;
    }
    MIGRATOR.run(&mut *connection).await.context("applying database migrations")?;
    let violations = sqlx::query("PRAGMA foreign_key_check").fetch_all(&mut *connection).await?;
    if let Some(first) = violations.first() {
        bail!(
            "database migrations left {} foreign key violation(s), first in table {}",
            violations.len(),
            first.try_get::<String, _>(0).unwrap_or_default()
        );
    }
    Ok(())
}

/// Best effort: a failed or skipped snapshot is logged and migration continues. Older
/// snapshots are pruned first (keeping [`PRE_MIGRATE_KEEP`] including the new one); the
/// snapshot is then taken only when the disk still has
/// [`PRE_MIGRATE_HEADROOM_PERCENT`] % of the database and WAL size free.
async fn pre_migrate_snapshot(connection: &mut SqliteConnection, data_dir: &Path, from: i64, to: i64) {
    let dir = data_dir.join(crate::backup::BACKUPS_DIR);
    let result = async {
        crate::backup::create_private_dir(&dir)?;
        prune_pre_migrate(&dir, PRE_MIGRATE_KEEP - 1)?;
        let (database, wal) = crate::storage::database_bytes(data_dir);
        let need = u64::try_from(u128::from(database + wal) * u128::from(PRE_MIGRATE_HEADROOM_PERCENT) / 100).unwrap_or(u64::MAX);
        let free = crate::storage::disk(&dir)?.free;
        if free < need {
            tracing::warn!(need_bytes = need, free_bytes = free, "not enough free disk space for a pre-migration snapshot; migrating without one");
            return Ok(None);
        }
        let dest = dir.join(format!("pre-migrate-{from}-to-{to}-{}.db", Utc::now().format("%Y%m%dT%H%M%S%.3fZ")));
        crate::backup::snapshot(&mut *connection, &dest).await?;
        Ok::<_, anyhow::Error>(Some(dest))
    }
    .await;
    match result {
        Ok(Some(dest)) => tracing::info!(snapshot=%dest.display(), from, to, "snapshot taken before migrating the database"),
        Ok(None) => {}
        Err(error) => tracing::warn!(error=%format!("{error:#}"), "pre-migration snapshot failed; migrating without one"),
    }
}

/// Keeps the newest `keep` `pre-migrate-*.db` files (by the time in their name).
fn prune_pre_migrate(dir: &Path, keep: usize) -> anyhow::Result<()> {
    let mut snapshots: Vec<(String, std::path::PathBuf)> = std::fs::read_dir(dir)?
        .filter_map(Result::ok)
        .filter_map(|entry| {
            let name = entry.file_name().into_string().ok()?;
            let stem = name.strip_prefix("pre-migrate-")?.strip_suffix(".db")?;
            Some((stem.rsplit('-').next()?.to_owned(), entry.path()))
        })
        .collect();
    snapshots.sort();
    let excess = snapshots.len().saturating_sub(keep);
    for (_, path) in snapshots.into_iter().take(excess) {
        std::fs::remove_file(&path).with_context(|| format!("removing {}", path.display()))?;
    }
    Ok(())
}

/// Keeps the newest `keep` `replaced-<UTC time>` directories the entrypoint's restore drop
/// leaves in `dir` (their names sort by time). Absent `dir`: nothing to do.
fn prune_replaced(dir: &Path, keep: usize) -> anyhow::Result<()> {
    let entries = match std::fs::read_dir(dir) {
        Ok(entries) => entries,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(error) => return Err(error.into()),
    };
    let mut replaced: Vec<(String, std::path::PathBuf)> = entries
        .filter_map(Result::ok)
        .filter(|entry| entry.file_type().is_ok_and(|kind| kind.is_dir()))
        .filter_map(|entry| {
            let name = entry.file_name().into_string().ok()?;
            name.starts_with("replaced-").then(|| (name, entry.path()))
        })
        .collect();
    replaced.sort();
    let excess = replaced.len().saturating_sub(keep);
    for (_, path) in replaced.into_iter().take(excess) {
        std::fs::remove_dir_all(&path).with_context(|| format!("removing {}", path.display()))?;
        tracing::info!(removed=%path.display(), "pruned an old restore-replaced database directory");
    }
    Ok(())
}

/// The canonical timestamp text: RFC 3339 UTC, six fractional digits, `Z`.
pub fn ts(time: DateTime<Utc>) -> String {
    time.to_rfc3339_opts(SecondsFormat::Micros, true)
}
/// The current time, truncated to the stored precision (microseconds).
pub fn now() -> DateTime<Utc> {
    let now = Utc::now();
    DateTime::from_timestamp_micros(now.timestamp_micros()).unwrap_or(now)
}
/// Bind form of a UUID: TEXT, lowercase hyphenated.
pub fn id(value: Uuid) -> Hyphenated {
    value.hyphenated()
}
pub fn opt_id(value: Option<Uuid>) -> Option<Hyphenated> {
    value.map(Uuid::hyphenated)
}

/// Decoding helpers for the TEXT representations.
pub trait RowExt {
    fn uuid(&self, column: &str) -> sqlx::Result<Uuid>;
    fn opt_uuid(&self, column: &str) -> sqlx::Result<Option<Uuid>>;
    fn time(&self, column: &str) -> sqlx::Result<DateTime<Utc>>;
    fn opt_time(&self, column: &str) -> sqlx::Result<Option<DateTime<Utc>>>;
}
impl RowExt for SqliteRow {
    fn uuid(&self, column: &str) -> sqlx::Result<Uuid> {
        Ok(self.try_get::<Hyphenated, _>(column)?.into_uuid())
    }
    fn opt_uuid(&self, column: &str) -> sqlx::Result<Option<Uuid>> {
        Ok(self.try_get::<Option<Hyphenated>, _>(column)?.map(Hyphenated::into_uuid))
    }
    fn time(&self, column: &str) -> sqlx::Result<DateTime<Utc>> {
        self.try_get(column)
    }
    fn opt_time(&self, column: &str) -> sqlx::Result<Option<DateTime<Utc>>> {
        self.try_get(column)
    }
}

/// An FTS5 query for plain user text: every word becomes a quoted phrase and all are
/// required (Postgres `plainto_tsquery` semantics). `None` when the text has no words.
pub fn fts_query(text: &str) -> Option<String> {
    let terms: Vec<String> = text
        .split_whitespace()
        .take(32)
        .map(|word| format!("\"{}\"", word.replace('"', "\"\"")))
        .collect();
    (!terms.is_empty()).then(|| terms.join(" "))
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use serde_json::json;
    use std::path::PathBuf;

    /// A fresh data directory removed when dropped.
    pub(crate) struct TempDir(pub PathBuf);
    impl TempDir {
        pub(crate) fn new() -> Self {
            let path = std::env::temp_dir().join(format!("starkbot-test-{}", Uuid::new_v4()));
            std::fs::create_dir_all(&path).expect("create temp dir");
            Self(path)
        }
    }
    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    #[tokio::test]
    async fn migrates_from_empty_in_wal_mode_with_foreign_keys() {
        let dir = TempDir::new();
        let db = Db::open(&dir.0).await.unwrap();
        assert!(dir.0.join(DATABASE_FILE).exists());
        let mode: String = sqlx::query_scalar("PRAGMA journal_mode").fetch_one(&db.writer).await.unwrap();
        assert_eq!(mode, "wal");
        let mode: String = sqlx::query_scalar("PRAGMA journal_mode").fetch_one(&db.reader).await.unwrap();
        assert_eq!(mode, "wal");
        let keys: i64 = sqlx::query_scalar("PRAGMA foreign_keys").fetch_one(&db.writer).await.unwrap();
        assert_eq!(keys, 1);
        let lease: i64 = sqlx::query_scalar("SELECT count(*) FROM scheduler_lease").fetch_one(&db.reader).await.unwrap();
        assert_eq!(lease, 1);
        let channel: String = sqlx::query_scalar("SELECT name FROM channels WHERE is_default").fetch_one(&db.reader).await.unwrap();
        assert_eq!(channel, "General");
        // The read pool never writes.
        assert!(sqlx::query("DELETE FROM settings").execute(&db.reader).await.is_err());
        // Reopening an existing database applies nothing new.
        drop(db);
        let db = Db::open(&dir.0).await.unwrap();
        let applied: i64 = sqlx::query_scalar("SELECT count(*) FROM _sqlx_migrations").fetch_one(&db.reader).await.unwrap();
        assert_eq!(applied, MIGRATOR.iter().count() as i64);
    }

    #[tokio::test]
    async fn concurrent_write_transactions_serialize_without_busy_errors() {
        let dir = TempDir::new();
        let db = Db::open(&dir.0).await.unwrap();
        // Each transaction reads then writes (the lock-upgrade pattern that fails with
        // SQLITE_BUSY under deferred BEGIN) and sleeps while holding the writer.
        let mut tasks = Vec::new();
        for _ in 0..8 {
            let db = db.clone();
            tasks.push(tokio::spawn(async move {
                let mut tx = db.write().await?;
                let token: i64 = sqlx::query_scalar("SELECT token FROM scheduler_lease WHERE singleton=1")
                    .fetch_one(&mut *tx)
                    .await?;
                tokio::time::sleep(Duration::from_millis(20)).await;
                sqlx::query("UPDATE scheduler_lease SET token=$1 WHERE singleton=1")
                    .bind(token + 1)
                    .execute(&mut *tx)
                    .await?;
                tx.commit().await?;
                Ok::<_, sqlx::Error>(())
            }));
        }
        // Readers keep their own snapshots while the writers run.
        let mut snapshot = db.read().await.unwrap();
        let before: i64 = sqlx::query_scalar("SELECT token FROM scheduler_lease").fetch_one(&mut *snapshot).await.unwrap();
        for task in tasks {
            task.await.unwrap().unwrap();
        }
        let during: i64 = sqlx::query_scalar("SELECT token FROM scheduler_lease").fetch_one(&mut *snapshot).await.unwrap();
        assert_eq!(before, during, "a read transaction sees one snapshot");
        snapshot.commit().await.unwrap();
        let token: i64 = sqlx::query_scalar("SELECT token FROM scheduler_lease").fetch_one(&db.reader).await.unwrap();
        assert_eq!(token, 8, "no lost update: every read-modify-write was serialized");
    }

    #[tokio::test]
    async fn write_transactions_begin_immediate() {
        let dir = TempDir::new();
        let db = Db::open(&dir.0).await.unwrap();
        let tx = db.write().await.unwrap();
        // The write lock is held from BEGIN: another connection cannot write, even though
        // this transaction has not written yet.
        let other = SqlitePoolOptions::new()
            .max_connections(1)
            .connect_with(options(&dir.0.join(DATABASE_FILE)).busy_timeout(Duration::from_millis(50)))
            .await
            .unwrap();
        let error = sqlx::query("UPDATE settings SET updated_at=NULL").execute(&other).await.unwrap_err();
        assert!(error.to_string().contains("locked"), "{error}");
        tx.rollback().await.unwrap();
        sqlx::query("UPDATE settings SET updated_at=NULL").execute(&other).await.unwrap();
    }

    #[tokio::test]
    async fn schema_conventions_hold() {
        let dir = TempDir::new();
        let db = Db::open(&dir.0).await.unwrap();
        let mut tx = db.write().await.unwrap();
        let now = ts(now());
        assert_eq!(now.len(), 27);
        assert!(now.ends_with('Z'));
        let user = Uuid::new_v4();
        sqlx::query("INSERT INTO users(id,futureauth_user_id,email,display_name,role,created_at) VALUES($1,'fa1','a@example.com','A','admin',$2)")
            .bind(id(user)).bind(&now).execute(&mut *tx).await.unwrap();
        // STRICT refuses a UUID bound as a BLOB.
        let blob = sqlx::query("INSERT INTO bots(id,name,color,created_at,updated_at) VALUES($1,'b','#000000',$2,$2)")
            .bind(Uuid::new_v4()).bind(&now).execute(&mut *tx).await;
        assert!(blob.is_err(), "a raw Uuid binds as a BLOB and is refused");
        let bot = Uuid::new_v4();
        sqlx::query("INSERT INTO bots(id,name,color,created_by,created_at,updated_at) VALUES($1,'b','#000000',$2,$3,$3)")
            .bind(id(bot)).bind(id(user)).bind(&now).execute(&mut *tx).await.unwrap();
        let session = Uuid::new_v4();
        sqlx::query("INSERT INTO sessions(id,bot_id,policy,updated_at,created_at) VALUES($1,$2,'{}',$3,$3)")
            .bind(id(session)).bind(id(bot)).bind(&now).execute(&mut *tx).await.unwrap();
        let run = Uuid::new_v4();
        sqlx::query("INSERT INTO runs(id,session_id,status,created_at) VALUES($1,$2,'queued',$3)")
            .bind(id(run)).bind(id(session)).bind(&now).execute(&mut *tx).await.unwrap();
        // The json_extract expression index backs ON CONFLICT DO NOTHING for tool results.
        let tool = json!({"role":"tool","tool_call_id":"call-1","text":"first"});
        let insert = "INSERT INTO messages(session_id,run_id,message,created_at) VALUES($1,$2,$3,$4) ON CONFLICT DO NOTHING RETURNING id";
        let first: Option<i64> = sqlx::query_scalar(insert).bind(id(session)).bind(id(run)).bind(&tool).bind(&now).fetch_optional(&mut *tx).await.unwrap();
        assert!(first.is_some());
        let duplicate = json!({"role":"tool","tool_call_id":"call-1","text":"second"});
        let second: Option<i64> = sqlx::query_scalar(insert).bind(id(session)).bind(id(run)).bind(&duplicate).bind(&now).fetch_optional(&mut *tx).await.unwrap();
        assert!(second.is_none(), "a second result for the same call is ignored");
        let other = json!({"role":"tool","tool_call_id":"call-2","text":"other"});
        let third: Option<i64> = sqlx::query_scalar(insert).bind(id(session)).bind(id(run)).bind(&other).bind(&now).fetch_optional(&mut *tx).await.unwrap();
        assert!(third.is_some());
        for assistant in 0..2 {
            let message = json!({"role":"assistant","text":format!("reply {assistant}")});
            let inserted: Option<i64> = sqlx::query_scalar(insert).bind(id(session)).bind(id(run)).bind(&message).bind(&now).fetch_optional(&mut *tx).await.unwrap();
            assert!(inserted.is_some(), "non-tool messages are never deduplicated");
        }
        let plan: Vec<String> = sqlx::query("EXPLAIN QUERY PLAN SELECT id FROM messages WHERE run_id=$1 AND json_extract(message,'$.tool_call_id')='call-1' AND json_extract(message,'$.role')='tool'")
            .bind(id(run)).fetch_all(&mut *tx).await.unwrap().iter().map(|r| r.get::<String, _>("detail")).collect();
        assert!(plan.iter().any(|d| d.contains("messages_tool_result")), "{plan:?}");
        // Read back through the TEXT helpers.
        let row = sqlx::query("SELECT id,created_at FROM runs WHERE id=$1").bind(id(run)).fetch_one(&mut *tx).await.unwrap();
        assert_eq!(row.uuid("id").unwrap(), run);
        assert_eq!(ts(row.time("created_at").unwrap()), now);
        tx.commit().await.unwrap();
    }

    #[tokio::test]
    async fn chat_search_uses_fts5_and_follows_edits_and_deletes() {
        let dir = TempDir::new();
        let db = Db::open(&dir.0).await.unwrap();
        let now = ts(now());
        let mut tx = db.write().await.unwrap();
        let user = Uuid::new_v4();
        sqlx::query("INSERT INTO users(id,futureauth_user_id,email,display_name,role,created_at) VALUES($1,'fa1','a@example.com','A','admin',$2)")
            .bind(id(user)).bind(&now).execute(&mut *tx).await.unwrap();
        let channel: String = sqlx::query_scalar("SELECT id FROM channels WHERE is_default").fetch_one(&mut *tx).await.unwrap();
        let mut ids = Vec::new();
        for (position, body) in ["Deploy the Release today", "release notes are \"ready\"", "unrelated chatter"].iter().enumerate() {
            let message = Uuid::new_v4();
            sqlx::query("INSERT INTO chat_messages(id,channel_id,author_id,body,position,created_at) VALUES($1,$2,$3,$4,$5,$6)")
                .bind(id(message)).bind(&channel).bind(id(user)).bind(body).bind(position as i64 + 1).bind(&now)
                .execute(&mut *tx).await.unwrap();
            ids.push(message);
        }
        tx.commit().await.unwrap();
        let search = |text: &'static str| {
            let db = db.clone();
            async move {
                let query = fts_query(text).unwrap();
                sqlx::query("SELECT m.id FROM chat_messages_fts f JOIN chat_messages m ON m.seq=f.rowid WHERE chat_messages_fts MATCH $1 AND m.deleted_at IS NULL ORDER BY m.position")
                    .bind(query).fetch_all(&db.reader).await.unwrap()
                    .iter().map(|r| r.uuid("id").unwrap()).collect::<Vec<_>>()
            }
        };
        assert_eq!(search("release").await, vec![ids[0], ids[1]], "case-insensitive word match");
        assert_eq!(search("RELEASE notes").await, vec![ids[1]], "all words required");
        assert_eq!(search("\"ready\" OR").await, Vec::<Uuid>::new(), "operators are literal words");
        let mut tx = db.write().await.unwrap();
        sqlx::query("UPDATE chat_messages SET body='shipped notes' WHERE id=$1").bind(id(ids[0])).execute(&mut *tx).await.unwrap();
        sqlx::query("UPDATE chat_messages SET deleted_at=$2 WHERE id=$1").bind(id(ids[1])).bind(&now).execute(&mut *tx).await.unwrap();
        tx.commit().await.unwrap();
        assert!(search("release").await.is_empty(), "edits re-index; deleted messages are filtered out");
        assert_eq!(search("notes").await, vec![ids[0]]);
        let integrity = sqlx::query("INSERT INTO chat_messages_fts(chat_messages_fts,rank) VALUES('integrity-check',1)")
            .execute(&db.writer).await;
        assert!(integrity.is_ok(), "{integrity:?}");
        assert!(fts_query("   ").is_none());
    }

    #[tokio::test]
    async fn writer_is_durable_and_bounds_the_wal() {
        let dir = TempDir::new();
        let db = Db::open(&dir.0).await.unwrap();
        let synchronous: i64 = sqlx::query_scalar("PRAGMA synchronous").fetch_one(&db.writer).await.unwrap();
        assert_eq!(synchronous, 2, "FULL: a commit survives a host crash");
        let limit: i64 = sqlx::query_scalar("PRAGMA journal_size_limit").fetch_one(&db.writer).await.unwrap();
        assert_eq!(limit, JOURNAL_SIZE_LIMIT as i64);
    }

    async fn write_marker(db: &Db, value: &str) -> sqlx::Result<()> {
        let mut tx = db.write().await?;
        sqlx::query("UPDATE settings SET updated_at=$1").bind(value).execute(&mut *tx).await?;
        tx.commit().await
    }

    #[tokio::test]
    async fn writes_recover_without_a_restart_after_sqlite_ends_a_transaction_itself() {
        let dir = TempDir::new();
        let db = Db::open(&dir.0).await.unwrap();
        // SQLite rolled the transaction back on its own (as on SQLITE_FULL or SQLITE_IOERR):
        // sqlx's ROLLBACK then fails and its transaction depth stays at 1.
        let mut tx = db.write().await.unwrap();
        sqlx::query("ROLLBACK").execute(&mut *tx).await.unwrap();
        drop(tx);
        write_marker(&db, "after-forced-rollback").await.expect("the stuck writer connection is replaced");

        // A real SQLITE_FULL: this connection may not grow the file past two more pages.
        let mut tx = db.write().await.unwrap();
        let pages: i64 = sqlx::query_scalar("PRAGMA page_count").fetch_one(&mut *tx).await.unwrap();
        sqlx::query(&format!("PRAGMA max_page_count={}", pages + 2)).execute(&mut *tx).await.unwrap();
        let error = sqlx::query("INSERT INTO audit_log(action,resource_id,data,created_at) VALUES('fill','r',json_object('pad',$1),'t')")
            .bind("x".repeat(1 << 20))
            .execute(&mut *tx)
            .await
            .unwrap_err();
        assert!(error.to_string().contains("full"), "{error}");
        drop(tx);
        // Space is available again (the cap was per connection): writes work at once.
        for attempt in 0..3 {
            write_marker(&db, &format!("after-full-{attempt}")).await.expect("writes recover after SQLITE_FULL");
        }
        let marker: String = sqlx::query_scalar("SELECT updated_at FROM settings").fetch_one(&db.reader).await.unwrap();
        assert_eq!(marker, "after-full-2");
    }

    /// A database migrated up to `version` only, as an older build left it.
    async fn database_at(dir: &Path, version: i64) -> SqlitePool {
        let pool = SqlitePoolOptions::new()
            .max_connections(1)
            .connect_with(options(&dir.join(DATABASE_FILE)).create_if_missing(true))
            .await
            .unwrap();
        let older = sqlx::migrate::Migrator {
            migrations: std::borrow::Cow::Owned(MIGRATOR.iter().filter(|m| m.version <= version).cloned().collect()),
            ..sqlx::migrate::Migrator::DEFAULT
        };
        older.run(&pool).await.unwrap();
        pool
    }
    fn pre_migrate_files(dir: &Path) -> Vec<String> {
        let mut names: Vec<String> = std::fs::read_dir(dir.join(crate::backup::BACKUPS_DIR))
            .map(|entries| entries.filter_map(|e| e.ok()?.file_name().into_string().ok()).filter(|n| n.starts_with("pre-migrate-")).collect())
            .unwrap_or_default();
        names.sort();
        names
    }

    #[tokio::test]
    async fn upgrading_a_populated_database_snapshots_it_first_and_keeps_its_secrets() {
        let dir = TempDir::new();
        let pool = database_at(&dir.0, 3).await;
        let now = ts(now());
        for sql in [
            "INSERT INTO users(id,futureauth_user_id,email,display_name,role,created_at) VALUES('u','fa','a@example.com','A','admin',$1)",
            "INSERT INTO secret_vaults(id,owner_user_id,created_at,updated_at) VALUES('v','u',$1,$1)",
            "INSERT INTO secret_entries(id,vault_id,name,ciphertext,created_by,created_at,updated_at,revoked_at) VALUES('s1','v','TOKEN','c1','u',$1,$1,$1)",
            "INSERT INTO secret_entries(id,vault_id,name,ciphertext,created_by,created_at,updated_at) VALUES('s2','v','OTHER','c2','u',$1,$1)",
            "INSERT INTO secret_access_audit(id,vault_id,secret_id,user_id,operation,created_at) VALUES('a1','v','s1','u','use',$1)",
        ] {
            sqlx::query(sql).bind(&now).execute(&pool).await.unwrap();
        }
        pool.close().await;
        let backups = dir.0.join(crate::backup::BACKUPS_DIR);
        std::fs::create_dir_all(&backups).unwrap();
        for stamp in ["20200101T000000.000Z", "20210101T000000.000Z", "20220101T000000.000Z"] {
            std::fs::write(backups.join(format!("pre-migrate-1-to-2-{stamp}.db")), b"old").unwrap();
        }

        let db = Db::open(&dir.0).await.unwrap();
        let snapshots = pre_migrate_files(&dir.0);
        assert_eq!(snapshots.len(), PRE_MIGRATE_KEEP, "{snapshots:?}");
        assert!(snapshots[0].contains("20220101"), "older snapshots are pruned first, the newest old one kept: {snapshots:?}");
        let taken = snapshots.iter().find(|n| n.starts_with("pre-migrate-3-to-")).expect("a snapshot of the old database");
        let snapshot = SqlitePoolOptions::new()
            .connect_with(SqliteConnectOptions::new().filename(backups.join(taken)).read_only(true))
            .await
            .unwrap();
        let version: i64 = sqlx::query_scalar("SELECT max(version) FROM _sqlx_migrations").fetch_one(&snapshot).await.unwrap();
        let secrets: i64 = sqlx::query_scalar("SELECT count(*) FROM secret_entries").fetch_one(&snapshot).await.unwrap();
        assert_eq!((version, secrets), (3, 2), "the snapshot is the database before migrating");
        snapshot.close().await;

        // The rebuilt table kept every row and its audit reference.
        let rows: Vec<(String, String, Option<String>)> = sqlx::query_as("SELECT id,name,revoked_at FROM secret_entries ORDER BY id").fetch_all(&db.reader).await.unwrap();
        assert_eq!(rows, [("s1".into(), "TOKEN".into(), Some(now.clone())), ("s2".into(), "OTHER".into(), None)]);
        let audited: String = sqlx::query_scalar("SELECT e.name FROM secret_access_audit a JOIN secret_entries e ON e.id=a.secret_id").fetch_one(&db.reader).await.unwrap();
        assert_eq!(audited, "TOKEN");
        // Names are unique among live entries only.
        let insert = "INSERT INTO secret_entries(id,vault_id,name,ciphertext,created_by,created_at,updated_at) VALUES($1,'v',$2,'c','u',$3,$3)";
        sqlx::query(insert).bind("s3").bind("TOKEN").bind(&now).execute(&db.writer).await.expect("a revoked name is reusable");
        assert!(sqlx::query(insert).bind("s4").bind("OTHER").bind(&now).execute(&db.writer).await.is_err(), "live names stay unique");
        let keys: i64 = sqlx::query_scalar("PRAGMA foreign_keys").fetch_one(&db.writer).await.unwrap();
        assert_eq!(keys, 1, "the server's connections enforce foreign keys");
        drop(db);
        // Reopening applies nothing and takes no snapshot.
        Db::open(&dir.0).await.unwrap();
        assert_eq!(pre_migrate_files(&dir.0), snapshots);

        // Without room for a snapshot, the migration still runs (with a warning).
        let tight = TempDir::new();
        database_at(&tight.0, 3).await.close().await;
        crate::storage::tests::set_disk(&tight.0, crate::storage::Disk { free: 0, total: 1 << 30 });
        let db = Db::open(&tight.0).await.unwrap();
        assert!(pre_migrate_files(&tight.0).is_empty());
        let applied: i64 = sqlx::query_scalar("SELECT max(version) FROM _sqlx_migrations").fetch_one(&db.reader).await.unwrap();
        assert_eq!(applied, MIGRATOR.iter().map(|m| m.version).max().unwrap());
        // A fresh database has nothing to snapshot.
        let fresh = TempDir::new();
        Db::open(&fresh.0).await.unwrap();
        assert!(pre_migrate_files(&fresh.0).is_empty());
    }

    #[tokio::test]
    async fn upgrading_removes_the_chatgpt_plan_and_keeps_other_connections() {
        let dir = TempDir::new();
        let pool = database_at(&dir.0, 5).await;
        let now = ts(now());
        for sql in [
            "INSERT INTO users(id,futureauth_user_id,email,display_name,role,created_at) VALUES('u','fa','a@example.com','A','admin',$1)",
            "INSERT INTO bots(id,name,color,created_by,created_at,updated_at) VALUES('b','b','#000000','u',$1,$1)",
            "INSERT INTO integrations(id,kind,name,secret_ciphertext,metadata,created_by,created_at) VALUES('plan','chatgpt','ChatGPT','v1:plan','{\"email\":\"a@example.com\"}','u',$1)",
            "INSERT INTO integrations(id,kind,name,secret_ciphertext,metadata,version,created_by,created_at) VALUES('oa','openai','OpenAI','v1:oa','{\"origin\":\"https://api.openai.com\"}',2,'u',$1)",
            "INSERT INTO integrations(id,kind,name,secret_ciphertext,created_by,created_at,revoked_at) VALUES('old','buildr','Buildr','v1:old','u',$1,$1)",
            "INSERT INTO chatgpt_registrations(client_id,subject,email,created_at,updated_at) VALUES('app_1','sub','a@example.com',$1,$1)",
            "INSERT INTO chatgpt_attempts(id,state_hash,nonce_hash,verifier_ciphertext,redirect_uri,client_id,user_id,credential_id,created_at,expires_at) VALUES('at','s','n','v1:v','http://127.0.0.1:1455/auth/callback','app_1','u','c',$1,$1)",
            "INSERT INTO instance_meta(name,value,updated_at) VALUES('chatgpt.ext_agent_host_id','urn:uuid:x',$1),('key_check.TEST','kept',$1)",
            "INSERT INTO sessions(id,bot_id,provider,model,policy,updated_at,created_at) VALUES('on-plan','b','chatgpt','gpt-6.2-sol','{}','2026-01-01T00:00:00.000000Z',$1)",
            "INSERT INTO sessions(id,bot_id,provider,model,policy,updated_at,created_at) VALUES('on-key','b','anthropic','claude-opus-5-5','{}','2026-01-01T00:00:00.000000Z',$1)",
            "INSERT INTO runs(id,session_id,provider_integration_id,provider_integration_version,status,created_at) VALUES('plan-run','on-plan','plan',1,'succeeded',$1)",
            "INSERT INTO runs(id,session_id,provider_integration_id,provider_integration_version,status,created_at) VALUES('key-run','on-key','oa',2,'succeeded',$1)",
        ] {
            sqlx::query(sql).bind(&now).execute(&pool).await.unwrap();
        }
        pool.close().await;

        let db = Db::open(&dir.0).await.unwrap();
        let tables: i64 = sqlx::query_scalar("SELECT count(*) FROM sqlite_master WHERE name LIKE 'chatgpt%'").fetch_one(&db.reader).await.unwrap();
        assert_eq!(tables, 0, "the plan's tables and indexes are gone");
        let meta: Vec<String> = sqlx::query_scalar("SELECT name FROM instance_meta ORDER BY name").fetch_all(&db.reader).await.unwrap();
        assert_eq!(meta, ["key_check.TEST"]);
        // The other connections keep every column.
        let connections: Vec<(String, String, String, String, i64, Option<String>)> =
            sqlx::query_as("SELECT id,kind,secret_ciphertext,metadata,version,revoked_at FROM integrations ORDER BY id").fetch_all(&db.reader).await.unwrap();
        assert_eq!(connections, [
            ("oa".into(), "openai".into(), "v1:oa".into(), "{\"origin\":\"https://api.openai.com\"}".into(), 2, None),
            ("old".into(), "buildr".into(), "v1:old".into(), "{}".into(), 1, Some(now.clone())),
        ]);
        let insert = "INSERT INTO integrations(id,kind,name,secret_ciphertext,created_at) VALUES($1,$2,'x','v1:x',$3)";
        assert!(sqlx::query(insert).bind("again").bind("chatgpt").bind(&now).execute(&db.writer).await.is_err(), "chatgpt is no longer a kind");
        assert!(sqlx::query(insert).bind("second").bind("openai").bind(&now).execute(&db.writer).await.is_err(), "one live connection per kind");
        // The plan's session moved to OpenAI's default model; the others are untouched.
        let sessions: Vec<(String, String, String, String)> =
            sqlx::query_as("SELECT id,provider,model,updated_at FROM sessions ORDER BY id").fetch_all(&db.reader).await.unwrap();
        assert_eq!(sessions[0], ("on-key".into(), "anthropic".into(), "claude-opus-5-5".into(), "2026-01-01T00:00:00.000000Z".into()));
        let moved = &sessions[1];
        assert_eq!((moved.0.as_str(), moved.1.as_str(), moved.2.as_str()), ("on-plan", crate::model_catalog::DEFAULT_PROVIDER, crate::model_catalog::DEFAULT_MODEL));
        assert!(moved.3.as_str() > "2026-01-01T00:00:00.000000Z" && moved.3.len() == 27 && moved.3.ends_with('Z'), "{sessions:?}");
        // A run funded by the plan lost its pin; the others keep theirs.
        let runs: Vec<(String, Option<String>, Option<i64>)> =
            sqlx::query_as("SELECT id,provider_integration_id,provider_integration_version FROM runs ORDER BY id").fetch_all(&db.reader).await.unwrap();
        assert_eq!(runs, [("key-run".into(), Some("oa".into()), Some(2)), ("plan-run".into(), None, None)]);
        db.close().await;
    }

    #[tokio::test]
    async fn a_pre_migrate_snapshot_needs_headroom_after_pruning_and_old_restore_copies_are_pruned() {
        let stamps = ["20200101T000000.000Z", "20210101T000000.000Z", "20220101T000000.000Z"];
        let old_snapshots = |dir: &Path| {
            let backups = dir.join(crate::backup::BACKUPS_DIR);
            std::fs::create_dir_all(&backups).unwrap();
            for stamp in stamps {
                std::fs::write(backups.join(format!("pre-migrate-1-to-2-{stamp}.db")), b"old").unwrap();
            }
        };
        // 1.15× the database free: enough for the old 1.1× check, not for 1.2×. The older
        // snapshots are still pruned (one kept), and no new one is taken.
        let tight = TempDir::new();
        database_at(&tight.0, 3).await.close().await;
        old_snapshots(&tight.0);
        let (database, wal) = crate::storage::database_bytes(&tight.0);
        crate::storage::tests::set_disk(&tight.0, crate::storage::Disk { free: (database + wal) * 115 / 100, total: 1 << 30 });
        let db = Db::open(&tight.0).await.unwrap();
        assert_eq!(pre_migrate_files(&tight.0), [format!("pre-migrate-1-to-2-{}.db", stamps[2])], "skipped with a warning");
        let applied: i64 = sqlx::query_scalar("SELECT max(version) FROM _sqlx_migrations").fetch_one(&db.reader).await.unwrap();
        assert_eq!(applied, MIGRATOR.iter().map(|m| m.version).max().unwrap(), "the migration still runs");
        db.close().await;

        // 1.25× free: the snapshot is taken, two in total.
        let roomy = TempDir::new();
        database_at(&roomy.0, 3).await.close().await;
        old_snapshots(&roomy.0);
        let (database, wal) = crate::storage::database_bytes(&roomy.0);
        crate::storage::tests::set_disk(&roomy.0, crate::storage::Disk { free: (database + wal) * 125 / 100, total: 1 << 30 });
        let db = Db::open(&roomy.0).await.unwrap();
        let snapshots = pre_migrate_files(&roomy.0);
        assert_eq!(snapshots.len(), PRE_MIGRATE_KEEP, "{snapshots:?}");
        assert!(snapshots[0].contains(stamps[2]) && snapshots[1].starts_with("pre-migrate-3-to-"), "{snapshots:?}");
        db.close().await;

        // Restore drops' replaced-<time> directories: the newest two are kept at boot.
        let backups = roomy.0.join(crate::backup::BACKUPS_DIR);
        for stamp in ["20250101T000000Z", "20260101T000000Z", "20261201T000000Z"] {
            let replaced = backups.join(format!("replaced-{stamp}"));
            std::fs::create_dir_all(&replaced).unwrap();
            std::fs::write(replaced.join(DATABASE_FILE), b"old").unwrap();
        }
        Db::open(&roomy.0).await.unwrap().close().await;
        let mut replaced: Vec<String> = std::fs::read_dir(&backups)
            .unwrap()
            .filter_map(|e| e.ok()?.file_name().into_string().ok())
            .filter(|n| n.starts_with("replaced-"))
            .collect();
        replaced.sort();
        assert_eq!(replaced, ["replaced-20260101T000000Z", "replaced-20261201T000000Z"]);
        assert_eq!(pre_migrate_files(&roomy.0), snapshots, "pre-migrate snapshots are untouched without a migration");
    }

    #[tokio::test]
    async fn a_database_from_a_newer_build_is_refused_with_a_clear_message() {
        let dir = TempDir::new();
        let db = Db::open(&dir.0).await.unwrap();
        sqlx::query("INSERT INTO _sqlx_migrations(version,description,success,checksum,execution_time) VALUES(99,'future',1,x'00',0)")
            .execute(&db.writer)
            .await
            .unwrap();
        db.close().await;
        let error = Db::open(&dir.0).await.unwrap_err().to_string();
        assert!(error.starts_with("this database was upgraded by a newer starkbot-exa (migration 99"), "{error}");
        assert!(error.contains("restore the pre-migrate snapshot") && error.contains("or run a newer image"), "{error}");
    }
}
