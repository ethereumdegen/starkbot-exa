-- Single-tenant starkbot-exa schema (SQLite). One instance is one team; there are no
-- projects, memberships or row-level security. Authorization lives in Rust (auth.rs).
--
-- Conventions (SINGLE_TENANT_PLAN.md, "SQLite conventions"):
-- * Every table is STRICT, so a value of the wrong storage class is refused.
-- * UUIDs are TEXT, lowercase hyphenated (bind `Uuid::hyphenated()`; a raw `Uuid` binds as
--   a BLOB and is refused by STRICT).
-- * Timestamps are TEXT, RFC 3339 UTC with exactly six fractional digits and a `Z`
--   (`2026-12-05T09:30:00.000000Z`, `db::ts`), so text order is time order. They are
--   computed in Rust and bound; no timestamp column has an SQL default.
-- * JSON is TEXT holding a JSON document; booleans are INTEGER 0/1.
-- * Regular-expression checks of the Postgres schema are enforced in Rust (validate.rs).
-- * The only triggers keep the chat-search FTS5 index in sync.
-- * futureauth's own tables ("user", session, verification) are created by the SDK
--   (`FutureAuth::ensure_tables`) at boot.

-- ── accounts ──────────────────────────────────────────────────────────────────

-- A starkbot user: a futureauth-verified email admitted by the admission policy.
-- `version` pins authority: every role change, disable or re-enable bumps it, which
-- invalidates the user's API keys and any in-flight request or run pinned to the old value.
CREATE TABLE users (
 id TEXT PRIMARY KEY,
 futureauth_user_id TEXT NOT NULL UNIQUE,
 email TEXT NOT NULL UNIQUE CHECK(length(email) BETWEEN 3 AND 320 AND email=lower(email) AND instr(email,'@')>1),
 display_name TEXT NOT NULL CHECK(length(trim(display_name)) BETWEEN 1 AND 200),
 role TEXT NOT NULL CHECK(role IN ('admin','member','viewer')),
 version INTEGER NOT NULL DEFAULT 1 CHECK(version>0),
 disabled_at TEXT,
 created_at TEXT NOT NULL,
 last_sign_in_at TEXT
) STRICT;
CREATE INDEX users_admins ON users(role) WHERE disabled_at IS NULL;

-- Browser sessions (cookie `starkbot_session`). futureauth verifies the email; its own
-- session is revoked immediately and this row is the browser credential.
CREATE TABLE auth_sessions (
 id TEXT PRIMARY KEY,
 user_id TEXT NOT NULL REFERENCES users(id),
 token_hash TEXT NOT NULL UNIQUE,
 csrf_hash TEXT NOT NULL,
 expires_at TEXT NOT NULL,
 revoked_at TEXT,
 created_at TEXT NOT NULL
) STRICT;
CREATE INDEX auth_sessions_user ON auth_sessions(user_id);

-- Email-bound, single-use invitations; accepted at sign-in. One outstanding invitation
-- per email: issuing a new one revokes the previous.
CREATE TABLE invitations (
 id TEXT PRIMARY KEY,
 email TEXT NOT NULL CHECK(length(email) BETWEEN 3 AND 320 AND email=lower(email) AND instr(email,'@')>1),
 role TEXT NOT NULL CHECK(role IN ('admin','member','viewer')),
 created_by TEXT NOT NULL REFERENCES users(id),
 expires_at TEXT NOT NULL,
 accepted_at TEXT,
 accepted_by TEXT REFERENCES users(id),
 revoked_at TEXT,
 created_at TEXT NOT NULL
) STRICT;
CREATE UNIQUE INDEX invitations_outstanding ON invitations(email) WHERE accepted_at IS NULL AND revoked_at IS NULL;
CREATE INDEX invitations_page ON invitations(created_at DESC,id);

-- User-bound API keys. `scope` is capped by the user's role when minted; a key is valid
-- only while `user_version` equals the user's current version.
CREATE TABLE api_keys (
 id TEXT PRIMARY KEY,
 user_id TEXT NOT NULL REFERENCES users(id),
 user_version INTEGER NOT NULL CHECK(user_version>0),
 name TEXT NOT NULL CHECK(length(name) BETWEEN 1 AND 100),
 key_hash TEXT NOT NULL UNIQUE,
 scope TEXT NOT NULL CHECK(scope IN ('read','control','admin')),
 expires_at TEXT NOT NULL,
 revoked_at TEXT,
 created_at TEXT NOT NULL
) STRICT;
CREATE INDEX api_keys_user ON api_keys(user_id,created_at);

-- CLI device login: start, approve in the browser, poll mints a key.
CREATE TABLE device_authorizations (
 id TEXT PRIMARY KEY,
 device_hash TEXT NOT NULL UNIQUE,
 user_code_hash TEXT NOT NULL UNIQUE,
 expires_at TEXT NOT NULL,
 last_polled_at TEXT,
 approved_by TEXT REFERENCES users(id),
 user_version INTEGER,
 scope TEXT CHECK(scope IN ('read','control','admin')),
 name TEXT CHECK(name IS NULL OR length(name) BETWEEN 1 AND 100),
 key_id TEXT REFERENCES api_keys(id),
 consumed_at TEXT,
 created_at TEXT NOT NULL,
 CHECK((approved_by IS NULL)=(user_version IS NULL) AND (approved_by IS NULL)=(scope IS NULL))
) STRICT;
CREATE INDEX device_authorizations_expiry ON device_authorizations(expires_at);

-- ── instance configuration ────────────────────────────────────────────────────

-- Instance-level provider and Buildr connections (one live connection per kind).
CREATE TABLE integrations (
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
CREATE UNIQUE INDEX integrations_live_kind ON integrations(kind) WHERE revoked_at IS NULL;

-- Instance settings: one row.
CREATE TABLE settings (
 singleton INTEGER PRIMARY KEY CHECK(singleton=1),
 budget TEXT NOT NULL DEFAULT '{"monthly_token_limit":null}' CHECK(json_type(budget)='object'),
 policy TEXT NOT NULL DEFAULT '{"allow_provision":false,"allow_write":false,"allow_shell":false,"allow_publish":false,"allow_public_preview":false}' CHECK(json_type(policy)='object'),
 updated_by TEXT REFERENCES users(id),
 updated_at TEXT
) STRICT;
INSERT INTO settings(singleton) VALUES(1);

-- ── bots, secrets, skills ─────────────────────────────────────────────────────

-- `color` is `#RRGGBB` (validate::bot_color).
CREATE TABLE bots (
 id TEXT PRIMARY KEY,
 name TEXT NOT NULL CHECK(length(trim(name)) BETWEEN 1 AND 100),
 color TEXT NOT NULL CHECK(length(color)=7),
 created_by TEXT REFERENCES users(id),
 created_at TEXT NOT NULL,
 updated_at TEXT NOT NULL
) STRICT;
CREATE INDEX bots_directory ON bots(created_at,id);

-- Personal Secrets Store: one vault per user; grants share secrets with bots.
CREATE TABLE secret_vaults (
 id TEXT PRIMARY KEY,
 owner_user_id TEXT NOT NULL UNIQUE REFERENCES users(id),
 created_at TEXT NOT NULL,
 updated_at TEXT NOT NULL
) STRICT;
CREATE TABLE secret_entries (
 id TEXT PRIMARY KEY,
 vault_id TEXT NOT NULL REFERENCES secret_vaults(id),
 name TEXT NOT NULL CHECK(length(trim(name)) BETWEEN 1 AND 200),
 ciphertext TEXT NOT NULL,
 metadata TEXT NOT NULL DEFAULT '{}' CHECK(json_type(metadata)='object'),
 key_version INTEGER NOT NULL DEFAULT 1 CHECK(key_version>0),
 created_by TEXT NOT NULL REFERENCES users(id),
 created_at TEXT NOT NULL,
 updated_at TEXT NOT NULL,
 revoked_at TEXT,
 UNIQUE(vault_id,name)
) STRICT;
CREATE INDEX secret_entries_vault ON secret_entries(vault_id) WHERE revoked_at IS NULL;
CREATE TABLE bot_secret_grants (
 id TEXT PRIMARY KEY,
 vault_id TEXT NOT NULL REFERENCES secret_vaults(id),
 bot_id TEXT NOT NULL REFERENCES bots(id),
 scope TEXT NOT NULL CHECK(scope IN ('metadata','use')),
 granted_by TEXT NOT NULL REFERENCES users(id),
 expires_at TEXT,
 created_at TEXT NOT NULL,
 revoked_at TEXT,
 UNIQUE(vault_id,bot_id)
) STRICT;
CREATE TABLE secret_access_audit (
 id TEXT PRIMARY KEY,
 vault_id TEXT NOT NULL REFERENCES secret_vaults(id),
 secret_id TEXT REFERENCES secret_entries(id),
 bot_id TEXT REFERENCES bots(id),
 user_id TEXT REFERENCES users(id),
 run_id TEXT,
 operation TEXT NOT NULL,
 created_at TEXT NOT NULL
) STRICT;
CREATE INDEX secret_access_audit_vault ON secret_access_audit(vault_id,created_at);

-- Account-owned skills enabled per bot. `name` matches ^[a-z0-9][a-z0-9-]{0,63}$
-- (validate::skill_name). A skill is active on a bot iff enabled and its owner is an
-- enabled non-viewer user.
CREATE TABLE account_skills (
 id TEXT PRIMARY KEY,
 owner_user_id TEXT NOT NULL REFERENCES users(id),
 name TEXT NOT NULL CHECK(length(name) BETWEEN 1 AND 64),
 description TEXT NOT NULL CHECK(length(description) BETWEEN 1 AND 1024),
 body TEXT NOT NULL CHECK(length(CAST(body AS BLOB)) BETWEEN 1 AND 65536),
 hidden INTEGER NOT NULL DEFAULT 0 CHECK(hidden IN (0,1)),
 created_at TEXT NOT NULL,
 updated_at TEXT NOT NULL,
 UNIQUE(owner_user_id,name)
) STRICT;
CREATE TABLE bot_skills (
 id TEXT PRIMARY KEY,
 bot_id TEXT NOT NULL REFERENCES bots(id),
 skill_id TEXT NOT NULL REFERENCES account_skills(id) ON DELETE CASCADE,
 enabled INTEGER NOT NULL CHECK(enabled IN (0,1)),
 updated_by TEXT NOT NULL REFERENCES users(id),
 updated_at TEXT NOT NULL,
 UNIQUE(bot_id,skill_id)
) STRICT;
CREATE INDEX bot_skills_enabled ON bot_skills(bot_id) WHERE enabled;
CREATE INDEX bot_skills_skill ON bot_skills(skill_id);

-- ── team chat ─────────────────────────────────────────────────────────────────

-- Instance-wide channels. Exactly one default channel, seeded here.
CREATE TABLE channels (
 id TEXT PRIMARY KEY,
 name TEXT NOT NULL CHECK(length(trim(name)) BETWEEN 1 AND 200),
 created_by TEXT REFERENCES users(id),
 created_at TEXT NOT NULL,
 is_default INTEGER NOT NULL DEFAULT 0 CHECK(is_default IN (0,1))
) STRICT;
CREATE UNIQUE INDEX channels_default ON channels(is_default) WHERE is_default;
CREATE UNIQUE INDEX channels_ordinary_name ON channels(name) WHERE NOT is_default;
CREATE INDEX channels_directory ON channels(created_at,id);
INSERT INTO channels(id,name,created_by,created_at,is_default)
VALUES('00000000-0000-0000-0000-000000000001','General',NULL,strftime('%Y-%m-%dT%H:%M:%S','now')||'.000000Z',1);

-- `seq` is the stable integer key the FTS5 index points at (an implicit rowid could be
-- renumbered by VACUUM); `id` is the public identifier.
CREATE TABLE chat_messages (
 seq INTEGER PRIMARY KEY AUTOINCREMENT,
 id TEXT NOT NULL UNIQUE,
 channel_id TEXT NOT NULL REFERENCES channels(id),
 author_id TEXT NOT NULL REFERENCES users(id),
 body TEXT NOT NULL CHECK(length(body)<=32000),
 reply_to TEXT,
 version INTEGER NOT NULL DEFAULT 1 CHECK(version>0),
 position INTEGER NOT NULL CHECK(position>0),
 created_at TEXT NOT NULL,
 edited_at TEXT,
 deleted_at TEXT,
 UNIQUE(channel_id,id),
 UNIQUE(channel_id,position),
 FOREIGN KEY(channel_id,reply_to) REFERENCES chat_messages(channel_id,id)
) STRICT;
CREATE INDEX chat_messages_page ON chat_messages(channel_id,position DESC);
CREATE INDEX chat_messages_reply ON chat_messages(reply_to,position) WHERE reply_to IS NOT NULL;

-- Chat search: an external-content FTS5 index over every message body (it mirrors the
-- content table exactly, so FTS5 'integrity-check' and 'rebuild' stay valid); searches
-- exclude deleted messages with `deleted_at IS NULL`. Query it with `db::fts_query`
-- (each search word becomes a quoted phrase, all required).
CREATE VIRTUAL TABLE chat_messages_fts USING fts5(body, content='chat_messages', content_rowid='seq', tokenize='unicode61');
CREATE TRIGGER chat_messages_fts_insert AFTER INSERT ON chat_messages BEGIN
 INSERT INTO chat_messages_fts(rowid,body) VALUES(NEW.seq,NEW.body);
END;
CREATE TRIGGER chat_messages_fts_delete AFTER DELETE ON chat_messages BEGIN
 INSERT INTO chat_messages_fts(chat_messages_fts,rowid,body) VALUES('delete',OLD.seq,OLD.body);
END;
-- One trigger so the old entry is always removed before the new one is added.
CREATE TRIGGER chat_messages_fts_update AFTER UPDATE OF body ON chat_messages BEGIN
 INSERT INTO chat_messages_fts(chat_messages_fts,rowid,body) VALUES('delete',OLD.seq,OLD.body);
 INSERT INTO chat_messages_fts(rowid,body) VALUES(NEW.seq,NEW.body);
END;

CREATE TABLE chat_message_revisions (
 message_id TEXT NOT NULL REFERENCES chat_messages(id),
 version INTEGER NOT NULL,
 body TEXT NOT NULL,
 actor_id TEXT NOT NULL REFERENCES users(id),
 created_at TEXT NOT NULL,
 PRIMARY KEY(message_id,version)
) STRICT;
CREATE TABLE chat_read_positions (
 channel_id TEXT NOT NULL REFERENCES channels(id),
 user_id TEXT NOT NULL REFERENCES users(id),
 position INTEGER NOT NULL CHECK(position>=0),
 updated_at TEXT NOT NULL,
 PRIMARY KEY(channel_id,user_id)
) STRICT;

-- ── task boards ───────────────────────────────────────────────────────────────

CREATE TABLE boards (
 id TEXT PRIMARY KEY,
 name TEXT NOT NULL CHECK(length(trim(name)) BETWEEN 1 AND 100),
 version INTEGER NOT NULL DEFAULT 1 CHECK(version>0),
 created_by TEXT NOT NULL REFERENCES users(id),
 created_at TEXT NOT NULL
) STRICT;
CREATE INDEX boards_directory ON boards(created_at,id);
CREATE TABLE board_columns (
 id TEXT PRIMARY KEY,
 board_id TEXT NOT NULL REFERENCES boards(id),
 name TEXT NOT NULL CHECK(length(trim(name)) BETWEEN 1 AND 100),
 rank INTEGER NOT NULL,
 version INTEGER NOT NULL DEFAULT 1 CHECK(version>0),
 UNIQUE(board_id,id)
) STRICT;
CREATE INDEX board_columns_order ON board_columns(board_id,rank,id);
CREATE TABLE notes (
 id TEXT PRIMARY KEY,
 board_id TEXT NOT NULL REFERENCES boards(id),
 column_id TEXT NOT NULL,
 title TEXT NOT NULL CHECK(length(trim(title)) BETWEEN 1 AND 300),
 body TEXT NOT NULL DEFAULT '' CHECK(length(body)<=64000),
 color TEXT NOT NULL DEFAULT 'yellow' CHECK(length(color) BETWEEN 1 AND 32),
 x REAL NOT NULL DEFAULT 0 CHECK(x BETWEEN -1000000 AND 1000000),
 y REAL NOT NULL DEFAULT 0 CHECK(y BETWEEN -1000000 AND 1000000),
 width REAL NOT NULL DEFAULT 240 CHECK(width BETWEEN 80 AND 4000),
 height REAL NOT NULL DEFAULT 160 CHECK(height BETWEEN 60 AND 4000),
 rank INTEGER NOT NULL,
 version INTEGER NOT NULL DEFAULT 1 CHECK(version>0),
 placement_version INTEGER NOT NULL DEFAULT 1 CHECK(placement_version>0),
 assignee_id TEXT REFERENCES users(id),
 due_date TEXT CHECK(due_date IS NULL OR (length(due_date)=10 AND date(due_date)=due_date)),
 labels TEXT NOT NULL DEFAULT '[]' CHECK(json_type(labels)='array'),
 checklist TEXT NOT NULL DEFAULT '[]' CHECK(json_type(checklist)='array'),
 archived INTEGER NOT NULL DEFAULT 0 CHECK(archived IN (0,1)),
 created_by TEXT NOT NULL REFERENCES users(id),
 created_at TEXT NOT NULL,
 updated_at TEXT NOT NULL,
 UNIQUE(board_id,id),
 FOREIGN KEY(board_id,column_id) REFERENCES board_columns(board_id,id)
) STRICT;
CREATE INDEX notes_board_order ON notes(board_id,column_id,rank,id);
CREATE INDEX notes_board_page ON notes(board_id,created_at DESC,id DESC);
CREATE TABLE note_revisions (
 note_id TEXT NOT NULL REFERENCES notes(id),
 version INTEGER NOT NULL,
 placement_version INTEGER NOT NULL,
 snapshot TEXT NOT NULL CHECK(json_type(snapshot)='object'),
 actor_id TEXT NOT NULL REFERENCES users(id),
 created_at TEXT NOT NULL,
 PRIMARY KEY(note_id,version,placement_version)
) STRICT;
CREATE TABLE note_comments (
 id TEXT PRIMARY KEY,
 note_id TEXT NOT NULL REFERENCES notes(id),
 author_id TEXT NOT NULL REFERENCES users(id),
 body TEXT NOT NULL CHECK(length(trim(body)) BETWEEN 1 AND 32000),
 created_at TEXT NOT NULL
) STRICT;
CREATE INDEX note_comments_page ON note_comments(note_id,created_at,id);
CREATE TABLE chat_note_links (
 note_id TEXT NOT NULL REFERENCES notes(id),
 chat_message_id TEXT NOT NULL REFERENCES chat_messages(id),
 created_by TEXT NOT NULL REFERENCES users(id),
 created_at TEXT NOT NULL,
 PRIMARY KEY(note_id,chat_message_id)
) STRICT;

-- ── Agent Chat ────────────────────────────────────────────────────────────────

-- Sessions belong to a bot. No trigger maintains them: writers set `updated_at` on every
-- update and copy a run's status into `run_status` (store::sync_run_status). A session
-- binds only to its bot's current workspace (checked in Rust before writing workspace_id).
CREATE TABLE sessions (
 id TEXT PRIMARY KEY,
 bot_id TEXT NOT NULL REFERENCES bots(id),
 user_id TEXT REFERENCES users(id),
 title TEXT NOT NULL DEFAULT 'Untitled session',
 task_id TEXT REFERENCES notes(id),
 archived INTEGER NOT NULL DEFAULT 0 CHECK(archived IN (0,1)),
 run_status TEXT CHECK(run_status IS NULL OR run_status IN ('queued','running','awaiting_input','succeeded','failed','cancelled')),
 updated_at TEXT NOT NULL,
 provider TEXT,
 model TEXT,
 workspace_id TEXT,
 policy TEXT NOT NULL CHECK(json_type(policy)='object'),
 context TEXT CHECK(context IS NULL OR json_type(context)='array'),
 mode TEXT NOT NULL DEFAULT 'default' CHECK(mode IN ('default','plan')),
 auto_approve INTEGER NOT NULL DEFAULT 0 CHECK(auto_approve IN (0,1)),
 auto_approved_by TEXT REFERENCES users(id),
 auto_approver_user_version INTEGER,
 auto_approver_credential_id TEXT,
 auto_approver_credential_kind TEXT CHECK(auto_approver_credential_kind IS NULL OR auto_approver_credential_kind IN ('session','api_key')),
 created_at TEXT NOT NULL,
 CHECK((provider IS NULL)=(model IS NULL)),
 CHECK(auto_approve=(auto_approved_by IS NOT NULL AND auto_approver_user_version IS NOT NULL
  AND auto_approver_credential_id IS NOT NULL AND auto_approver_credential_kind IS NOT NULL))
) STRICT;
CREATE INDEX sessions_bot_page ON sessions(bot_id,created_at,id);
CREATE INDEX sessions_workspace ON sessions(workspace_id) WHERE workspace_id IS NOT NULL;

-- Actors (user_id, user_version, credential_id, credential_kind) pin the authority that
-- admitted the run; store::actor_authorized re-checks them before every effect.
CREATE TABLE runs (
 id TEXT PRIMARY KEY,
 session_id TEXT NOT NULL REFERENCES sessions(id),
 user_id TEXT REFERENCES users(id),
 user_version INTEGER,
 credential_id TEXT,
 credential_kind TEXT CHECK(credential_kind IS NULL OR credential_kind IN ('session','api_key')),
 integration_id TEXT REFERENCES integrations(id),
 integration_version INTEGER,
 provider_integration_id TEXT REFERENCES integrations(id),
 provider_integration_version INTEGER,
 command_id TEXT,
 input_digest TEXT,
 cancelled_by TEXT REFERENCES users(id),
 status TEXT NOT NULL CHECK(status IN ('queued','running','awaiting_input','succeeded','failed','cancelled')),
 final_text TEXT NOT NULL DEFAULT '',
 error TEXT,
 usage TEXT NOT NULL DEFAULT '{"input_tokens":0,"output_tokens":0}' CHECK(json_type(usage)='object'),
 remote_job TEXT CHECK(remote_job IS NULL OR json_valid(remote_job)),
 cancel_requested INTEGER NOT NULL DEFAULT 0 CHECK(cancel_requested IN (0,1)),
 fence INTEGER NOT NULL DEFAULT 0,
 event_bytes INTEGER NOT NULL DEFAULT 0,
 output_limited INTEGER NOT NULL DEFAULT 0 CHECK(output_limited IN (0,1)),
 created_at TEXT NOT NULL,
 UNIQUE(session_id,id),
 CHECK((integration_id IS NULL)=(integration_version IS NULL)),
 CHECK((provider_integration_id IS NULL)=(provider_integration_version IS NULL))
) STRICT;
CREATE UNIQUE INDEX runs_one_active_session ON runs(session_id) WHERE status IN ('queued','running','awaiting_input');
CREATE UNIQUE INDEX runs_command_id ON runs(user_id,command_id) WHERE command_id IS NOT NULL;
CREATE INDEX runs_queue ON runs(created_at,id) WHERE status IN ('queued','running');
CREATE INDEX runs_session_page ON runs(session_id,created_at,id);
CREATE INDEX runs_month ON runs(created_at);

-- Transcript. The partial expression index dedupes tool results per run and call id:
-- `INSERT ... ON CONFLICT DO NOTHING` relies on it.
CREATE TABLE messages (
 id INTEGER PRIMARY KEY AUTOINCREMENT,
 session_id TEXT NOT NULL REFERENCES sessions(id),
 run_id TEXT NOT NULL REFERENCES runs(id),
 message TEXT NOT NULL CHECK(json_type(message)='object'),
 user_id TEXT REFERENCES users(id),
 created_at TEXT NOT NULL,
 FOREIGN KEY(session_id,run_id) REFERENCES runs(session_id,id)
) STRICT;
CREATE INDEX messages_session_page ON messages(session_id,id);
CREATE INDEX messages_run ON messages(run_id,id);
CREATE UNIQUE INDEX messages_tool_result ON messages(run_id,json_extract(message,'$.tool_call_id'))
 WHERE json_extract(message,'$.role')='tool';

CREATE TABLE events (
 id INTEGER PRIMARY KEY AUTOINCREMENT,
 run_id TEXT NOT NULL REFERENCES runs(id),
 kind TEXT NOT NULL,
 data TEXT NOT NULL CHECK(json_valid(data)),
 created_at TEXT NOT NULL
) STRICT;
CREATE INDEX events_run_page ON events(run_id,id);

-- `invoke_skill` matches ^(repo/)?[a-z0-9][a-z0-9-]{0,63}$ (validate::invoke_skill).
CREATE TABLE steering (
 id INTEGER PRIMARY KEY AUTOINCREMENT,
 run_id TEXT NOT NULL REFERENCES runs(id),
 message TEXT NOT NULL,
 consumed INTEGER NOT NULL DEFAULT 0 CHECK(consumed IN (0,1)),
 user_id TEXT REFERENCES users(id),
 user_version INTEGER,
 credential_id TEXT,
 credential_kind TEXT CHECK(credential_kind IS NULL OR credential_kind IN ('session','api_key')),
 command_id TEXT,
 accepted INTEGER NOT NULL DEFAULT 0 CHECK(accepted IN (0,1)),
 invoke_skill TEXT CHECK(invoke_skill IS NULL OR length(invoke_skill) BETWEEN 1 AND 69),
 created_at TEXT NOT NULL
) STRICT;
CREATE INDEX steering_pending ON steering(run_id,id) WHERE NOT consumed;
CREATE UNIQUE INDEX steering_commands ON steering(user_id,command_id) WHERE command_id IS NOT NULL;

CREATE TABLE tool_invocations (
 run_id TEXT NOT NULL REFERENCES runs(id),
 call_id TEXT NOT NULL,
 call TEXT NOT NULL CHECK(json_valid(call)),
 digest TEXT NOT NULL,
 permission TEXT NOT NULL,
 state TEXT NOT NULL CHECK(state IN ('prepared','started','completed','indeterminate')),
 checkpoint TEXT CHECK(checkpoint IS NULL OR json_valid(checkpoint)),
 result TEXT CHECK(result IS NULL OR json_valid(result)),
 fence INTEGER NOT NULL,
 created_at TEXT NOT NULL,
 PRIMARY KEY(run_id,call_id)
) STRICT;

CREATE TABLE approvals (
 id TEXT PRIMARY KEY,
 run_id TEXT NOT NULL REFERENCES runs(id),
 call_id TEXT NOT NULL,
 tool_call TEXT NOT NULL CHECK(json_valid(tool_call)),
 digest TEXT NOT NULL,
 binding TEXT NOT NULL CHECK(json_valid(binding)),
 status TEXT NOT NULL CHECK(status IN ('pending','approved','denied','expired','consumed')),
 expires_at TEXT NOT NULL,
 resolved_by TEXT REFERENCES users(id),
 approver_user_version INTEGER,
 approver_credential_id TEXT,
 approver_credential_kind TEXT CHECK(approver_credential_kind IS NULL OR approver_credential_kind IN ('session','api_key')),
 note TEXT CHECK(note IS NULL OR length(note)<=4000),
 created_at TEXT NOT NULL,
 UNIQUE(run_id,call_id),
 FOREIGN KEY(run_id,call_id) REFERENCES tool_invocations(run_id,call_id)
) STRICT;

-- `invoke_skill` matches ^(repo/)?[a-z0-9][a-z0-9-]{0,63}$ (validate::invoke_skill).
CREATE TABLE pending_inputs (
 id TEXT PRIMARY KEY,
 session_id TEXT NOT NULL REFERENCES sessions(id),
 user_id TEXT NOT NULL REFERENCES users(id),
 user_version INTEGER NOT NULL,
 credential_id TEXT NOT NULL,
 credential_kind TEXT NOT NULL CHECK(credential_kind IN ('session','api_key')),
 command_id TEXT,
 message TEXT NOT NULL CHECK(length(CAST(message AS BLOB)) BETWEEN 1 AND 32768),
 invoke_skill TEXT CHECK(invoke_skill IS NULL OR length(invoke_skill) BETWEEN 1 AND 69),
 status TEXT NOT NULL DEFAULT 'pending' CHECK(status IN ('pending','consumed','withdrawn','rejected')),
 run_id TEXT,
 created_at TEXT NOT NULL,
 FOREIGN KEY(session_id,run_id) REFERENCES runs(session_id,id)
) STRICT;
CREATE UNIQUE INDEX pending_input_commands ON pending_inputs(user_id,command_id) WHERE command_id IS NOT NULL;
CREATE INDEX pending_input_queue ON pending_inputs(created_at,id) WHERE status='pending';

CREATE TABLE note_session_links (
 note_id TEXT NOT NULL REFERENCES notes(id),
 session_id TEXT NOT NULL REFERENCES sessions(id),
 created_by TEXT REFERENCES users(id),
 created_at TEXT NOT NULL,
 PRIMARY KEY(note_id,session_id)
) STRICT;
CREATE TABLE session_reads (
 user_id TEXT NOT NULL REFERENCES users(id),
 session_id TEXT NOT NULL REFERENCES sessions(id),
 position INTEGER NOT NULL DEFAULT 0 CHECK(position>=0),
 updated_at TEXT NOT NULL,
 PRIMARY KEY(user_id,session_id)
) STRICT;

-- ── scheduling ────────────────────────────────────────────────────────────────

-- The deployment-wide run lease: one run executes at a time. `expires_at` NULL means
-- free. Holder, token and expiry are re-checked inside every fenced write transaction.
CREATE TABLE scheduler_lease (
 singleton INTEGER PRIMARY KEY CHECK(singleton=1),
 holder TEXT,
 token INTEGER NOT NULL DEFAULT 0,
 run_id TEXT REFERENCES runs(id),
 expires_at TEXT
) STRICT;
INSERT INTO scheduler_lease(singleton) VALUES(1);

-- Fair queue: the least recently served bot runs first (NULL = never served).
CREATE TABLE agent_queue_fairness (
 bot_id TEXT PRIMARY KEY REFERENCES bots(id),
 served_at TEXT
) STRICT;

-- ── bot workspaces and checkouts ──────────────────────────────────────────────

-- One persistent Buildr workspace per bot. Writers record every workspace ever used in
-- bot_workspace_history and never record a historical workspace again (both checked in
-- Rust; formerly triggers).
CREATE TABLE bot_workspaces (
 bot_id TEXT PRIMARY KEY REFERENCES bots(id),
 workspace_id TEXT NOT NULL UNIQUE,
 integration_id TEXT NOT NULL REFERENCES integrations(id),
 integration_version INTEGER NOT NULL CHECK(integration_version>0),
 created_by_session TEXT NOT NULL REFERENCES sessions(id),
 created_at TEXT NOT NULL
) STRICT;
CREATE TABLE bot_workspace_history (
 workspace_id TEXT PRIMARY KEY,
 bot_id TEXT NOT NULL REFERENCES bots(id),
 recorded_at TEXT NOT NULL
) STRICT;

-- `repo` matches ^[A-Za-z0-9_.-]{1,100}/[A-Za-z0-9_.-]{1,100}$, `dir` matches
-- ^[A-Za-z0-9_.-]{1,100}$ and `default_branch` holds no whitespace or control
-- characters (validate::checkout_repo, checkout_dir, branch_name).
CREATE TABLE workspace_checkouts (
 workspace_id TEXT NOT NULL,
 repo TEXT CHECK(repo IS NULL OR length(repo) BETWEEN 3 AND 201),
 dir TEXT NOT NULL CHECK(length(dir) BETWEEN 1 AND 100 AND dir NOT IN ('.','..')),
 default_branch TEXT CHECK(default_branch IS NULL OR (length(default_branch) BETWEEN 1 AND 255 AND substr(default_branch,1,1)<>'-')),
 created_by_session TEXT NOT NULL REFERENCES sessions(id),
 run_id TEXT,
 call_id TEXT,
 lease_session_id TEXT REFERENCES sessions(id),
 created_at TEXT NOT NULL,
 PRIMARY KEY(workspace_id,dir),
 UNIQUE(workspace_id,repo),
 CHECK(repo IS NOT NULL OR dir='app'),
 CHECK((run_id IS NULL)=(call_id IS NULL))
) STRICT;
CREATE TABLE checkout_branches (
 session_id TEXT NOT NULL REFERENCES sessions(id),
 workspace_id TEXT NOT NULL,
 dir TEXT NOT NULL,
 branch TEXT NOT NULL CHECK(branch='starkbot/'||session_id),
 created_at TEXT NOT NULL,
 PRIMARY KEY(session_id,workspace_id,dir),
 FOREIGN KEY(workspace_id,dir) REFERENCES workspace_checkouts(workspace_id,dir) ON DELETE CASCADE
) STRICT;

-- Publication journals publish a workspace's `app` checkout (once per workspace).
CREATE TABLE session_publications (
 workspace_id TEXT PRIMARY KEY,
 session_id TEXT NOT NULL REFERENCES sessions(id),
 operation_id TEXT NOT NULL UNIQUE,
 integration_id TEXT NOT NULL REFERENCES integrations(id),
 integration_version INTEGER NOT NULL,
 state TEXT NOT NULL CHECK(json_type(state)='object'
  AND json_extract(state,'$.phase')='publication'
  AND json_extract(state,'$.stage') IN ('preparing','prepared','observing','succeeded')),
 created_at TEXT NOT NULL,
 updated_at TEXT NOT NULL
) STRICT;
CREATE INDEX session_publications_session ON session_publications(session_id);

-- ── evals ─────────────────────────────────────────────────────────────────────

CREATE TABLE eval_runs (
 id TEXT PRIMARY KEY,
 bot_id TEXT NOT NULL REFERENCES bots(id),
 suite TEXT NOT NULL CHECK(length(suite) BETWEEN 1 AND 200),
 status TEXT NOT NULL CHECK(status IN ('running','passed','failed','error','abandoned')),
 results TEXT NOT NULL CHECK(json_type(results)='object' AND length(CAST(results AS BLOB))<=4194304),
 created_by TEXT REFERENCES users(id),
 credential_id TEXT,
 created_at TEXT NOT NULL,
 updated_at TEXT NOT NULL
) STRICT;
CREATE INDEX eval_runs_bot_created ON eval_runs(bot_id,created_at DESC);
CREATE INDEX eval_runs_running ON eval_runs(bot_id,updated_at) WHERE status='running';

-- ── audit, commands ───────────────────────────────────────────────────────────

CREATE TABLE audit_log (
 id INTEGER PRIMARY KEY AUTOINCREMENT,
 user_id TEXT REFERENCES users(id),
 action TEXT NOT NULL,
 resource_id TEXT NOT NULL,
 data TEXT NOT NULL CHECK(json_valid(data)),
 created_at TEXT NOT NULL
) STRICT;
CREATE TABLE collaboration_audit (
 id TEXT PRIMARY KEY,
 actor_id TEXT NOT NULL REFERENCES users(id),
 credential_id TEXT NOT NULL,
 action TEXT NOT NULL,
 resource_id TEXT NOT NULL,
 data TEXT NOT NULL CHECK(json_valid(data)),
 created_at TEXT NOT NULL
) STRICT;
CREATE INDEX collaboration_audit_page ON collaboration_audit(created_at,id);
-- Idempotent command replay: the first result for (actor, command id) is returned again.
CREATE TABLE command_receipts (
 actor_id TEXT NOT NULL REFERENCES users(id),
 command_id TEXT NOT NULL,
 request_digest TEXT NOT NULL,
 result TEXT NOT NULL CHECK(json_valid(result)),
 created_at TEXT NOT NULL,
 PRIMARY KEY(actor_id,command_id)
) STRICT;

-- ── realtime outbox ───────────────────────────────────────────────────────────

-- Streams: `instance` (directory: members, channels, boards; resource is the nil UUID),
-- `bot` (a bot's session list activity), `channel`, `board`, `session`. Positions follow
-- commit order because the single writer serializes every transaction.
CREATE TABLE realtime_heads (
 stream TEXT NOT NULL CHECK(stream IN ('instance','bot','channel','board','session')),
 resource_id TEXT NOT NULL,
 position INTEGER NOT NULL DEFAULT 0 CHECK(position BETWEEN 0 AND 9223372036854775806),
 replay_floor INTEGER NOT NULL DEFAULT 1 CHECK(replay_floor>=1 AND replay_floor<=position+1),
 PRIMARY KEY(stream,resource_id),
 CHECK(stream<>'instance' OR resource_id='00000000-0000-0000-0000-000000000000')
) STRICT;
CREATE TABLE realtime_events (
 id TEXT PRIMARY KEY,
 stream TEXT NOT NULL,
 resource_id TEXT NOT NULL,
 position INTEGER NOT NULL CHECK(position>0),
 kind TEXT NOT NULL CHECK(length(kind) BETWEEN 1 AND 120),
 data TEXT NOT NULL CHECK(json_valid(data) AND length(CAST(data AS BLOB))<=261120),
 created_at TEXT NOT NULL,
 UNIQUE(stream,resource_id,position),
 FOREIGN KEY(stream,resource_id) REFERENCES realtime_heads(stream,resource_id) ON DELETE CASCADE
) STRICT;
CREATE INDEX realtime_events_retention ON realtime_events(created_at);
CREATE TABLE realtime_outbox (
 event_id TEXT PRIMARY KEY REFERENCES realtime_events(id) ON DELETE CASCADE,
 stream TEXT NOT NULL,
 resource_id TEXT NOT NULL,
 position INTEGER NOT NULL,
 created_at TEXT NOT NULL,
 published_at TEXT,
 FOREIGN KEY(stream,resource_id,position) REFERENCES realtime_events(stream,resource_id,position) ON DELETE CASCADE
) STRICT;
CREATE INDEX realtime_outbox_pending ON realtime_outbox(created_at,event_id) WHERE published_at IS NULL;
CREATE INDEX realtime_outbox_published ON realtime_outbox(published_at) WHERE published_at IS NOT NULL;
