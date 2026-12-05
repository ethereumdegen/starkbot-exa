//! The SQLite database: `${DATA_DIR}/starkbot.db` in WAL mode, one writer connection and a
//! read-only pool. Every transaction that writes starts with `BEGIN IMMEDIATE` on the
//! writer ([`Db::write`]): writes are serialized by the pool and never fail with a lock
//! upgrade (`SQLITE_BUSY`). Never hold a write transaction across network I/O, and never
//! open a second write transaction (or call futureauth) while holding one: the writer has
//! exactly one connection, so that waits until the acquire timeout.
use anyhow::Context;
use chrono::{DateTime, SecondsFormat, Utc};
use sqlx::{
    Row, Sqlite, SqlitePool, Transaction,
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
        .synchronous(SqliteSynchronous::Normal)
        .foreign_keys(true)
        .busy_timeout(Duration::from_secs(5))
}

impl Db {
    /// Opens (creating when missing) `${data_dir}/starkbot.db` and applies migrations.
    pub async fn open(data_dir: &Path) -> anyhow::Result<Self> {
        std::fs::create_dir_all(data_dir)
            .with_context(|| format!("creating DATA_DIR {}", data_dir.display()))?;
        let path = data_dir.join(DATABASE_FILE);
        let writer = SqlitePoolOptions::new()
            .max_connections(1)
            .min_connections(1)
            .acquire_timeout(WRITE_ACQUIRE)
            .idle_timeout(None)
            .max_lifetime(None)
            .connect_with(options(&path).create_if_missing(true))
            .await
            .with_context(|| format!("opening {}", path.display()))?;
        MIGRATOR.run(&writer).await.context("applying database migrations")?;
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
}
