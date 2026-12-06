-- Migrations run on a connection with foreign keys off (db::Db::open), then
-- `PRAGMA foreign_key_check` must come back empty before the server starts.

-- A revoked secret's name can be used again: names are unique only among live entries.
-- SQLite cannot drop a table constraint, so the table is rebuilt with its data.
CREATE TABLE secret_entries_new (
 id TEXT PRIMARY KEY,
 vault_id TEXT NOT NULL REFERENCES secret_vaults(id),
 name TEXT NOT NULL CHECK(length(trim(name)) BETWEEN 1 AND 200),
 ciphertext TEXT NOT NULL,
 metadata TEXT NOT NULL DEFAULT '{}' CHECK(json_type(metadata)='object'),
 key_version INTEGER NOT NULL DEFAULT 1 CHECK(key_version>0),
 created_by TEXT NOT NULL REFERENCES users(id),
 created_at TEXT NOT NULL,
 updated_at TEXT NOT NULL,
 revoked_at TEXT
) STRICT;
INSERT INTO secret_entries_new(id,vault_id,name,ciphertext,metadata,key_version,created_by,created_at,updated_at,revoked_at)
 SELECT id,vault_id,name,ciphertext,metadata,key_version,created_by,created_at,updated_at,revoked_at FROM secret_entries;
DROP TABLE secret_entries;
ALTER TABLE secret_entries_new RENAME TO secret_entries;
CREATE INDEX secret_entries_vault ON secret_entries(vault_id) WHERE revoked_at IS NULL;
CREATE UNIQUE INDEX secret_entries_live_name ON secret_entries(vault_id,name) WHERE revoked_at IS NULL;

-- Instance facts that are not settings: `key_check.<KEY NAME>` holds the HMAC-SHA256
-- of a constant under each encryption key (keys::verify_checks), so a changed key is
-- refused at boot instead of surfacing later as undecryptable secrets.
CREATE TABLE instance_meta (
 name TEXT PRIMARY KEY,
 value TEXT NOT NULL,
 updated_at TEXT NOT NULL
) STRICT;

-- Retention (storage::retain) deletes by age in small batches.
CREATE INDEX command_receipts_age ON command_receipts(created_at);
CREATE INDEX events_text_delta_age ON events(created_at) WHERE kind='text_delta';
CREATE INDEX auth_sessions_expiry ON auth_sessions(expires_at);
