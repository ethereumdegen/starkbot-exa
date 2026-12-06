-- The ChatGPT plan connection is removed; OpenAI and Anthropic use API keys only.
-- Undoes 0005_chatgpt_plan.sql (which stays unchanged: it is applied and checksummed).
-- Migrations run with foreign keys off (db::Db::open); `PRAGMA foreign_key_check` must
-- come back empty afterwards.

-- Sign-in attempts reference registrations: drop them first.
DROP TABLE chatgpt_attempts;
DROP TABLE chatgpt_registrations;
DELETE FROM instance_meta WHERE name='chatgpt.ext_agent_host_id';

-- Sessions on the plan move to OpenAI's default model, so none is stranded on a
-- provider that no longer exists (sending then needs an OpenAI API key).
UPDATE sessions
 SET provider='openai',model='gpt-6-luna',updated_at=strftime('%Y-%m-%dT%H:%M:%f','now')||'000Z'
 WHERE provider='chatgpt';

-- Runs funded by a plan connection lose their pin, like a revoked connection: one that
-- is still active stops with "run provider funding is missing, revoked or changed"
-- instead of switching to an API key.
UPDATE runs SET provider_integration_id=NULL,provider_integration_version=NULL
 WHERE provider_integration_id IN (SELECT id FROM integrations WHERE kind='chatgpt');
DELETE FROM integrations WHERE kind='chatgpt';

-- `chatgpt` leaves the connection kinds. SQLite cannot change a CHECK constraint, so the
-- table is rebuilt with its data, as 0005 did.
CREATE TABLE integrations_new (
 id TEXT PRIMARY KEY,
 kind TEXT NOT NULL CHECK(kind IN ('buildr','openai','anthropic')),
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
