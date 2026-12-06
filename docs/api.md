# API

Everything the web app, CLI, desktop shell and eval harness do goes through one JSON API under **`/api/v3`**. Paths carry no tenant segment: the instance is the team.

- **Contract:** `GET /api/v3/openapi.json` (OpenAPI 3.1) documents every mounted route, method and body; a test fails the build when a mounted route is undocumented or a documented one is not mounted. `GET /docs` is a short HTML page pointing at it. Both are public.
- **Errors:** `{"error": {"code", "message", ...}}` with the HTTP status. A rejected body, path or query (400/422 `invalid_request`) keeps the parser's detail in `message`, e.g. the missing or mistyped field and the expected type. Once the instance's monthly token budget is exhausted, sending, queueing, steering, resolving an approval, and reconciling or resolving a paused run return 403 `budget_exhausted`; a run that hits the budget mid-run ends `failed` (`budget_exhausted: …`), queued inputs are rejected (`session.input_rejected`, reason `budget_exhausted`), and its pending steering is consumed and rejected (run event `steering_rejected`, and `session.input_rejected` `{steering_ids, reason: "budget_exhausted"}`).
- **Body size:** 96 KiB per request (eval uploads up to 4 MiB).

## Authentication

Every route needs a signed-in principal except sign-in, device start/poll, health and the contract.

| Credential | How to send it | Notes |
| --- | --- | --- |
| Browser session | `starkbot_session` cookie | Unsafe methods also need `x-csrf-token` and, when `Origin` is sent, exactly the `PUBLIC_URL` origin. A missing or stale token is 403 `csrf_mismatch` (refetch it from `GET /api/v3/me`); a real authority refusal is 403 `forbidden`. Acts with your full role. |
| API key | `Authorization: Bearer sbe_…` | Scope `read`, `control` or `admin`, capped by your role. Browser-only routes return 403. |

The required role is the minimum instance role (`viewer` < `member` < `admin`). With an API key, member actions also need a `control` or `admin` key, and admin actions an `admin` key. See [security.md](security.md) for sign-in, keys and device login.

`GET /api/v3/me` returns `{user, credential: {kind, scope}, csrf_token}`: a quick way to check a key.

## Route groups

| Group | Routes | Notes |
| --- | --- | --- |
| Sign-in and browser sessions | `/api/v3/auth/code[/verify]`, `/auth/magic-link[/verify]`, `/auth/session`, `/auth/csrf`, `/auth/sessions[/{id}]`, `/auth/sessions/revoke-all`, `/auth/sign-out` | Public sign-in; the rest browser-only |
| You | `/api/v3/me` | |
| Device login | `/api/v3/device/start`, `/device/poll` (public), `/device/approve` (browser) | |
| Team | `/api/v3/members[/{user_id}]`, `/invitations[/{id}]`, `/keys[/{id}]` | Members list for everyone; changes admin, browser-only; keys are your own (admins see all) |
| Connections and settings | `/api/v3/integrations[/{id}]`, `/integrations/chatgpt/start`, `/integrations/chatgpt/complete`, `/models`, `/settings`, `/budget`, `/policy`, `/usage` | Read: viewer. Change: admin; creating, replacing and deleting connections (including connecting and disconnecting the ChatGPT plan) is admin, browser-only ([agent.md](agent.md#chatgpt-plan)) |
| Bots and Secrets Store | `/api/v3/bots[/{bot}]`, `/secrets[/{id}]`, `/bots/{bot}/secrets/grant` | Secrets and grants browser-only |
| Skills | `/api/v3/skills[/{id}]`, `/bots/{bot}/skills[/{skill_id}]`, `/bots/{bot}/sessions/{session}/skills` | Library and toggles browser-only |
| Agent Chat | `/api/v3/bots/{bot}/sessions/...`, `/bots/{bot}/runs/{run}/...`, `/bots/{bot}/approvals/{id}/resolve`, `/bots/{bot}/workspace` | Read: viewer. Act: member. Another bot's id gets 404. |
| Evals | `/api/v3/bots/{bot}/evals[/{id}]` | See [evals.md](evals.md#api) |
| Team chat and task boards | `POST /api/v3/commands`, `/channels[/{id}[/messages]]`, `/chat/search`, `/boards[/{id}]`, `/notes/{id}[/revisions]` | Every change is a command (below) |
| Realtime | `GET /api/v3/realtime` (WebSocket) | Below |
| Backup | `GET /api/v3/admin/backup[?include_keys=true]` | Admin with an admin credential; 507 `insufficient_storage` without free space for the database plus 10 %, 409 while another download runs; see [hosting.md](hosting.md#admin-download) |
| Storage | `GET /api/v3/admin/storage` | Admin with an admin credential: `database_bytes`, `wal_bytes`, `disk_free_bytes`, `disk_total_bytes`, `disk_low`, `replication_stale`, `replication {enabled, status, last_sync_at, lag_seconds}`, `retention` policy |

### Agent Chat

Under `/api/v3/bots/{bot}`:

- `sessions` (list, create), `sessions/read-state`, `sessions/{id}` (read, PATCH title/archived/model/policy/mode/auto_approve), `…/read`, `…/runs`, `…/messages` (read; POST to start a run), `…/inputs` (queue), `…/todo`, `…/plans`, `…/checkouts`, `…/diff?repo=`, `…/release-workspace`.
- `runs/{id}`, `…/trace`, `…/events` (server-sent events), `…/steer`, `…/cancel`, `…/reconcile`, `…/approvals`.
- `approvals/{id}/resolve` `{approved, note?}`.
- `workspace`: the bot's Buildr workspace, or `null`.

`POST …/messages` takes `{message, command_id?}` and answers 202 `{session_id, run_id}`. Retrying with the same `command_id` and input returns the same run; the same id with different input is 409. Lists page with `?after=` / `?limit=`; message history also returns `x-prev-cursor` / `x-next-cursor` headers. A full page of `…/runs` or `…/runs/{id}/approvals` carries `x-next-cursor` (the last item's id, the next `after`); `…/approvals?status=pending` lists only unresolved approvals.

`GET …/runs/{id}/events` streams the run's events as SSE (`id` = event id; resume with `Last-Event-ID` or `?after=`). It ends after a finished or awaiting-input run has been replayed, or when the credential stops holding. `…/trace?after=&limit=` (up to 1000) returns the same events as JSON.

### Commands

Team chat and task boards change only through `POST /api/v3/commands` `{id, operation, resource_id, payload}`. `channel.create` and `board.create` target the instance (`resource_id` = the nil UUID); `chat.*` target a channel; `board.update`, `column.*`, `note.*` and `link.create` target a board. The same `id` with the same request returns the stored receipt; the same `id` with a different request is 409. An edit against a stale version is 409 with `error.current` and `error.draft`.

## Realtime

`GET /api/v3/realtime` upgrades to one WebSocket per client for the whole instance (viewer or above). Browser sessions, and any client sending `Origin`, must send the exact `PUBLIC_URL` origin.

| Stream | `resource_id` | Carries |
| --- | --- | --- |
| `instance` | nil UUID | Members, channels, boards, connections, budget and policy changes, bot created/updated |
| `bot` | bot id | Session activity of that bot |
| `session` | session id | One session's changes |
| `channel` | channel id | New, edited and deleted messages (read positions stay private) |
| `board` | board id | Columns, notes, comments, links |

- **Client frames:** `subscribe {stream, resource_id, after}` (up to 16 subscriptions), `unsubscribe`, `command` (same as `POST /api/v3/commands`), and `presence` / `typing` / `drag` `{stream, resource_id, data}` (typing and drag need member).
- **Server frames:** `hello` (`{user_id, version: 3, presence_available, durable_transport: "sqlite", replay_retention_seconds}`), `subscribed`, `event` `{event: {id, stream, resource_id, position, kind, data, created_at}}`, `resync_required` `{stream, resource_id, position, replay_floor, snapshot_url}`, `presence`, `ephemeral`, `ack`, `error`.
- **Where to start:** a successful snapshot `GET` sends `x-stream-cursor`, the head of the stream it belongs to, read just before the snapshot: `/bots`, `/channels`, `/boards`, `/members`, `/integrations` (`instance`); `…/sessions`, `…/sessions/read-state`, `…/workspace` (`bot`); a session and its `runs`, `messages`, `inputs`, `todo`, `plans`, `unresolved`, `checkouts`, and a run's `approvals` and `trace` (`session`). Channel, board and note snapshots carry `cursor` in the body. Subscribe with `after` = that cursor; `after: "0"` replays the whole retained history.
- **Replay:** events are kept 7 days. A cursor older than that gets `resync_required`: fetch the snapshot URL, then subscribe from its cursor.
- **Presence and typing** are in memory with short TTLs; they are not history.
- **Revocation:** the credential is re-checked every 2 seconds; a revoked, expired, disabled or changed credential closes the socket with 1008.

## Health

| Route | Answers |
| --- | --- |
| `GET /health/live` (also `/api/v3/health/live`) | 200 `{"status":"ok"}` while the process serves requests |
| `GET /health/ready` (also `/api/v3/health/ready`) | 200 when required settings are present and the database answers reads and a write (`writer`: `ok`, `busy` or `error`); 503 `{ready: false, missing: [...]}` otherwise, or while draining. Always also reports the storage figures of `GET /api/v3/admin/storage` (without `retention`); `disk_low` and `replication_stale` never change the status |

Neither probes external credentials (futureauth, providers, Buildr): readiness is not proof that sign-in or inference works.
