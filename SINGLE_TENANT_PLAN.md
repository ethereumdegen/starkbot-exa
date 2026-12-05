# Single-tenant starkbot-exa on SQLite

Branch `single-tenant-sqlite`. Production (`main`, multi-tenant Postgres) is untouched until we switch.

## Decisions

| Area | Decision |
| --- | --- |
| Tenancy | One instance = one team. Everyone in the instance shares bots, Agent Chat sessions, chat channels and task boards. Roles are instance-wide: `admin`, `member`, `viewer` (same capabilities as today's project roles). No projects, no per-bot membership, no row-level security. |
| Sign-in | [futureauth](https://github.com/ethereumdegen/futureauth-sdk) email one-time codes (and magic links), with the SDK's SQLite backend storing users/sessions/codes in our database. Google OIDC is removed. |
| Who may join | Emails in `ADMIN_EMAILS` become admins on first sign-in. Everyone else needs an email-bound invitation from an admin, or an email domain listed in `ALLOWED_EMAIL_DOMAINS` (joins as member). Anyone else is refused after code verification and gets no session. |
| Database | One SQLite file, `${DATA_DIR}/starkbot.db`, WAL mode. One fresh schema; the Postgres migration history is not carried over. Fresh start: no import of existing Postgres data. |
| Secrets | `INTEGRATION_ENCRYPTION_KEY` and `SECRET_STORE_ENCRYPTION_KEY` are generated into `${DATA_DIR}/keys.json` (mode 0600) on first boot unless set in the environment; environment values win. |
| Realtime | Single process: the in-process broadcast plus database catch-up. Redis is removed; presence/typing are kept in memory. |
| Hosting | Hermes-style: everything durable lives in `/data`; the image is stateless and prebuilt (`ghcr.io/ethereumdegen/starkbot-exa`, amd64 + arm64); exactly one instance. Targets: Render (image + disk), DigitalOcean Droplet + volume (script), Fly.io (volume), Docker Compose. Optional Litestream replication to S3-compatible storage (DigitalOcean Spaces, R2, S3). DigitalOcean App Platform is unsupported (no volumes). |
| Backups | `starkbot-exa backup` and an admin download produce a consistent single-file snapshot (SQLite online backup); Litestream when configured; platform disk snapshots otherwise. |

## Required configuration

| Variable | Required | Purpose |
| --- | --- | --- |
| `PUBLIC_URL` | yes (Render: `RENDER_EXTERNAL_URL` fallback) | Exact external origin |
| `FUTUREAUTH_SECRET_KEY` | yes | futureauth project secret (`vx_sec_…`) used to deliver codes |
| `ADMIN_EMAILS` | yes | Comma-separated admin emails |
| `DATA_DIR` | no (default `/data` in the image, `./data` locally) | Database, keys, backups |
| `ALLOWED_EMAIL_DOMAINS` | no | Domains whose users may join as members without an invitation |
| `FUTUREAUTH_API_URL`, `FUTUREAUTH_PROJECT_NAME` | no | Defaults `https://future-auth.com`, `starkbot-exa` |
| `LITESTREAM_REPLICA_URL` + S3 credentials | no | Enables continuous replication |
| existing `STARKBOT_MAX_TURNS`, `STARKBOT_CONTEXT_BYTES`, `STARKBOT_MAX_RUN_SECS`, `BUILDR_BASE_URL`, provider base URLs | no | Unchanged |

## SQLite conventions (all code follows these)

- **Pools:** one writer pool with exactly 1 connection and a read-only read pool (`db::Db`). Every transaction that writes starts with `BEGIN IMMEDIATE` on the writer pool (`Db::write`), so writes are serialized and never fail with a lock upgrade (`SQLITE_BUSY`). Reads that must see a consistent snapshot use one read transaction (`Db::read`). PRAGMAs: `journal_mode=WAL`, `synchronous=NORMAL`, `foreign_keys=ON`, `busy_timeout=5000`. Migrations (`backend/migrations/0001_single_tenant.sql`) run at boot on the writer.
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
  - `POST /api/v3/auth/code` `{email}` send a code; `POST /api/v3/auth/code/verify` `{email, code}` → `{user, csrf_token}` + cookie
  - `POST /api/v3/auth/magic-link` `{email}`; `POST /api/v3/auth/magic-link/verify` `{token}` (the futureauth dashboard callback should point at a web route that posts the token here)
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

## Port status

Phase A (done): `db.rs`, `keys.rs`, `config.rs`, `auth.rs`, `team.rs` (members, invitations, keys; replaces `projects.rs`), `outbox.rs` (realtime event writes), `store.rs` (fully ported), `scheduler.rs` (claim, pending-input promotion, `renew`/`heartbeat`, `release`, `finish`, `supervise`), `health.rs` (live/ready/error normalization, moved out of `api.rs`), `validate.rs`, `model_catalog.rs`, `lib.rs`/`bin/web.rs` boot. Deleted: `identity.rs` (Google OIDC; replaced by `auth.rs`), `projects.rs` (replaced by `team.rs`), `bin/migrate.rs` (migrations run at boot), the Postgres migrations, the `redis` and `jsonwebtoken` dependencies.

Removed from the module tree, still on disk, for phase B (all still Postgres; none is compiled):

| Item | Notes for the port |
| --- | --- |
| `api.rs` | Agent Chat routes → `/api/v3/bots/{bot_id}/...`. `live`/`ready`/`normalize_error` now live in `health.rs`; delete the copies. Use `Principal::write/read`, `store::*` (already SQLite), drop `store::command_lock`. Restore `/api/v3/openapi.json` and `/docs` (removed with it). |
| `runtime.rs` | Uses `Fence { db, run_id, holder, token }` (no project), `store::*`, `outbox::emit`. |
| `worker.rs` | The run loop (`start`, `drive`, `run_tools`, `tools_for_run`, `plan_allows`, `propose_plan_definition`, instructions) split out of `scheduler.rs`. Replace its inline heartbeat with `scheduler::heartbeat`, its shutdown lease reset with `scheduler::release`; `lib::app` must call `worker::start` again. |
| `collaboration.rs` | Channels/boards are instance-wide; FTS5 search per conventions; `to_jsonb` → Rust; drop `lock_resource`. |
| `realtime.rs` | Use `outbox::{emit, head}` (do not re-implement them); publisher without Redis; in-memory presence/typing; streams per "Data model". `realtime::start` must be called from `lib::app` again. |
| `integrations.rs` | Instance-level `integrations`/`settings`; `execution_allowed` and month usage are now `store::execution_allowed`/`store::month_usage`. Keys are `Config::encryption_key` (always set). |
| `bots.rs` | Bots without projects/memberships; `Config::secrets_encryption_key` (always set); `validate::bot_color`. |
| `skills.rs` | Skill authority from `users.role`/`disabled_at`; `validate::skill_name`/`invoke_skill`. |
| `evals.rs`, `settle.rs` | `eval_runs.bot_id`; JSON predicates via `json_extract`. |
| `bin/admin-key.rs` | Excluded by `autobins = false` in `backend/Cargo.toml`; the Postgres role provisioning goes away; decide what (if anything) an admin CLI still needs, then add a `[[bin]]` entry. |
| `AppState` fields | `buildr`, `executor`, `realtime` hub, `wake`, `scheduler_done`, `config_errors` were dropped with their users; phase B re-adds what the ported modules need. |
| Tests | `tests.rs`, `test_support.rs` and every `*_tests.rs` except `auth_tests.rs` and `lease_tests.rs` (phase D). |
| Hosting | `Dockerfile` and `render.yaml` still build/run `migrate` and `admin-key` (phase E). |

futureauth: `backend/Cargo.toml` pins `git = "https://github.com/ethereumdegen/futureauth-sdk", rev = "7281772"` (TEMP: switch to crates.io 0.6.0 when published). Its tables (`"user"`, `session`, `verification`) are created by `FutureAuth::ensure_tables` at boot.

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
