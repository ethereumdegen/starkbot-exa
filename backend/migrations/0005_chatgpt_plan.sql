-- ChatGPT plan connections ("Sign in with ChatGPT" plan usage, backend/src/chatgpt.rs).
-- Migrations run with foreign keys off (db::Db::open); `PRAGMA foreign_key_check` must
-- come back empty afterwards.

-- `chatgpt` joins the connection kinds. SQLite cannot change a CHECK constraint, so the
-- table is rebuilt with its data (runs and workspaces keep referencing it by name).
CREATE TABLE integrations_new (
 id TEXT PRIMARY KEY,
 kind TEXT NOT NULL CHECK(kind IN ('buildr','openai','anthropic','chatgpt')),
 name TEXT NOT NULL CHECK(length(name) BETWEEN 1 AND 200),
 secret_ciphertext TEXT NOT NULL,
 metadata TEXT NOT NULL DEFAULT '{}' CHECK(json_type(metadata)='object'),
 version INTEGER NOT NULL DEFAULT 1 CHECK(version>0),
 revoked_at TEXT,
 created_by TEXT REFERENCES users(id),
 created_at TEXT NOT NULL
) STRICT;
INSERT INTO integrations_new(id,kind,name,secret_ciphertext,metadata,version,revoked_at,created_by,created_at)
 SELECT id,kind,name,secret_ciphertext,metadata,version,revoked_at,created_by,created_at FROM integrations;
DROP TABLE integrations;
ALTER TABLE integrations_new RENAME TO integrations;
CREATE UNIQUE INDEX integrations_live_kind ON integrations(kind) WHERE revoked_at IS NULL;

-- OAuth client registrations issued to this instance (one per ChatGPT account and
-- workspace). The issued client_id is saved before the code exchange and reused for
-- later sign-ins; disconnecting keeps it. `subject` is the verified ID-token `sub`
-- (NULL until a first verified exchange); `plan_declined` makes the next sign-in ask
-- for consent again (`prompt=consent`).
CREATE TABLE chatgpt_registrations (
 client_id TEXT PRIMARY KEY CHECK(length(client_id) BETWEEN 1 AND 200 AND client_id<>'dynamic_agent_client'),
 subject TEXT CHECK(subject IS NULL OR length(subject) BETWEEN 1 AND 512),
 email TEXT CHECK(email IS NULL OR length(email) BETWEEN 1 AND 320),
 plan_declined INTEGER NOT NULL DEFAULT 0 CHECK(plan_declined IN (0,1)),
 created_at TEXT NOT NULL,
 updated_at TEXT NOT NULL
) STRICT;

-- Pending sign-ins: 10 minutes, single use, bound to the admin's browser session
-- (`credential_id` is the auth session id; no foreign key, sessions are pruned). The
-- state and nonce are stored as SHA-256 hashes; the PKCE verifier is encrypted with
-- INTEGRATION_ENCRYPTION_KEY (bound to the attempt id). `client_id` is NULL for a new
-- registration (`client_id=dynamic_agent_client`).
CREATE TABLE chatgpt_attempts (
 id TEXT PRIMARY KEY,
 state_hash TEXT NOT NULL UNIQUE,
 nonce_hash TEXT NOT NULL,
 verifier_ciphertext TEXT NOT NULL,
 redirect_uri TEXT NOT NULL,
 client_id TEXT REFERENCES chatgpt_registrations(client_id),
 user_id TEXT NOT NULL REFERENCES users(id),
 credential_id TEXT NOT NULL,
 created_at TEXT NOT NULL,
 expires_at TEXT NOT NULL,
 consumed_at TEXT
) STRICT;
CREATE INDEX chatgpt_attempts_expiry ON chatgpt_attempts(expires_at);
