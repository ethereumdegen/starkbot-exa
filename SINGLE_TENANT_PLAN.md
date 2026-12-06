# Single-tenant starkbot-exa on SQLite

Merged into `main` on 2026-12-06; this document records the port's decisions. It replaced the multi-tenant Postgres build; production runs on Render (see `docs/hosting.md`).

**Upstream changes folded in before the merge:** `72bfc17` (prompts in RON), `4b61fdf` (`buildr_workspaces`), `803d16d` (bot color picker), `eb01c54` (re-issued uncertain pull requests, Resolve, Release lease; upstream migration `0016`'s function became the view in `0003_unresolved_operations.sql`) and `4636b62` (pull requests from a hibernated workspace). Rewritten files (backend modules, schema, auth) got upstream's changes ported by meaning.

## Decisions

| Area | Decision |
| --- | --- |
| Tenancy | One instance = one team. Everyone in the instance shares bots, Agent Chat sessions, chat channels and task boards. Roles are instance-wide: `admin`, `member`, `viewer` (same capabilities as today's project roles). No projects, no per-bot membership, no row-level security. |
| Sign-in | [futureauth](https://github.com/ethereumdegen/futureauth-sdk) email one-time codes (and magic links), with the SDK's SQLite backend storing users/sessions/codes in our database. Google OIDC is removed. |
| Who may join | Emails in `ADMIN_EMAILS` become admins on first sign-in. Everyone else needs an email-bound invitation from an admin, or an email domain listed in `ALLOWED_EMAIL_DOMAINS` (joins as member). Anyone else is refused after code verification and gets no session. |
| Database | One SQLite file, `${DATA_DIR}/starkbot.db`, WAL mode. One fresh schema; the Postgres migration history is not carried over. Fresh start: no import of existing Postgres data. |
| Secrets | `INTEGRATION_ENCRYPTION_KEY` and `SECRET_STORE_ENCRYPTION_KEY` are generated into `${DATA_DIR}/keys.json` (mode 0600) on first boot unless set in the environment; environment values win. With Litestream both must be set in the environment (it replicates only the database); the entrypoint refuses to start otherwise, or when they differ from an existing `keys.json`. Keys are never stored in the database (a replica would then carry ciphertext and key together). |
| Realtime | Single process: the in-process broadcast plus database catch-up. Redis is removed; presence/typing are kept in memory. |
| Hosting | Hermes-style: everything durable lives in `/data`; the image is stateless and prebuilt (`ghcr.io/ethereumdegen/starkbot-exa`, amd64 + arm64); exactly one instance. Targets: Render (image + disk), DigitalOcean Droplet + volume (script), Fly.io (volume), Docker Compose. Optional Litestream replication to S3-compatible storage (DigitalOcean Spaces, R2, S3). DigitalOcean App Platform is unsupported (no volumes). |
| Backups | `web backup` (subcommand of the server binary) and the admin download `GET /api/v3/admin/backup` produce a consistent single-file snapshot (`VACUUM INTO` on a read-only connection), optionally with `keys.json`; Litestream when configured; platform disk snapshots otherwise. |

## Required configuration

| Variable | Required | Purpose |
| --- | --- | --- |
| `PUBLIC_URL` | yes (Render: `RENDER_EXTERNAL_URL` fallback) | Exact external origin |
| `FUTUREAUTH_SECRET_KEY` | yes | futureauth project secret (`vx_sec_…`) used to deliver codes |
| `ADMIN_EMAILS` | yes | Comma-separated admin emails |
| `DATA_DIR` | no (default `/data` in the image, `./data` locally) | Database, keys, backups |
| `ALLOWED_EMAIL_DOMAINS` | no | Domains whose users may join as members without an invitation |
| `FUTUREAUTH_API_URL`, `FUTUREAUTH_PROJECT_NAME` | no | Defaults `https://future-auth.com`, `starkbot-exa` |
| `LITESTREAM_REPLICA_URL` (+ `LITESTREAM_ACCESS_KEY_ID`, `LITESTREAM_SECRET_ACCESS_KEY`, optional `LITESTREAM_ENDPOINT`, `LITESTREAM_REGION`) | no | Enables continuous replication (then both encryption keys are required in the environment) |
| existing `STARKBOT_MAX_TURNS`, `STARKBOT_CONTEXT_BYTES`, `STARKBOT_MAX_RUN_SECS`, `BUILDR_BASE_URL`, provider base URLs | no | Unchanged |

## SQLite conventions (all code follows these)

- **Pools:** one writer pool with exactly 1 connection and a read-only read pool (`db::Db`). Every transaction that writes starts with `BEGIN IMMEDIATE` on the writer pool (`Db::write`), so writes are serialized and never fail with a lock upgrade (`SQLITE_BUSY`). Reads that must see a consistent snapshot use one read transaction (`Db::read`). PRAGMAs: `journal_mode=WAL`, `synchronous=FULL`, `foreign_keys=ON`, `busy_timeout=5000`, `journal_size_limit=64 MiB`. The writer pool's `before_acquire` replaces a connection whose sqlx transaction depth is not 0 (SQLite rolls back by itself on `SQLITE_FULL`/`SQLITE_IOERR`, sqlx's ROLLBACK then fails and the depth would stick). Migrations (`backend/migrations/`: the fresh schema `0001_single_tenant.sql`, then additive ones such as `0002_secret_use_audit.sql`, `0003_unresolved_operations.sql` and `0004_durability.sql`, never edited once released) run at boot on a dedicated connection with `foreign_keys=OFF` (so a migration may rebuild a referenced table), followed by a required-clean `PRAGMA foreign_key_check`; a populated database is first snapshotted to `backups/pre-migrate-<from>-to-<to>-<time>.db` (newest 3 kept, skipped when the disk lacks room), and a database with a migration this build does not know is refused. `instance_meta` (0004) holds the encryption key checks (`keys::verify_checks`, run by `AppState::open`). `Db::close` (readers, then writer) runs at shutdown after `worker::drain` waits ≤25 s for the run worker.
- **Never nest writers:** the writer has one connection, so opening a second write transaction, or calling futureauth (which uses the writer pool), while holding one waits until the 30 s acquire timeout.
- **Short write transactions:** never hold the writer across network I/O (already a rule). The scheduler heartbeat must not be starved: keep each write transaction small.
- **Row locks** (`FOR UPDATE`, `FOR SHARE`, `SKIP LOCKED`, advisory locks) disappear: the single writer serializes everything. Re-check invariants (fence token, status, version) inside the write transaction instead. `store::command_lock` and `collaboration::lock_resource` therefore have no SQLite equivalent; drop their calls.
- **Tables** are `STRICT`: a value of the wrong storage class is refused.
- **IDs:** UUIDs stored as TEXT, lowercase hyphenated, so JSON values and columns compare equal. Bind `db::id(uuid)` / `db::opt_id(..)` (a raw `Uuid` binds as a BLOB, which STRICT refuses); decode with `db::RowExt::uuid` / `opt_uuid` (or `uuid::fmt::Hyphenated`). The integer journals (`messages`, `events`, `steering`, `audit_log`, `chat_messages.seq`) are `INTEGER PRIMARY KEY AUTOINCREMENT`, never reused.
- **Time (decided):** TEXT, RFC 3339 UTC with exactly six fractional digits and `Z` (`2026-12-05T09:30:00.123456Z`, 27 bytes), so text order is time order and comparisons are plain string comparisons. Produce it with `db::ts(db::now())` (`now()` is truncated to microseconds); bind that string. Never bind a `chrono::DateTime` directly (sqlx writes `+00:00` and variable precision, which breaks ordering). Decoding into `DateTime<Utc>` works as usual (`RowExt::time`). Interval arithmetic happens in Rust (`now + Duration::days(7)`). No timestamp column has an SQL default; "never" is `NULL` (`scheduler_lease.expires_at`, `agent_queue_fairness.served_at`). futureauth's own tables use the SDK's format and are only touched by the SDK.
- **JSON:** TEXT columns holding JSON (`CHECK json_type(..)`/`json_valid(..)`); `json_extract`/`json_each` in SQL where needed, otherwise shape responses in Rust. `to_jsonb(row)` response building moves to Rust structs. `serde_json::Value` binds and decodes as TEXT.
- **Booleans:** INTEGER 0/1 with `CHECK (x IN (0,1))`; `bool` binds and decodes directly.
- **Search:** FTS5 for chat message search: `chat_messages_fts` is an external-content index over every `chat_messages.body` (keyed by `chat_messages.seq`), kept in sync by three triggers (the only triggers in the schema); queries join on `seq` and filter `deleted_at IS NULL`; build the MATCH string with `db::fts_query` (each word a quoted phrase, all required, like `plainto_tsquery`).
- **Checks:** simple `CHECK (... IN (...))`, length and JSON-shape checks stay in SQL; regex checks moved into Rust validation (`backend/src/validate.rs`): `bots.color` (`validate::bot_color`), `account_skills.name` (`skill_name`), `steering.invoke_skill` and `pending_inputs.invoke_skill` (`invoke_skill`), `workspace_checkouts.repo` (`checkout_repo`), `.dir` (`checkout_dir`), `.default_branch` (`branch_name`). Writers of those columns must call them.
- **Former triggers now in Rust:** `sessions.updated_at` is set by every session update; a run's status is copied into `sessions.run_status` by `store::sync_run_status` after every insert/status change of `runs`; writers of `bot_workspaces` insert the workspace into `bot_workspace_history` and refuse a workspace already in it; a session's `workspace_id` must be its bot's current `bot_workspaces.workspace_id` (checked before writing). The default chat channel is seeded by the migration (id `00000000-0000-0000-0000-000000000001`, "General").
- **No SQL functions or triggers** carry authorization: authorization lives in Rust (`auth.rs`).

## Data model (phase A schema)

- `projects`/`project_memberships` became instance-level `users` (`role`, `version`, `disabled_at`, linked to futureauth by `futureauth_user_id`). `external_identities`, `oauth_attempts`, `bot_memberships` are gone.
- Bots own their Agent Chat: `sessions.bot_id`, `bot_workspaces.bot_id`, `eval_runs.bot_id`, `agent_queue_fairness.bot_id` (the fair queue is per bot). `starkbot_core::Session.project_id` is now `bot_id`.
- Chat channels and task boards are instance-wide (no owner column). Integrations are instance-level connections (`integrations`, one live per kind); `settings` is one row (budget and policy).
- Pinned actors (`runs`, `steering`, `pending_inputs`, `approvals`, `sessions.auto_approver_*`, `api_keys`, `device_authorizations`) carry `user_id` + `user_version` instead of membership id/version.
- Realtime streams: `instance` (resource = nil UUID: members, channels, boards), `bot` (a bot's session activity), `channel`, `board`, `session`. `outbox::emit` writes head, event and outbox rows inside the domain transaction.

## Auth (phase A)

- futureauth verifies the email (codes and magic links; delivery through `FUTUREAUTH_API_URL`). starkbot keeps its own browser session on top: right after verification it revokes the SDK's session, applies admission, and issues `starkbot_session` (HttpOnly, SameSite=Lax, Secure on https, 30 days) with the double-submit CSRF token (`x-csrf-token` = `sha256("csrf:"+session)`) plus an exact `Origin` check on unsafe methods. Reason: the session row lives in our schema, so `Principal::write`/`read` re-check the credential, user version and role inside the same `BEGIN IMMEDIATE` transaction (the revocation pinning the Postgres locks gave), the session list/revoke API and CSRF binding stay as they were, and nothing depends on the SDK's internal session table. No futureauth session is ever left behind, admitted or not.
- Admission (`auth::admit`): an `ADMIN_EMAILS` address is admitted as an enabled admin (restored if demoted or disabled; such users cannot be changed through the members API); an existing enabled user keeps their role; a valid unexpired invitation for the email (case-insensitive, single use) grants its role and re-enables a disabled user; a new user of an `ALLOWED_EMAIL_DOMAINS` domain joins as member; anyone else gets 403 `not_admitted` and no session. Every admission settles the email's outstanding invitations.
- `Principal` (replaces `Identity` and the project `Principal`): `user_id`, `user_version`, `role`, `credential_id`, `credential_kind` (`session`/`api_key`), `scope` (`admin` for browser sessions; the key's scope). `control()` = member/admin with control/admin scope; `admin()` = admin with admin scope; `browser()` = cookie session. Role changes, disable and re-enable bump `users.version`, revoke the user's API keys (and, on disable, browser sessions); keys and pinned actors are valid only at their `user_version`. The last enabled admin cannot be demoted or disabled.
- Routes (all JSON, private responses):
  - `POST /api/v3/auth/code` `{email}` send a code; `POST /api/v3/auth/code/verify` `{email, code, replace_session?}` → `{user, csrf_token}` + cookie
  - `POST /api/v3/auth/magic-link` `{email}`; `POST /api/v3/auth/magic-link/verify` `{token, replace_session?}` (the futureauth dashboard callback should point at a web route that posts the token here); `POST /api/v3/auth/magic-link/preview` `{token}` → `{email, current_email}` without using the link. Verifying while the browser holds a valid session of a different user is 409 `session_exists` unless `replace_session` is true.
  - Sends (code and link, shared) and `device/start` are rate-limited in memory (`ratelimit.rs`; 429 `rate_limited` + `Retry-After`); the client IP is the TCP peer, or the header named by `CLIENT_IP_HEADER` (Render: `cf-connecting-ip`), or with `TRUST_PROXY_HEADERS=N` the Nth `X-Forwarded-For` entry from the right (Fly/Caddy 1).
  - `GET /api/v3/auth/session`, `POST /api/v3/auth/sign-out`, `GET /api/v3/auth/csrf`, `GET /api/v3/auth/sessions`, `DELETE /api/v3/auth/sessions/{id}`, `POST /api/v3/auth/sessions/revoke-all`
  - `GET /api/v3/me` → `{user, credential:{kind,scope}, csrf_token}`
  - `POST /api/v3/device/start`, `POST /api/v3/device/approve` `{user_code, scope?, name?}` (browser), `POST /api/v3/device/poll` `{device_code}` → 90-day key
  - `GET /api/v3/members`; `PATCH /api/v3/members/{user_id}` `{role?, disabled?}` (browser admin)
  - `GET|POST /api/v3/invitations` `{email, role}`, `DELETE /api/v3/invitations/{id}` (admin; POST/DELETE browser)
  - `GET|POST /api/v3/keys` `{name, scope, expires_in_days? (1..365, default 90)}`, `DELETE /api/v3/keys/{id}` (browser)
  - `GET /health/live`, `GET /health/ready` (also under `/api/v3/health/...`)

## API

- Single-tenant routes under `/api/v3/...` (no project id). Clean cutover: `/api/v2/projects/{id}` routes, project creation, project membership and project-scoped keys are removed. The web app, CLI, desktop shell and evals harness move to v3.
- API keys belong to a user and carry a scope (`read`, `control`, `admin`) capped by the user's role; revoking or downgrading the user invalidates them.
- Device login for the CLI stays (approve in the browser, mint a key).

## API v3 routes

Every route below needs a signed-in principal (browser session or API key) unless its role is "public"; "role" is the minimum instance role (`viewer` < `member` < `admin`), and member/admin actions also need a `control`/`admin`-scoped key when called with an API key ("browser": API keys get 403). Browser unsafe methods need `x-csrf-token` plus an exact `Origin`. `GET /api/v3/openapi.json` documents every mounted route (`openapi.rs` merges each module's utoipa `*Doc`; the test `openapi::tests` fails when a mounted path or method is undocumented, or a documented one is not mounted).

### Auth, team and API keys (`auth.rs`, `team.rs`)

Request and response shapes are under "Auth (phase A)" above.

| Method | Path | Role |
| --- | --- | --- |
| POST | `/api/v3/auth/code`, `/api/v3/auth/code/verify` | public |
| POST | `/api/v3/auth/magic-link`, `/api/v3/auth/magic-link/verify` | public |
| GET | `/api/v3/auth/session`, `/api/v3/auth/csrf`, `/api/v3/auth/sessions` | any, browser |
| POST | `/api/v3/auth/sign-out`, `/api/v3/auth/sessions/revoke-all` | any, browser |
| DELETE | `/api/v3/auth/sessions/{id}` | any, browser (own sessions) |
| GET | `/api/v3/me` | any |
| POST | `/api/v3/device/start`, `/api/v3/device/poll` | public |
| POST | `/api/v3/device/approve` | any, browser (key scope capped by role) |
| GET | `/api/v3/members` | viewer |
| PATCH | `/api/v3/members/{id}` | admin, browser |
| GET | `/api/v3/invitations` | admin |
| POST | `/api/v3/invitations` | admin, browser |
| DELETE | `/api/v3/invitations/{id}` | admin, browser |
| GET | `/api/v3/keys` | any (own keys) |
| POST | `/api/v3/keys` | any, browser (scope capped by role) |
| DELETE | `/api/v3/keys/{id}` | any, browser (own keys) |

### Health, contract and backup (`health.rs`, `openapi.rs`, `backup.rs`)

| Method | Path | Role | Notes |
| --- | --- | --- | --- |
| GET | `/health/live`, `/api/v3/health/live` | public | `{status:"ok"}` |
| GET | `/health/ready`, `/api/v3/health/ready` | public | 200 or 503 `{ready, missing, writer}` plus `storage::report` (database/WAL/disk bytes, `disk_low`, replication) |
| GET | `/api/v3/openapi.json` | public | OpenAPI 3.1; security schemes `bearer` (`sbe_` key) and `cookie` (`starkbot_session`) |
| GET | `/docs` | public | HTML pointer to the contract |
| GET | `/api/v3/admin/backup` | admin (admin scope) | `?include_keys=` (default false) → `application/x-tar` attachment: `starkbot.db` (a consistent snapshot, `backup.rs`), `keys.json` when requested, `BACKUP_NOTICE.txt` naming any encryption key the archive lacks (environment keys are never included). 507 `insufficient_storage` without room for the snapshot (database + 10 %), 409 while another download runs |
| GET | `/api/v3/admin/storage` | admin (admin scope) | `storage::report` plus the retention policy (`storage.rs`) |

### Team chat and task boards (`collaboration.rs`)

Channels and boards are instance-wide. Response JSON keeps the v2 field names, minus `project_id` (gone with tenancy; linked sessions carry `bot_id` instead). Decimal strings: message `position`, channel `read_position`/`last_position`/`unread_count`, column/note `rank`, `cursor`.

| Method | Path | Role | Notes |
| --- | --- | --- | --- |
| POST | `/api/v3/commands` | member (`chat.read`: viewer) | `{id, operation, resource_id, payload}`. `channel.create`/`board.create` target the instance (`resource_id` = nil UUID); `chat.*` a channel; `board.update`, `column.*`, `note.*`, `link.create` a board. Same id + same request → stored receipt; same id + different request → 409. Revision mismatch → 409 with `error.current`/`error.draft`. Edits/deletes of others' messages need admin. |
| GET | `/api/v3/channels` | viewer | `?after=&limit=` → `{channels, has_more, next_after}` |
| GET | `/api/v3/channels/{id}` | viewer | `{channel, messages, cursor, has_more, next_before}` |
| GET | `/api/v3/channels/{id}/messages` | viewer | `?before=<position>&limit=&reply_to=` |
| GET | `/api/v3/chat/search` | viewer | `?q=&channel_id=&before=<message id>&limit=`; FTS5, every word required, deleted messages excluded, newest first |
| GET | `/api/v3/boards` | viewer | `?after=&limit=` → `{boards, has_more, next_after}` |
| GET | `/api/v3/boards/{id}` | viewer | `?before=<note id>&limit=` → `{board, columns, notes (cards: 160-char body, empty checklist, checklist_count, summary), cursor, has_more, next_before}` |
| GET | `/api/v3/notes/{id}` | viewer | `{note, comments, links: {messages, sessions}, cursor}` |
| GET | `/api/v3/notes/{id}/revisions` | viewer | last 100 snapshots |

### Realtime (`realtime.rs`)

| Method | Path | Role | Notes |
| --- | --- | --- | --- |
| GET (WebSocket) | `/api/v3/realtime` | viewer | One socket per client for the whole instance. Browser sessions (and any client sending `Origin`) must send the exact `PUBLIC_URL` origin. |

- Server frames: `hello` `{user_id, version: 3, presence_available: true, durable_transport: "sqlite", replay_retention_seconds}`, `subscribed`, `event` `{event: {id, stream, resource_id, position, kind, data, created_at}}` (no `project_id`), `resync_required` `{stream, resource_id, position, replay_floor, snapshot_url}`, `presence` `{users: [{user_id, connections}], truncated, ttl_seconds: 45}`, `ephemeral` `{kind: presence|typing|drag, user_id, connection_id, data: {value, ttl_seconds}, expires_at}`, `ack` `{id, result}`, `error`.
- Client frames: `subscribe` `{stream, resource_id, after}` (max 16), `unsubscribe`, `command` (as `POST /api/v3/commands`), `presence`/`typing`/`drag` `{stream, resource_id, data}` (typing/drag need member).
- Streams: `instance` (nil UUID; kinds `instance.activity`, `instance.channel_created`, `membership.*`, …), `bot`, `channel`, `board`, `session`. Snapshot URLs: `/api/v3/channels/{id}`, `/api/v3/boards/{id}`, `/api/v3/bots/{bot_id}/sessions/{id}`, `/api/v3/bots/{id}/sessions`, `/api/v3/channels` (instance).
- Subscribe cursor: snapshot GETs send `x-stream-cursor` (`stream_cursor.rs`, a middleware: `outbox::head` read just before the handler, set on 2xx only; route→stream table there). The web subscribes each stream from the lowest cursor of its first snapshots (0 only if one had none), batches events per stream and reloads each affected resource at most once per 250 ms (trailing edge); `instance` events reload only the list they change.
- Browser writes with a missing/stale `x-csrf-token` are 403 `csrf_mismatch` (distinct from `forbidden`).
- The credential is re-checked every 2 s: revoked, expired, disabled or downgraded (any role/version change) → close 1008. A 401/403 on a socket command also closes it.

### Connections, settings and usage (`integrations.rs`, `chatgpt.rs`)

Instance-level connections, one live per kind (`buildr`, `openai`, `anthropic`, `chatgpt`). A secret is verified upstream (Buildr `whoami`; the provider's models list) with no transaction held, then stored AES-256-GCM-encrypted with `Config::encryption_key` (AAD binds id, kind and version) and never returned. A run pins the live connections (id + version) when queued; `integrations::state_for_run` decrypts exactly those into a run-scoped `AppState` (`buildr`, `executor`, provider key, or `Config::chatgpt_connection`). Revoking bumps `version`, so pinned runs stop instead of switching funding.

The ChatGPT plan (`chatgpt.rs`, migration `0005_chatgpt_plan.sql`): OpenAI's Sign in with ChatGPT plan usage for open-source self-hosted apps. The instance's `ext_agent_host_id` (`urn:uuid:…`) lives in `instance_meta` (`chatgpt.ext_agent_host_id`); `chatgpt_registrations` keeps issued client ids (saved before the code exchange); `chatgpt_attempts` holds 10-minute single-use sign-ins bound to the admin's browser session (state/nonce hashed, PKCE verifier encrypted). The `chatgpt` row's ciphertext is `{access_token, refresh_token}`; refreshes re-encrypt it at the same version (single-flight, `chatgpt::access_token`), so pinned runs continue; a refused refresh sets `metadata.status='needs_reconnect'` and clears the tokens. Session provider `chatgpt` streams `POST {api}/responses` with the bearer access token (`starkbot_agent::BearerSource`), `store:false`, `stream:true`, tools in one namespace, no `max_output_tokens`. A new session with no provider defaults to the plan's first listed model while it is connected and usable.

Refresh and revocation rules: `chatgpt::access_token` runs in a detached `tokio::spawn` (callers queue on the refresh lock and read the stored result), so a refresh whose callers were all cancelled still stores the rotated tokens; `store_tokens` retries the writer (3 attempts) and reports `rows_affected`. Tokens obtained for a connection that was replaced or disconnected meanwhile are revoked, never handed out. Every discarded, still-valid refresh token is revoked at OpenAI: the replaced connection's on a new sign-in (`complete` holds the refresh lock while replacing), the renewed one when a refresh loses plan scope, returns incomplete credentials or names another account, and the issued one when a sign-in returns incomplete credentials. `start` without `new_account` uses the live (or needs-reconnect) connection's registration and `login_hint`. Plan reasoning items are tagged with the connection id (`provider_data.account`, from `BearerSource::account`) and encrypted reasoning is replayed only to that connection.

| Method | Path | Role | Notes |
| --- | --- | --- | --- |
| GET | `/api/v3/integrations` | viewer | live connections: `{id, kind, name, metadata, version, created_at}` |
| POST | `/api/v3/integrations` | admin (admin scope) | `{kind, name?, secret}` → 201; 400 bad kind/secret (including `chatgpt`) or provider refusal, 409 a live one exists, 502 upstream verification failed |
| DELETE | `/api/v3/integrations/{id}` | admin | 204; 404 when not live. `chatgpt`: revokes the refresh token at OpenAI first; 200 `{remote_revocation:"unconfirmed", message}` when OpenAI did not confirm |
| POST | `/api/v3/integrations/chatgpt/start` | admin, browser | `{new_account?}` → `{authorize_url, redirect_uri, expires_at, registration: new\|saved}` |
| POST | `/api/v3/integrations/chatgpt/complete` | admin, browser (the attempt's session) | `{callback_url}` → 201 connection; 400 `chatgpt_callback_invalid`/`_attempt_unknown`/`_attempt_expired`/`_access_denied`/`_registration_incomplete`/`_identity_invalid`/`_plan_not_allowed`/`_code_rejected`, 403 `chatgpt_attempt_forbidden`, 409 `chatgpt_attempt_used`/`_account_mismatch`, 502 OpenAI unavailable |
| GET | `/api/v3/models` | viewer | curated catalog plus the ChatGPT plan (`chatgpt`, always listed first, with its account's models); `configured` = a usable live provider connection (for `chatgpt`: connected, not waiting for re-connection, at least one model), otherwise `notice` says why |
| GET | `/api/v3/settings` | viewer | `{budget, policy}` |
| GET/PUT | `/api/v3/budget` | viewer / admin | `{monthly_token_limit: u64 or null}` (UTC calendar month, input+output tokens) |
| GET/PUT | `/api/v3/policy` | viewer / admin | instance effect policy (`allow_provision`, `allow_write`, `allow_shell`, `allow_publish`, `allow_public_preview`); sessions can only narrow it |
| GET | `/api/v3/usage` | viewer | `{period_start, input_tokens, output_tokens, cache_read_tokens, cache_write_tokens, total_tokens, monthly_token_limit, limit_reached, accounting}` |

Instance stream events: `integration.created`, `integration.updated` (a ChatGPT plan connection needs re-connection), `integration.revoked`, `budget.updated`, `policy.updated`.

### Bots and the secrets store (`bots.rs`)

Every user sees every bot. A bot's manager is an admin, or its creator while they still hold control authority (member/admin). Vaults are personal (one per user, `Config::secrets_encryption_key`); a vault reaches a bot only through an explicit grant made by someone who manages that bot. All secret and grant routes are browser-only (API keys get 403).

| Method | Path | Role | Notes |
| --- | --- | --- | --- |
| GET | `/api/v3/bots` | viewer | `{bots: [{id, name, color, created_by, created_at, updated_at}], has_more: false}` |
| POST | `/api/v3/bots` | member, browser | `{name (1..100 bytes, trimmed), color (#RRGGBB)}` → 201 |
| GET | `/api/v3/bots/{bot_id}` | viewer | one bot; 404 |
| PATCH | `/api/v3/bots/{bot_id}` | bot manager, browser | `{name?, color?}` |
| GET | `/api/v3/secrets` | any, browser | the caller's vault entries (metadata only) |
| POST | `/api/v3/secrets` | any, browser | `{name, value}` → 201 |
| PUT / DELETE | `/api/v3/secrets/{id}` | owner, browser | replace (bumps `key_version`) / revoke; 404 for others' |
| GET | `/api/v3/bots/{bot_id}/secrets/grant` | any, browser | the caller's grant to this bot or `null` |
| PUT / DELETE | `/api/v3/bots/{bot_id}/secrets/grant` | bot manager, browser | `{scope: metadata|use, expires_at?}` (one grant per vault and bot) / revoke |

Instance stream events: `bot.created`, `bot.updated`.

Agent use (`secret_use.rs`, migration `0002_secret_use_audit.sql`): a grant counts while unrevoked, unexpired and its vault owner is an enabled non-viewer. `secrets_list` (backend tool, Read; not in plan mode) lists granted names with `usable` (`use` scope, Buildr env name rule, unique across granted vaults). `bash`/`build`/`test`/`serve` take `secrets`; such a call always needs an exact approval (never policy or auto mode; refused in plan mode), whose binding carries `secrets: [{name, secret_id, key_version}]`. The dispatch checkpoint re-resolves, decrypts, writes one `secret_access_audit` row per entry (`operation='use'`, `call_id`, `approval_id`, `user_id` = approver) and adds the values to `RunRuntime`'s redaction config; `integrations::state_for_run` reloads them from the audit rows for a resumed run. Tool checkpoints are stored through `store::mask_secrets`. Values reach Buildr only as the request's `env`.

### Skills (`skills.rs`)

An account skill is active on a bot iff it is enabled there and its owner is an enabled non-viewer (`users.role`, `users.disabled_at`); one active name per bot.

| Method | Path | Role | Notes |
| --- | --- | --- | --- |
| GET / POST | `/api/v3/skills` | any, browser | the caller's library / `{name, description, body, hidden?}` → 201 (409 duplicate name) |
| PATCH / DELETE | `/api/v3/skills/{id}` | owner, browser | `{name?, description?, body?, hidden?, expected_updated_at}` (409 stale or `skill_name_conflict` on an enabled bot) / delete |
| GET | `/api/v3/bots/{bot_id}/skills` | viewer | `{active, mine, can_disable_others, can_enable}` |
| PUT | `/api/v3/bots/{bot_id}/skills/{skill_id}` | browser; owner with member role to enable, owner or admin to disable | `{enabled}` → 204; 409 `skill_name_conflict` |
| GET | `/api/v3/bots/{bot_id}/sessions/{session_id}/skills` | viewer | skills invocable with `/skill:` (active account skills + the transcript's repository index) |

### Agent Chat (`api.rs`)

A bot's sessions and runs, reached only through that bot (another bot's id → 404). Paths below abbreviate `/api/v3/bots/{bot_id}/sessions/{session_id}` as `…/{session_id}` and `/api/v3/bots/{bot_id}/runs/{run_id}` as `…/{run_id}`. Bodies are the `starkbot_core` types (`Session`, `CreateSession`, `Input`, `Accepted`, `Run`, `Event`, `Approval`, `ResolveApproval`, `PendingInput`, `SessionReadState`, `Checkout`), now with `bot_id` instead of `project_id`.

| Method | Path | Role | Notes |
| --- | --- | --- | --- |
| GET | `/api/v3/bots/{bot_id}/sessions` | viewer | `?after=<session id>&limit=` (≤100), newest first |
| POST | `/api/v3/bots/{bot_id}/sessions` | member | `{title?, task_id?, provider?, model?, policy?}` → 201; no model → catalog default; `task_id` links that note (`board.link_created`) |
| GET | `/api/v3/bots/{bot_id}/sessions/read-state` | viewer | the caller's `{session_id, position, head, unread}` per session; `?after=&limit=` |
| GET | `…/{session_id}` | viewer | |
| PATCH | `…/{session_id}` | member | `{title?, archived?, provider?+model? (before any run or consumed context), policy?, mode? (no active run), auto_approve?}`; enabling auto mode pins the caller (`auto_approved_by`, `auto_approver_user_version`, credential) |
| GET / POST | `…/{session_id}/read` | viewer | read position / `{position}` advance (never backwards, never past the session stream head) |
| GET | `…/{session_id}/runs` | viewer | `?after=<run id>&limit=`, newest first; a full page sends `x-next-cursor` |
| GET | `…/{session_id}/messages` | viewer | forward `?after=<message id>` or `?tail=true&before=<message id>`; `x-prev-cursor`/`x-next-cursor` |
| POST | `…/{session_id}/messages` | member | `{message, command_id?}` → 202 `{session_id, run_id}`: queues a run pinned to the caller and the live connections, wakes the worker. Same `command_id` + same input → same run, else 409. 409 archived / active run / unresolved remote effects; 403 `budget_exhausted`; leading `/skill:<name>` validated |
| GET / POST | `…/{session_id}/inputs` | viewer / member | pending inputs (≤32) / queue one → 202 (`session.input_queued` on the `bot` and `session` streams) |
| DELETE | `…/{session_id}/inputs/{input_id}` | member | withdraw → 204 (`session.input_deleted`) |
| GET | `…/{session_id}/diff` | viewer | `?repo=`; read-only Buildr `git diff` of a checkout |
| GET | `…/{session_id}/checkouts` | viewer | the bound workspace's checkouts with this session's branch and lease holders (`lease: {session_id, holder: active|unreconciled|idle, run_id?}`; a holder paused awaiting input on unresolved operations is `unreconciled`) |
| GET | `…/{session_id}/unresolved` | viewer | the session's unresolved operations (≤100, oldest first): `{run_id, run_status, tool_call_id, tool, arguments (redacted), detail?, created_at}` from the `unresolved_invocations` view, runs not queued or running |
| GET / PUT | `…/{session_id}/todo` | viewer / member | `{phases, revision}` / `{phases, expected_revision}` (no active run; compare-and-set; the edit joins the transcript as a reminder) |
| GET | `…/{session_id}/plans` | viewer | `propose_plan` reviews, newest first (≤100) |
| POST | `…/{session_id}/release-workspace` | member | detach (no active run, publication or unresolved effect); releases only leases whose tree Buildr verifies clean; audited `workspace_released` |
| GET | `/api/v3/bots/{bot_id}/workspace` | viewer | the bot workspace (checkouts with branches and `lease` holder state, attached sessions, live status through the owning connection, `can_release_leases`) or `null` |
| POST | `/api/v3/bots/{bot_id}/workspace/release-lease` | control authority and (admin role or the bot's creator); same rule as upstream | `{dir, session_id}` → `{workspace_id, repo, dir, previous_session_id, cancelled_run_ids, stopping_run_ids, abandoned, dirty, message}`: cancels the holder's queued/awaiting runs (running ones get `cancel_requested`), settles its unresolved operations as abandoned (`remote_unknown_settled`, `operation_abandoned`), clears the lease (`checkout_lease_released` event + audit); tree checked clean/dirty through the owning connection before the write transaction; never touches files. 403 / 404 unknown bot or dir / 409 no workspace, lease moved, or `app` with an unfinished publication |
| GET | `…/{run_id}` | viewer | |
| GET | `…/{run_id}/trace` | viewer | `?after=<event id>&limit=` (≤1000) |
| GET | `…/{run_id}/events` | viewer | SSE (`Last-Event-ID`/`after`); ends after a terminal or awaiting-input replay or when the credential no longer holds unchanged |
| POST | `…/{run_id}/steer` | member | `{message, command_id?}` → 202; resumes an awaiting-input run without pending approval or indeterminate call; ≤32 pending |
| POST | `…/{run_id}/cancel` | member | queued/awaiting-input → `cancelled` now (interrupted tool calls completed, `run_end`); running → `cancel_requested` |
| POST | `…/{run_id}/reconcile` | member | paused/ended runs only; observes known Buildr jobs, reads back unconfirmed writes and re-issues an unresolved `pull_request` once (`settle::{stale, observe, record}`, `Scope::Run`) before the write transaction; a run paused on a pull request so settled is queued again when nothing else is unresolved (`automatically_resumed`); audited `remote_jobs_reconciled` |
| POST | `…/{run_id}/resolve` | member | `{tool_call_id, outcome: not_applied|applied}` on a paused/ended run: `store::settle_invocation` completes the call (`remote_not_started` error / `remote_finished` attestation), replaces the context result, `operation_resolved` event + audit; queues the session's paused run (no pending approval) once nothing is unresolved; 409 running/queued or nothing to settle |
| GET | `…/{run_id}/approvals` | viewer | `?after=<approval id>&limit=&status=pending`; a full page sends `x-next-cursor`; pending past expiry reads `expired` |
| POST | `/api/v3/bots/{bot_id}/approvals/{approval_id}/resolve` | member | `{approved, note?}` on an awaiting-input run: digest re-checked against the current binding, initiating authority re-checked when approving; writes `status`, `resolved_by`, `approver_user_version`, `approver_credential_id/kind`, `note`; approved `propose_plan` leaves plan mode; a denial records an error tool result; the run is requeued and the worker woken |

Session changes publish `session.created`/`session.updated` on the `bot` and `session` streams.

### Evals (`evals.rs`)

| Method | Path | Role | Notes |
| --- | --- | --- | --- |
| GET | `/api/v3/bots/{bot_id}/evals` | viewer | `?limit=` (1..100, default 50) summaries `{id, suite, status, reason, totals, jev_usage, created_at, updated_at}`, newest first |
| POST | `/api/v3/bots/{bot_id}/evals` | member | `{suite, status (running/passed/failed/error), results {cases[], totals{}}}` → 201 |
| GET | `/api/v3/bots/{bot_id}/evals/{eval_id}` | viewer | the run with its results document and `bot_id` |
| PUT | `/api/v3/bots/{bot_id}/evals/{eval_id}` | member; the creating credential or an admin | `{status, results}`; 409 once finished or abandoned |

Results are at most 4 MiB (413; these routes accept bodies up to 4 MiB + 64 KiB, the global limit is 96 KiB). Before every read or update, `running` runs not updated for 10 minutes become `abandoned` (inside the write transaction). Summary fields come from `json_extract` on `results`.

### Run execution (`runtime.rs`, `worker.rs`, `settle.rs`)

No routes. `lib::app` starts `worker::start` (claim → `drive` → `finish`; woken by `AppState::wake` or every 500 ms); `lib::routes` is the router without background tasks (tests). The Agent Chat routes (`api.rs`) queue runs, resolve approvals, toggle auto/plan mode and reconcile runs; they call `state.wake.notify_one()` after queuing or resuming, use `settle::{stale, observe, record}` with `Scope::Run`, `runtime::{denial_message, plan_arguments, ADOPTION_TOOL}`, `skills::{parse_invocation, validate_invocation}` and `integrations::{state_for_session, state_for_run, state_for_remote_run, state_for_remote_session, instance_buildr}`. Releasing a workspace only clears `sessions.workspace_id`; binding one goes through `store::attach_session_workspace`.

## Port status

Phase A (done): `db.rs`, `keys.rs`, `config.rs`, `auth.rs`, `team.rs` (members, invitations, keys; replaces `projects.rs`), `outbox.rs` (realtime event writes), `store.rs` (fully ported), `scheduler.rs` (claim, pending-input promotion, `renew`/`heartbeat`, `release`, `finish`, `supervise`), `health.rs` (live/ready/error normalization, moved out of `api.rs`), `validate.rs`, `model_catalog.rs`, `lib.rs`/`bin/web.rs` boot. Deleted: `identity.rs` (Google OIDC; replaced by `auth.rs`), `projects.rs` (replaced by `team.rs`), `bin/migrate.rs` (migrations run at boot), the Postgres migrations, the `redis` and `jsonwebtoken` dependencies.

Phase B (done): every module is back in the tree and on SQLite.

| Item | Notes for the port |
| --- | --- |
| `api.rs` | **Ported (phase B).** Routes in "API v3 routes" (Agent Chat). Reads in one `Principal::read` snapshot, writes in one `Principal::write` transaction (principal re-verified); remote Buildr checks before it. `store::command_lock` is gone: command-id idempotency is re-checked inside the write transaction (unique `runs`/`steering`/`pending_inputs` `(user_id, command_id)`). Context appends use `json_insert(…,'$[#]',…)`; JSON predicates use `json_extract`. `live`/`ready`/`normalize_error` copies deleted (`health.rs`). OpenAPI and `/docs` restored in `openapi.rs`. |
| `runtime.rs` | **Ported (phase B).** Every write through `Fence::transaction` (lease holder/token/expiry and run fence/status re-checked); `effect_transaction` before new effects. No write transaction is held across a model or Buildr request. Tool journal, dispatch checkpoint (authority, budget, policy, consumed approval digest re-checked in the checkpoint transaction), indeterminate pause, adoption with fingerprints, lease take/transfer/reclaim and publication journal unchanged; the publication upsert's JSON predicates are evaluated in Rust in the same write transaction. The former `bot_workspaces_guard`/history and `sessions_workspace_guard` triggers are `store::record_bot_workspace` and `store::attach_session_workspace`. Writers call `validate::checkout_repo/checkout_dir/branch_name`. |
| `worker.rs` | **Ported (phase B).** `worker::start` (from `lib::app`), `drive` uses `scheduler::heartbeat` and, on shutdown, `scheduler::release`. Model-facing text lives in `backend/prompts.ron` (`prompts.rs`, upstream ADR 0001 / `72bfc17`). |
| `collaboration.rs` | **Ported (phase B).** Routes in "API v3 routes". Responses are Rust structs (`Channel`, `ChatMessage`, `Board`, `Column`, `Note`, `Comment`, `NoteRevision`); `lock_resource` is gone (the single writer serializes commands, `Principal::read` gives one snapshot). Instance activity kinds renamed `project.*` → `instance.*`. |
| `realtime.rs` | **Ported (phase B).** Publisher polls `realtime_outbox` every 250 ms and broadcasts in-process; retention prune every 60 s (7 days, raises `replay_floor`; also published outbox rows after 1 day and device logins expired > 1 day); presence leases and typing/drag are in memory with TTLs (45 s / 6 s / 3 s). `realtime::start` is called from `lib::app`. The hourly `storage::start` job (also from `lib::app`) prunes expired `auth_sessions`, futureauth's expired rows, `command_receipts` > 30 days and finished runs' `text_delta` events > 7 days, then `wal_checkpoint(TRUNCATE)` while no run holds the lease. |
| `integrations.rs` | **Ported (phase B).** Routes in "API v3 routes". |
| `bots.rs` | **Ported (phase B).** Routes in "API v3 routes"; no projects, memberships or agent-project fields in responses. |
| `skills.rs` | **Ported (phase B).** Routes in "API v3 routes"; the per-session skills route moved here from `api.rs`. |
| `settle.rs` | **Ported (phase B).** Upstream `eb01c54`: `Observed::{File, PullRequest}`; an unresolved `pull_request` is re-issued once (`ToolExecutor::reissue_pull_request`; lease checks only while the instance budget allows and `store::run_authorized`), recorded through `store::settle_invocation`. |
| `evals.rs` | **Ported (phase B).** Routes in "API v3 routes" (Evals). |
| `bin/admin-key.rs` | **Deleted (phase B).** It provisioned the Postgres runtime role and administered project keys. Headless bootstrap is `ADMIN_EMAILS` (first sign-in is admin); keys come from `POST /api/v3/keys` or device login; backups from `web backup` / `GET /api/v3/admin/backup` (`backup.rs`). `web` is the only binary. |
| `AppState` fields | Re-added: `realtime` hub, `buildr`/`executor` (always `None` on the instance state; set per run from its pinned connection), `wake`, `scheduler_done`. `config_errors` is gone. |
| Tests | Phase D ports `tests.rs`, `test_support.rs` and the remaining `*_tests.rs`. SQLite replacements already exist for: `adoption_tests.rs` → `checkout_lease_tests.rs`; `reconcile_tests.rs` (runtime/lease-check paths; the `/runs/{run_id}/reconcile` HTTP cases are still to port), `auto_mode_tests.rs`, `plan_mode_tests.rs` (runtime parts), parts of `bot_workspace_tests.rs` and `tests.rs` (fencing, approvals) → `exec_tests.rs`; `skills_tests.rs`, `bot_settings_tests.rs` → `instance_tests.rs`. New in phase B: `api_tests.rs` (session/run lifecycle, approvals, cancel, inputs, steering, read positions, viewer and key-scope refusals, evals) and `openapi::tests` (mounted routes = documented routes). |
| Hosting | **Done (phase E)**, README included. See "Hosting (phase E)" below. |

futureauth: `backend/Cargo.toml` uses the published `futureauth = "0.6.1"` (crates.io; SQLite backend, `default-features = false`, features `sqlite`, `axum-integration`; 0.6.1 claims each OTP attempt atomically, so parallel guesses can't exceed the 4-guess limit). Its tables (`"user"`, `session`, `verification`) are created by `FutureAuth::ensure_tables` at boot.

## Hosting (phase E)

Full operator guide: `docs/hosting.md`.

- **Image** (`Dockerfile`): `linux/amd64` + `linux/arm64`. The web and Rust stages run on `$BUILDPLATFORM` and cross-compile for `$TARGETARCH` (Debian cross gcc + `rustup target`), so no compiler runs under QEMU. Runtime: Debian slim, uid 10001, `VOLUME /data` (owned by 10001), `DATA_DIR=/data`, `web` + `litestream` (0.5.19, sha256-pinned per arch) + `deploy/docker/entrypoint.sh`; no `migrate` binary.
- **Entrypoint**: runs the given command. For the server: installs a restore drop first (`/data/restore/starkbot.db` [+ `keys.json`] replaces the database; the old db/wal/shm/Litestream state/keys move to `/data/backups/replaced-<time>/`); with `LITESTREAM_REPLICA_URL` set it checks the env keys (trimmed, like `keys.rs`), writes the Litestream config (`LITESTREAM_ENDPOINT`/`REGION` optional, control socket `${TMPDIR:-/tmp}/litestream.sock`), restores `starkbot.db` from the replica when missing (`-if-db-not-exists -if-replica-exists`), then `litestream replicate -exec` with `LITESTREAM_STATUS_URL=unix://<socket>` exported (the server reads `GET /list` → `last_sync_at` for `replication_stale`). Tests: `deploy/docker/entrypoint_test.sh` (stub `web`/`litestream`).
- **Backup**: `backup.rs` (`snapshot`, `to_dir`, the route and `BackupDoc`), `web backup [--output DIR] [--include-keys]` in `bin/web.rs`, `keys::not_in_file`. A subcommand rather than a second `[[bin]]`: one executable in the image, shared `DATA_DIR`/key handling.
- **CI** (`.github/workflows/ci.yml`): `secrets` (gitleaks), `offline` (`cargo test --workspace --all-targets`, release build; no Postgres/Redis), `image` (shellcheck, `entrypoint_test.sh`, `docker compose config`, amd64 build, `deploy/docker/smoke.sh` incl. a Litestream file-replica restore, replication status and a restore drop, an arm64 build whose `web --version` and `litestream version` run under QEMU, then multi-arch push to `ghcr.io/ethereumdegen/starkbot-exa`: `latest` + `sha-<sha10>` from `main`, semver from `v*` tags; the former `single-tenant[-<sha10>]` branch tags are no longer published), `live` (manual dispatch in the `live-evals` environment; fails early when `STARKBOT_URL`/`STARKBOT_BOT_ID`/`STARKBOT_API_KEY` are empty).
- **Restore drop validation**: the entrypoint accepts a drop only with the `SQLite format 3\0` header (plus `PRAGMA integrity_check` when `sqlite3` exists; the image has none); otherwise it renames it `starkbot.db.rejected-<time>` before anything moves and boots the existing database.
- **Client IP on Render**: `CLIENT_IP_HEADER=cf-connecting-ip` (Cloudflare sets it and rejects client-sent values) instead of `TRUST_PROXY_HEADERS`, which stays for Fly and Caddy.
- **Render**: two supported shapes, image Blueprint (`render.yaml`) and Dockerfile service with a disk (the live service; Auto-Deploy "After CI Checks Pass" / `autoDeployTrigger: checksPass`). Rollback cannot cross a migration; restore via the restore drop.
- **Targets**: `render.yaml` (image + 1 GB disk at `/data`, `0.5c-512mb`, `/health/ready`, generated encryption keys), `deploy/digitalocean/deploy.sh` (doctl; Droplet + volume + cloud-init Docker/Caddy, env over SSH), `fly.toml` (one Machine, `--ha=false`, volume), `docker-compose.yml` (+ Caddy profile `https`), `.env.example`.

## Phases

| Phase | Work | Owner |
| --- | --- | --- |
| 0 | futureauth SDK SQLite backend (`~/ai/futureauth-sdk`, branch `sqlite-support`) | agent FutureauthSqlite |
| A | Foundation: schema, db module and pools, config/data dir/key generation, auth (futureauth, roles, invitations, API keys, device login), `store.rs` transaction helpers, scheduler lease/fence. Builds and boots. | one agent |
| B | Port the remaining modules to SQLite and v3 routes: api, runtime, collaboration, realtime (no Redis), integrations, bots, skills, evals, settle, admin binary. | parallel agents, one module set each |
| C | Clients: web (routes, sign-in with code/magic link, members & invitations, remove project UI), CLI, desktop, evals harness. | parallel agents |
| D | Tests: SQLite fixture (temp file per test), port the integration suite, drop tenancy/RLS tests, add single-tenant authorization tests. Tests run without any external service. | agents per area |
| E | Hosting: multi-arch image to GHCR, `/data` volume, entrypoint with optional Litestream, `render.yaml`, DigitalOcean Droplet script, `fly.toml`, `docker-compose.yml`, backup command; README rewrite plus `docs/`. | one agent + me |
| F | Verification: full test suite; local end-to-end smoke (sign-in against a stubbed futureauth, bot, chat, task, Agent Chat run); container smoke; a live deploy on at least one host. | me |

## Test port ledger

Fate of every old Postgres test (phase D). One subsection per area.

### Workspaces, checkouts, adoption, reconcile, publication, PR review

New file `workspace_port_tests.rs` (WP); additions to `checkout_lease_tests.rs` (CL); `exec_tests.rs` (EX) already covered the runtime paths. Old files deleted: `adoption_tests.rs`, `checkout_tests.rs`, `bot_workspace_tests.rs`, `reconcile_tests.rs`, `publication_tests.rs`, `pr_review_tests.rs`.

| Old test | Fate |
| --- | --- |
| adoption: `checkout_adoption_is_never_granted_by_policy` | covered: CL same name |
| adoption: `approved_adoption_takes_the_lease_and_runs_the_call_with_a_review_notice` | covered: CL same name |
| adoption: `changes_after_the_request_refuse_adoption_and_keep_the_lease_free` | covered: CL same name |
| adoption: `declined_adoption_changes_nothing_and_explains_why` | covered: CL same name |
| adoption: `a_lease_held_by_an_active_session_is_refused_without_an_adoption_request` | covered: CL same name |
| adoption: `an_idle_holders_clean_lease_no_longer_blocks_shell_and_is_reclaimed` | covered: CL same name |
| adoption: `an_idle_holders_dirty_checkout_is_taken_over_only_with_approval` | covered: CL same name |
| adoption: `an_idle_holders_dirty_checkout_does_not_block_shell_elsewhere_and_changes_to_it_are_flagged` | covered: CL same name |
| adoption: `taking_over_an_idle_holders_checkout_refuses_after_fingerprint_drift` | covered: CL same name |
| adoption: `an_idle_sessions_app_lease_keeps_its_rules` | covered: CL same name; ported the missing `repo_list` message assertion |
| adoption: `checkout_listings_show_whether_another_sessions_lease_holder_is_idle_or_active` | covered: CL same name; ported the missing message assertions (idle wording, own lease has no message, attach message) |
| adoption: `adopting_a_dirty_tree_keeps_its_head_and_says_where_it_stands` | ported: CL same name |
| adoption: `a_failed_base_fetch_refuses_the_call_and_leaves_the_lease_free` | covered: CL same name |
| adoption: `a_returning_session_continues_on_its_own_branch` | covered: CL same name |
| checkout: `agent_chat_clones_inspects_read_only_refuses_unknown_repos_and_branches_on_first_commit` | ported: WP same name (HTTP `…/checkouts` and `…/release-workspace`, audit `leases_released`) |
| checkout: `approval_for_a_checkout_write_binds_the_resolved_repository` | ported: WP same name |
| checkout: `workspace_checkouts_are_tenant_isolated_and_constrained` | ported: WP `workspace_checkouts_and_branches_are_constrained_and_seen_per_session` (SQL checks, branch FK/name, per-session branches). Dropped: tenant visibility (no tenancy) and the repo-format regex case (now `validate::checkout_repo`, unit-tested in `validate::tests`) |
| checkout: `repository_skill_invocation_resolves_its_checkout_when_several_are_cloned` | ported: WP same name |
| bot_workspace: `attaching_to_the_bot_workspace_needs_no_approval_but_waking_it_does` | ported: WP same name |
| bot_workspace: `provisioning_the_bot_workspace_needs_approval` | covered: EX `provisioning_needs_approval_while_attaching_to_the_bot_workspace_does_not`; the `provision` permission event is asserted in WP `a_deleted_bot_workspace_is_retired_and_its_replacement_needs_approval` |
| bot_workspace: `a_deleted_bot_workspace_is_retired_and_its_replacement_needs_approval` | ported: WP same name |
| bot_workspace: `bot_sessions_share_one_workspace_with_working_tree_leases_and_per_session_branches` | ported: WP same name (incl. `GET /api/v3/bots/{id}/workspace`, dirty-tree release keeps the lease, audit `leases_kept`). Dropped: other-tenant visibility; another bot's session binding is covered by EX `bot_workspaces_are_never_recorded_twice_and_sessions_bind_only_their_bots` |
| bot_workspace: `scheduler_admits_one_running_run_per_shared_workspace` | ported: WP `the_scheduler_admits_one_running_run_per_shared_workspace` (through `scheduler::claim` instead of `starkbot_next_run()`) |
| bot_workspace: `bot_workspaces_serve_only_their_creating_connection_and_are_never_reused` | ported: WP `a_bot_workspace_serves_only_runs_of_its_creating_connection`; tombstone/never-reused part covered by EX `bot_workspaces_are_never_recorded_twice_and_sessions_bind_only_their_bots`. Dropped: cross-tenant recording |
| reconcile: `unconfirmed_writes_and_edits_are_reconciled_and_the_run_continues` | covered: EX same name |
| reconcile: `a_reconciliation_interrupted_by_a_restart_resumes_its_read_back` | covered: EX same name |
| reconcile: `a_cancelled_runs_applied_write_is_settled_and_its_changes_are_adopted_as_usual` | covered: EX `a_cancelled_runs_applied_write_is_settled_and_its_changes_are_offered_for_takeover`; its HTTP `…/checkouts` `unreconciled` listing is asserted in WP `reconcile_settles_a_cancelled_runs_unresolved_edit_and_its_context` |
| reconcile: `a_cancelled_runs_unapplied_write_is_settled_and_the_clean_lease_is_taken` | covered: EX same name |
| reconcile: `reconcile_settles_a_cancelled_runs_unresolved_edit_and_its_context` | ported: WP same name (HTTP `/runs/{id}/reconcile`) |
| reconcile: `an_unresolved_remote_build_job_stays_unreconciled_and_blocking` | covered: EX same name; its message wording ("reconcile the named run" / "reconcile that run") is asserted in WP `a_remote_build_job_on_a_hibernated_workspace_is_not_settled_by_hibernation` |
| reconcile: `a_hibernated_workspace_settles_an_ended_runs_write_without_waking_or_reading_back` | covered: EX `a_hibernated_workspace_settles_an_ended_runs_write_as_remote_unknown_settled` |
| reconcile: `reconcile_settles_file_mutations_on_a_hibernated_workspace` | ported: WP same name |
| reconcile: `a_remote_build_job_on_a_hibernated_workspace_is_not_settled_by_hibernation` | ported: WP same name |
| publication: `publication_always_requests_exact_approval_and_denial_leaves_no_transition` | ported: WP same name (instance policy grants publish; approval still required) |
| publication: `publishing_the_shared_app_checkout_records_its_remote_without_touching_other_sessions` | ported: WP same name; the unchanged-project check became unchanged bot row; added: release refused (409) while the publication is unfinished |
| publication: `cancelled_publication_retains_recoverable_transition_without_poisoning_new_turns` | ported: WP `a_cancelled_publication_keeps_its_recoverable_transition_without_poisoning_new_turns` |
| pr_review: `reading_needs_no_approval_and_a_review_posts_exactly_what_was_approved` | ported: WP `reading_a_pull_request_needs_no_approval_and_a_review_posts_exactly_what_was_approved` |

Single-tenant authority for these routes (viewers and `read` keys refused on `release-workspace`/`reconcile`/approval resolve) is covered by `api_tests::viewers_read_agent_chat_but_cannot_act_and_keys_are_held_to_their_scope`; an approver demoted mid-flight by EX `exact_action_approvals_bind_a_digest_expire_and_record_denials`.

### Chat, boards, realtime, identity, schema and migrations

New files `collaboration_port_tests.rs` (CP), `realtime_port_tests.rs` (RP), `identity_port_tests.rs` (IP). Already in the tree: inline `collaboration::tests` (CO), `realtime::tests` (RT), `db::tests` (DB), `auth_tests.rs` (AU, which gained `Fixture::open`/`Fixture::restart` for a reboot on the same `DATA_DIR`). Old files deleted: `collaboration_tests.rs`, `realtime_tests.rs`, `project_identity_tests.rs`, `project_schema_tests.rs`, `migration_tests.rs`.

| Old test | Fate |
| --- | --- |
| collaboration: `commands_replay_lost_ack_before_cas_and_reject_changed_payload` | ported: CP `a_lost_acknowledgement_retry_returns_the_receipt_without_repeating_the_write` (note.update; one receipt, one revision, one event). chat.send receipts already in CO `chat_commands_receipts_conflicts_and_read_positions` |
| collaboration: `chat_authorship_reply_scope_tombstones_and_read_markers_are_durable` | ported: CP `read_cursors_are_private_and_replies_stay_in_their_channel` (cross-channel reply 404, concurrent read markers publish nothing and move no head, per-user cursors, thread survives a tombstone, revision keeps the original). Authorship/conflict draft covered by CO. Dropped: runtime-role RLS read of others' cursors (no RLS; cursors never reach events, asserted) |
| collaboration: `notes_always_keep_a_column_and_deleting_one_relocates_its_tasks` | ported: CP `concurrent_note_edits_and_moves_keep_independent_versions_and_typed_links` (null column 400, column delete relocates) |
| collaboration: `board_edit_and_move_cas_races_preserve_independent_versions_and_typed_links` | ported: CP same test (concurrent update/move races, content vs placement, typed links: session id = chat id 404, unknown message 404, both targets 400; a note through another board 404). Dropped: foreign-project links and cross-tenant composite FKs |
| collaboration: `project_channels_repeat_names_across_projects_and_keep_bounded_private_directories` | ported: CP `directories_page_every_channel_and_board_once_and_names_stay_unique` (channel and board paging, unknown ids 404). Cross-project name reuse dropped; single-tenant analogue: an ordinary channel may reuse the default's name, a duplicate ordinary name is 409 |
| collaboration: `project_channel_command_and_directory_events_rollback_together` | ported: CP `a_command_and_its_events_roll_back_together` (SQLite trigger injects the failure; no channel, event, receipt or audit row; the same command id then succeeds) |
| collaboration: `project_boards_use_path_scope_allow_many_boards_and_reject_foreign_typed_links` | covered/ported: many boards + paging in CP directories test; path scope (create targets the instance) in CO `boards_columns_notes_links_and_revision_conflicts`; note addressed via another board in CP. Dropped: `project_id` query/payload scope and foreign-project sessions (no projects) |
| collaboration: `provider_only_resolution_keeps_null_run_funding_and_revoked_persisted_binding_closed` | ported: CP `a_provider_only_run_keeps_its_funding_when_compute_is_connected_later` |
| (agent_tenant: session `task_id`) | ported: CP `a_session_started_from_a_task_is_linked_to_it` (unknown task 404, note link, `board.link_created`) |
| realtime: `realtime_positions_follow_commit_order_and_rollback_leaves_no_outbox_or_gap` | commit order and retention/resync covered by RT `outbox_positions_follow_commit_order_and_publish_hints` and `a_cursor_behind_retention_requires_a_resnapshot`; rollback ported: RP `a_rolled_back_event_leaves_no_position_gap_and_no_outbox_row`. Dropped: `pg_blocking_pids` lock waits (single writer) |
| realtime: `outbox_pending_scan_cannot_skip_an_earlier_created_transaction_that_commits_late` | dropped: with one writer, transactions cannot commit out of creation order; publish-once covered by RT `outbox_positions_follow_commit_order_and_publish_hints` |
| realtime: `redis_realtime_replays_final_missed_hint_dedupes_lost_ack_and_closes_revoked_actor` | missed hint covered by RT `sockets_replay_events_whose_hint_was_missed`; lost ack after reconnect ported: RP `a_lost_socket_acknowledgement_is_recovered_from_the_receipt_after_reconnecting`; revoked key closes: RP `sockets_need_the_exact_origin_and_a_header_credential_and_close_when_the_key_is_revoked`. Dropped: Redis pub/sub between hubs (Redis removed; one process) |
| realtime: `websocket_browser_origin_and_tenant_resource_authorization_are_real` | ported: RP same test as above (no/foreign Origin 403, `?key=` 401, key with foreign Origin 403, unknown channel `not_found`, instance stream). Single-tenant analogue of resource authorization: RP `a_viewer_socket_reads_events_but_a_write_command_closes_it`; downgrade/disable closes: RT `downgraded_and_revoked_users_are_disconnected` |
| realtime: `websocket_small_move_of_large_multibyte_note_acknowledges_and_retries_once` | ported: RP `a_lost_socket_acknowledgement_is_recovered_from_the_receipt_after_reconnecting` (45 000 × `é` body) |
| identity: `role_scope_intersection_and_bound_tenants_are_enforced_by_consumers` | ported: CP `viewers_and_read_keys_read_and_mark_read_but_never_write`; admin key cannot mint keys in IP `members_are_managed_only_by_current_browser_admins`. Dropped: foreign-project 403 |
| identity: `invitations_are_email_bound_one_use_and_last_admin_cannot_be_removed` | covered: AU `invitations_are_email_bound_single_use_and_case_insensitive`, `team_administration_protects_the_last_admin_and_listed_admins`, `api_key_scope_is_capped_by_role_and_revoked_on_downgrade` |
| identity: `removed_member_cannot_rejoin_with_an_invitation_issued_before_acceptance` | ported: IP `an_invitation_settled_at_admission_cannot_restore_a_user_disabled_later` (invited, admitted as listed admin, restarted unlisted, disabled, refused); replacement of an outstanding invitation in IP `members_are_managed_only_by_current_browser_admins` |
| identity: `browser_csrf_explicit_bad_bearer_logout_and_key_revocation_are_effective` | ported: IP `browser_writes_need_csrf_and_origin_and_an_explicit_bearer_never_falls_back_to_the_cookie`; sign-out covered by AU `admin_email_signs_in_as_admin_and_reaches_me` |
| identity: `rls_connection_reuse_resets_scope_and_composite_references_reject_cross_tenant_rows` | dropped: RLS and tenant FKs |
| identity: `simultaneous_admin_departures_cannot_remove_the_last_current_admin` | ported: IP `simultaneous_admin_departures_keep_one_enabled_admin` |
| identity: `startup_guard_accepts_restricted_runtime_and_rejects_admin_and_writable_definer_schema` | dropped: Postgres roles/grants |
| identity: `browser_creation_grants_real_admin_and_keys_never_expand_their_project` | dropped: no project creation; key/browser split covered by IP (keys never mint keys or manage members) and AU |
| identity: `creator_admin_can_invite_admins_and_removed_members_lose_request_authority` | ported: IP `members_are_managed_only_by_current_browser_admins` (keys never manage members, unknown role 400, demoted admin loses invite and an in-flight command, disabled → 401) |
| identity: `project_creation_rolls_back_membership_default_channel_and_activity_together` | dropped: no project creation; rollback-together covered by CP `a_command_and_its_events_roll_back_together` |
| identity: `device_keys_are_single_use_project_bound_and_recheck_membership_version` | single use covered by AU `device_login_mints_a_role_capped_key_after_browser_approval`; ported: IP `device_approval_is_browser_only_role_capped_and_dies_with_the_approvers_authority` |
| schema: `project_schema_has_no_parent_tenant_or_generated_container` | dropped: tenancy/RLS schema shape |
| schema: `default_channel_is_stable_and_does_not_preclude_ordinary_channels` | covered: DB `migrates_from_empty_in_wal_mode_with_foreign_keys` (seeded General); ported the ordinary-name part into CP directories test. Dropped: default channel follows the project name |
| schema: `persisted_run_funding_cannot_reference_another_project` | dropped: tenancy |
| migration: `migration_0007_…`, `migration_0008_…` (3 tests), `migration_0013_…` | dropped: Postgres migration history is not carried over. SQLite equivalent: migrate from empty and reopen (DB `migrates_from_empty_in_wal_mode_with_foreign_keys`) plus boot twice on the same `DATA_DIR` (IP `restarting_on_the_same_data_dir_keeps_data_credentials_and_keys`: sessions, keys, data, `keys.json`, futureauth tables and seeds survive; nothing re-applied) |

### Run loop, authority, plan/auto mode, skills, bot settings, evals

New files `run_port_tests.rs` (RN), `agent_chat_port_tests.rs` (AC), `instance_port_tests.rs` (IN); `api_tests.rs` helpers (`id`, `Exec::{api, ok, viewer, key, pause_for_approval}`) became `pub(crate)`. Already in the tree: `exec_tests.rs` (EX), `api_tests.rs` (API), `lease_tests.rs` (LE), `instance_tests.rs` (IT), `auth_tests.rs` (AU), inline `scheduler::tests` (SC), `worker::tests` (WK), `skills::tests` (SK). Old files deleted: `tests.rs`, `test_support.rs`, `scheduler_tests.rs`, `plan_mode_tests.rs`, `auto_mode_tests.rs`, `agent_tenant_tests.rs`, `skills_tests.rs`, `bot_settings_tests.rs`, `eval_run_tests.rs`. No port exposed a bug in the ported code.

| Old test | Fate |
| --- | --- |
| tests: `health_distinguishes_live_process_from_unavailable_database` | covered: AU `readiness_reports_only_missing_required_settings` |
| tests: `postgres_http_auth_isolation_queue_replay_and_release` | ported: AC `sessions_default_to_the_catalog_model_and_refuse_bad_or_pinned_bindings` (129-byte model 400; `repo`/`branch`/`workspace_id`/`bot_id` 422) and `the_workspace_is_released_only_without_an_active_run_and_replay_ends_with_the_run` (409 while queued/running/awaiting input, 200 after cancel, audit `workspace_released`, trace `limit`, SSE replay after a cursor ends with `run_end`). 401/403/one-active-run/other-bot 404 covered by API; revoked key 401 by AU `api_key_scope_is_capped_by_role_and_revoked_on_downgrade`. Dropped: foreign-project session (analogue: another bot's session 404 in API) |
| tests: `postgres_approval_denial_is_durable_and_bound_to_same_run` | ported: AC `approvals_hold_steering_deny_durably_and_expire_or_refuse_a_changed_binding` (steer 409 while an approval is pending, viewer resolve 403, denial requeues the same run, error tool result, journal completed, second resolve 409) |
| tests: `postgres_fencing_redaction_and_unknown_mutation_recovery` | ported: RN `streamed_secrets_are_redacted_even_when_split_across_deltas`, `a_completed_checkpoint_replays_without_dispatch_and_child_calls_journal_as_task_events`; started mutation without checkpoint → indeterminate and fence-token refusal covered by EX `dispatch_is_checkpointed_and_an_interrupted_mutation_without_one_pauses`, `fenced_runtime_writes_are_refused_after_the_lease_moves_on` |
| tests: `postgres_terminal_orphans_cannot_cross_into_new_run_journal` | ported: AC `ended_runs_settle_interrupted_calls_and_only_unknown_outcomes_block_follow_ups` |
| tests: `postgres_root_lease_serializes_workers_and_fences_recovery` | covered: LE `claim_fences_renews_expires_recovers_and_finishes` |
| tests: `postgres_expired_approval_records_denial_and_changed_binding_is_rejected` | ported: AC `approvals_hold_steering_deny_durably_and_expire_or_refuse_a_changed_binding` (binding a workspace after the request → 409 "no longer matches"; approved after expiry → `expired`, error result says so) |
| tests: `postgres_reconciliation_requires_real_terminal_exit_before_release`, `postgres_proven_no_launch_clears_fence_without_fabricating_exit` | ported: AC `reconciling_a_known_job_needs_a_proven_exit_or_no_launch_before_release` (both cases, against the Buildr simulator's job records) |
| tests: `postgres_shutdown_preserves_pending_known_job_for_same_call_recovery` | ported: RN `server_shutdown_keeps_a_polled_job_recoverable_and_records_no_cancellation` |
| tests: `postgres_approval_exposes_complete_content_and_refuses_credentials` | ported: AC `approvals_show_the_complete_call_and_credentials_never_become_approvable` |
| tests: `postgres_malformed_poll_keeps_known_job_recoverable` | ported: RN `a_malformed_job_poll_keeps_the_known_job_recoverable` |
| tests: `postgres_security_unclaimed_root_input_never_reaches_the_next_authorized_context` | ported: AC `an_unclaimed_turn_of_a_revoked_or_cancelled_contributor_never_reaches_the_next_context` (revocation = the contributor downgraded to viewer through the team API) |
| tests: `postgres_security_authorized_root_is_admitted_once_across_recovery_and_resume` | ported: AC `an_authorized_root_input_is_admitted_once_across_recovery_and_resume` |
| scheduler: `postgres_run_over_time_limit_releases_lease_to_another_projects_queued_run` | covered: LE `the_fair_queue_serves_the_least_recently_served_bot_first` (over-limit finish fails the run with the time-limit error and frees the lease; the other bot goes first) and SC `supervise_cancels_runs_at_their_time_limit_and_abandons_ones_that_ignore_it` |
| plan_mode: `todo_results_update_live_list_and_user_edits_respect_runs_and_revisions` | ported: AC `todo_lists_follow_tool_results_and_user_edits_respect_runs_and_revisions` |
| plan_mode: `plan_mode_offers_only_read_tools_and_refuses_mutations_without_approvals` | covered: WK `plan_mode_offers_only_read_tools` (tool lists, `plan_allows` for git/write) and EX `plan_mode_is_read_only_until_its_plan_is_approved` (refusal, nothing journaled) |
| plan_mode: `approved_plan_leaves_plan_mode_and_resumes_with_full_tools` | covered: EX `plan_mode_is_read_only_until_its_plan_is_approved` (7-day review, resumed tools, consumed, default-mode proposal refused) and API `sessions_runs_approvals_and_cancel_through_http` (approval over HTTP leaves plan mode and retitles); 30-minute window of other approvals by EX `exact_action_approvals_bind_a_digest_expire_and_record_denials` |
| plan_mode: `rejected_plan_returns_reviewer_note_and_stays_in_plan_mode` | covered: EX (note in the stored result) and API (denial in transcript and context, stays in plan mode); ported the rest: AC `plan_reviews_record_the_reviewers_note_which_is_bounded` (4001-char note 400, `…/plans` fields) |
| auto_mode: `auto_mode_runs_requested_permissions_as_the_enablers_standing_approval` | covered: EX same name; enabling over HTTP pins the caller in API; viewers refused by API `viewers_read_agent_chat_but_cannot_act_and_keys_are_held_to_their_scope` |
| agent_tenant: `fresh_funded_sessions_chat_without_reads_and_request_provisioning_approval` | ported: RN `a_conversation_needs_no_repository_reads_and_coding_waits_for_provisioning_approval` (agent loop against a loopback Responses stub) |
| agent_tenant: `member_turn_admission_does_not_deadlock_project_admin_revocation` | dropped: Postgres lock ordering. Single-tenant analogue: RN `turn_admission_and_member_disable_serialize_and_an_admitted_turn_loses_authority` (concurrent send and disable both finish; an admitted turn is unauthorized and the scheduler cancels it) |
| agent_tenant: `pending_inputs_are_idempotent_attributed_and_never_enter_the_active_transcript` | ported: AC `queued_inputs_are_idempotent_attributed_promoted_once_and_never_resurrected` |
| agent_tenant: `pending_inputs_with_revoked_contributors_never_dispatch_and_uncertainty_blocks_followups` | ported: AC `inputs_of_contributors_who_lost_authority_never_run_and_unresolved_effects_hold_the_queue` |
| agent_tenant: `effect_authorization_rechecks_actor_and_integration_but_allows_truthful_cleanup` | ported: RN `new_effects_recheck_the_initiator_and_connections_but_truthful_cleanup_is_still_recorded` (plus: a member downgraded mid-flight loses the run, and promotion does not restore it) |
| agent_tenant: `approval_consumption_requires_current_approver_and_original_actor_authority` | ported: RN `an_approval_is_consumed_only_while_its_approver_and_the_initiator_hold_authority` (approver resolves over HTTP, then is downgraded) |
| agent_tenant: `pending_turn_promotes_once_only_after_prior_terminal_and_recovers_same_run` | ported: AC `queued_inputs_are_idempotent_attributed_promoted_once_and_never_resurrected`; promotion basics also in LE `pending_inputs_are_promoted_then_claimed` |
| agent_tenant: `session_read_positions_are_monotonic_private_and_do_not_create_self_unread_activity` | ported: AC `read_positions_are_per_user_monotonic_bounded_by_the_head_and_publish_nothing`. Dropped: RLS on `session_reads` and the foreign-project 404 |
| agent_tenant: `project_drafts_need_no_connections_and_directories_isolate_many_sessions` | ported: AC `sessions_default_to_the_catalog_model_and_refuse_bad_or_pinned_bindings` (catalog default, explicit nulls, paging of sessions and read states); no provider connection → 503 in IN `the_model_catalog_is_secret_free_follows_live_connections_and_funds_nothing`. Dropped: per-project directories |
| agent_tenant: `model_changes_before_first_run_are_validated_and_never_rewrite_provider_context` | ported: AC `the_model_changes_only_before_the_first_run_and_refused_bindings_are_never_published` |
| agent_tenant: `model_catalog_is_project_readable_secret_free_and_not_a_funding_fallback` | ported: IN `the_model_catalog_is_secret_free_follows_live_connections_and_funds_nothing`. Dropped: another project's flags |
| agent_tenant: `selected_project_rejects_foreign_tasks_and_requested_policy_obeys_live_project_boundary` | task link: see the collaboration ledger (CP `a_session_started_from_a_task_is_linked_to_it`); requested-on/instance-off needs approval: EX `exact_action_approvals_bind_a_digest_expire_and_record_denials`; policy change with an active run 409: AC todo test (mode) and API. Dropped: foreign-project task |
| agent_tenant: `provider_only_runs_pin_exact_funding_and_revocation_cannot_select_replacements` | ported: RN `runs_pin_their_exact_funding_and_never_adopt_replacement_connections` (also CP `a_provider_only_run_keeps_its_funding_when_compute_is_connected_later`, IT `connections_are_verified_upstream_encrypted_pinned_per_run_and_budgeted`) |
| agent_tenant: `postgres_security_session_read_is_private_to_http_not_shared_replay_or_subscription` | ported analogue: AC read-positions test (a mark writes no realtime event, moves no head, leaves `updated_at`, other users' positions unchanged). Dropped: restricted-role replay reader (no roles) |
| skills: `skill_invocation_tokens_are_leading_or_standalone` | covered: SK same name |
| skills: `skills_library_is_owner_only_validated_and_browser_written` | covered: IT `account_skills_are_enabled_per_bot_and_active_only_for_enabled_non_viewers` (owner-only, bad name, duplicate, stale patch); ported the rest: IN `account_skills_are_browser_written_validated_and_owner_managed`. Dropped: RLS visibility |
| skills: `bot_skill_enablement_requires_owner_membership_and_admins_only_disable` | covered: IT (admin may only disable, others refused, demotion deactivates, prompt block); ported the rest: IN `a_bots_active_skills_follow_their_owners_authority` (view flags, `owner_name`, disable/re-enable, downgrade/promotion). Dropped: outsider project |
| skills: `bot_creator_downgraded_or_removed_by_another_admin_loses_skill_authority` | single-tenant analogue: IN `a_bots_active_skills_follow_their_owners_authority` and IT (viewers cannot enable). Dropped: RLS and SQL-function refusals |
| skills: `per_bot_active_skill_names_are_unique_on_enable_and_rename` | covered: IT (enable and rename conflicts, inactive names free); owner named in the conflict message: IN `a_bots_active_skills_follow_their_owners_authority` |
| skills: `run_skills_refuses_projects_other_than_the_tenant_transaction` | dropped: tenancy |
| skills: `skill_tool_lists_loads_and_fails_closed_when_disabled_or_escaping` | covered: IT (list, load, path escapes, unknown ops, inactive after demotion) |
| skills: `skill_invocations_are_parsed_validated_and_stored_on_user_messages` | ported: AC `skill_invocations_are_validated_and_recorded_on_turns_inputs_and_steering`; repository index and validation covered by IT |
| bot_settings: `bot_owner_and_admins_rename_and_recolor_the_bot` | covered: IT `bots_are_instance_wide_and_managed_by_admins_or_their_creator`. Dropped: RLS update policy and agent-project rename |
| eval_run: `eval_runs_are_written_by_their_credential_and_read_by_members` | ported: IN `eval_runs_are_written_by_their_credential_or_an_admin_and_read_by_everyone` |
| eval_run: `silent_running_runs_are_abandoned_and_refuse_late_updates` | ported: IN `silent_eval_runs_are_abandoned_after_ten_minutes_and_refuse_late_updates` |
| eval_run: `eval_runs_are_isolated_per_project` | dropped: tenancy/RLS. Analogue: another bot's path never reaches a run (IN, first eval test) |
| eval_run: `eval_run_results_are_limited_to_four_mebibytes` | covered: API `eval_runs_belong_to_a_bot_and_stale_runs_are_abandoned` (512 KiB accepted, PUT 413); ported: IN `eval_results_are_limited_to_four_mebibytes_by_the_api_and_the_table` (POST 413, table CHECK) |

### Recovery (upstream `eb01c54`)

New file `recovery_tests.rs` (RC), on the `Exec` fixture and `lib::routes`.

| Upstream test | Fate |
| --- | --- |
| recovery: `an_uncertain_pull_request_is_reissued_once_and_settles_in_the_run` | ported: RC same name |
| recovery: `a_pull_request_uncertain_twice_pauses_and_reconcile_reissues_it_and_resumes_the_run` | ported: RC same name (HTTP `…/runs/{run_id}/reconcile`, `…/sessions/{session_id}/unresolved` with a read key) |
| recovery: `a_holder_paused_on_unresolved_operations_is_listed_unreconciled_and_named_in_refusals` | ported: RC same name (`…/checkouts`, `repo_list`, `/api/v3/bots/{bot_id}/workspace`) |
| recovery: `a_member_resolves_an_unresolved_operation_and_the_paused_run_resumes` | ported: RC same name (viewer and read key 403; another bot's path 404) |
| recovery: `the_bots_owner_or_an_admin_force_releases_a_stuck_sessions_lease` | ported: RC same name (bot creator instead of owner; read key 403, unknown bot 404) |
| reconcile: `an_unresolved_remote_build_job_stays_unreconciled_and_blocking` (new wording) | covered: EX same name and WP `a_remote_build_job_on_a_hibernated_workspace_is_not_settled_by_hibernation` assert "use Resolve on its run", "Release lease", "not Buildr's" |
