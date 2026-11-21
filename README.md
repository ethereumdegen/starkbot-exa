# starkbot-exa

A project-shared Rust coding agent and team workspace. Render hosts the small control plane; **buildr.space owns coding files, shell commands, builds, tests and previews**. No local coding/execution fallback runs on Render or the desktop.

## Project workspaces

**Project is the only tenancy, membership and permission boundary.** There is no parent organization. A Google account can belong to multiple projects; the creator of a project automatically becomes its **admin**.

- **Primary sidebar:** selected-project pill, Agent Chat, Tasks and Chat. Click the project pill to create/select a project. Collapse the sidebar into a thin icon rail; the preference persists.
- **Secondary sidebar:** immediately to the right, listing the active domain's sessions, boards or channels. Project settings has its own section navigation.
- **Agent Chat:** many shared sessions per project, attributed inputs, queued follow-ups, live tool evidence, approvals, cancellation, reconciliation, diffs and workspace release. New saves immediately with OpenAI / GPT-6 Luna selected; optional provider/model dropdowns replace freeform IDs.
- **Tasks:** many boards per project, Canvas and Kanban over the same digital notes. Single-text quick add preserves the full body and derives a short heading. Open a task to edit in the right-docked sidebar; metadata, assignments, checklists, comments, links, placement and archiving remain available. Conflicting edits preserve the local draft and require an explicit revision choice.
- **Chat:** many channels per project, with a default channel automatically named after the project. Replies, mentions, edits/deletion, search, read markers, presence and explicit task/session links. Human chat does not invoke a model.
- **Clients:** one React/TypeScript web application shared with Tauri, plus a Rust CLI. Native HTTP/WebSocket access is narrowly allowlisted; no arbitrary local shell/filesystem bridge.

Canonical UI routes are `/projects` and `/projects/:projectId/{agent,tasks,chat,settings}`. Session, board, note and message links retain their resource IDs and query/hash context. No old organization routes or compatibility aliases remain.

### Project RBAC

| Capability | Admin | Member | Viewer |
| --- | --- | --- | --- |
| Read project chat, tasks and sessions | Yes | Yes | Yes |
| Chat, edit tasks and contribute/control agent work | Yes | Yes | No |
| Manage memberships, invitations, integrations and project policy/budget | Yes | No | No |

Admins invite teammates through **Settings → Members & invites**. Invitations are verified-email-bound, expiring and single-use; Google email/domain matching never silently joins an account. The server protects the last active admin, including concurrent changes.

Permissions also intersect the credential scope, current membership/version, project policy, exact funding, quotas and applicable approvals. Removing/downgrading a member invalidates stale key/run authority; rejoining does not revive it.

## Authentication and isolation

Google authorization-code OIDC uses browser-bound state, PKCE and nonce. The verified Google subject identifies an account. Browser sessions are opaque, hashed, HttpOnly cookies with CSRF protection. There is no production test-login endpoint.

API keys are bound to one project, user, membership and membership version. A project's key cannot list/control another project—even when its human owner belongs to both. Keys cannot create tenants, memberships or further credentials. Create projects/invitations/keys in an authenticated Google browser session; device login requires browser approval for the selected project.

Runtime Postgres uses a dedicated **nonowner, non-superuser, non-BYPASSRLS** role without database/role creation or schema CREATE. Startup rejects an unsafe runtime role. Transactions set local project/actor context; RLS and composite foreign keys enforce the same boundary as HTTP, streams and effects. Keep the schema-owner connection separate from `DATABASE_URL`.

Buildr/provider connections are project-owned AES-256-GCM encrypted values bound to their identity/version. Configure them in project Settings; execution does not inherit deployment-global keys. Each admitted run pins its exact funding, including intentionally absent Buildr. Revocation cannot silently select a replacement, and adding compute takes effect only on a new turn. Provider-only conversation advertises no unavailable remote tools or implicit repository bootstrap reads.

## Fresh setup

**Greenfield only.** The schema is one fresh `backend/migrations/0001_project_tenancy.sql`. Previous schema history, organizations and generated import containers are removed. There is no automatic upgrade/data-conversion path. The dedicated local app database and Redis were reset with explicit user approval; Google/environment configuration was retained. This does not authorize a production database reset.

Requirements: Rust **1.91.0**, Node **22.12+**, Postgres 17+, Redis/Valkey and a Google OAuth web client. Inference needs a genuine model connection; remote coding additionally needs a genuine Buildr write-scoped PAT/quota. Private GitHub repositories need the appropriate Buildr GitHub App access. Remote checkout requires `/usr/bin/python3` on Buildr.

Copy `.env.example` into a private environment file:

| Variable | Purpose |
| --- | --- |
| `MIGRATION_DATABASE_URL` | Schema-owner/operator connection, never the web runtime login |
| `DATABASE_URL` | Restricted runtime connection |
| `PUBLIC_URL` | Exact external origin; otherwise Render origin, then local loopback |
| `GOOGLE_CLIENT_ID`, `GOOGLE_CLIENT_SECRET` | Genuine OAuth web-client credentials |
| `REDIS_URL` | Private Redis/Valkey for fanout and presence |
| `INTEGRATION_ENCRYPTION_KEY` | Base64-encoded **32 random bytes**, stable and privately backed up |
| `WEB_ASSETS_DIR` | Defaults to `web/dist`; packaged image uses `/opt/starkbot/web` |

Generate the encryption key with a secret manager or `openssl rand -base64 32`. Never commit it or provider credentials. Losing/changing it makes existing connections undecryptable. A new Render Blueprint generates a correctly encoded key.

Register **`PUBLIC_URL/auth/google/callback`** as Google's exact redirect URI. For the running local app, use **`http://localhost:8080/auth/google/callback`** with `PUBLIC_URL=http://localhost:8080`. `localhost` and `127.0.0.1` are different origins; use the configured one consistently. Configure Google consent/test users appropriately.

Rust commands read process environment, not `.env` automatically. For a fresh database:

```sh
set -a
. ./.env
set +a
cargo run --locked -p starkbot-backend --bin migrate
# Private password file: at least 24 characters; password is read from stdin.
cargo run --locked -p starkbot-backend --bin admin-key -- \
  provision-runtime-role --role starkbot_runtime < /private/runtime-db-password
# DATABASE_URL must use that role's correctly encoded connection URL.
npm --prefix web ci --no-audit --no-fund
npm --prefix web run build
# The web process does not need the privileged owner credential.
unset MIGRATION_DATABASE_URL
cargo run --locked -p starkbot-backend --bin web
```

Sign in, create a project with only its name, and invite teammates. No model/Buildr credentials are needed to create projects, chat, tasks or saved sessions. New sessions default to OpenAI / GPT-6 Luna. Connect an OpenAI API key in that project's **Admin dashboard** before inference, or choose another provider/model from the dropdown and connect its key. Buildr remains separate and is needed for remote coding.

- `/health/live`: process liveness, not acceptance.
- `/health/ready`: database/schema and required Google configuration presence; not authentication/quota/capacity proof.
- `/docs`, `/api/v2/openapi.json`: generated project API documentation.
- Global identity/project directory: `/api/v2/me`, `/api/v2/projects`.
- Project resources: `/api/v2/projects/{project_id}/...`.
- Project WebSocket: `/api/v2/projects/{project_id}/realtime`.

Tenancy comes from the project path, not a second body/query project selector. Buildr's upstream API remains `/api/v1`; Starkbot does not restore its former v1/shared-owner interface.

## Models and provider API keys

- New sessions default server-side to `openai` / [`gpt-6-luna`](https://developers.openai.com/api/docs/models/gpt-6-luna), including CLI/API creation without an explicit pair.
- The **Provider** and **Model** dropdowns use a curated, documented catalog from `GET /api/v2/projects/{project_id}/models`; there is no freeform model input. OpenAI choices include Luna, GPT-6.2 Sol and GPT-6.2 Astra; Anthropic choices include Claude Sonnet/Opus/Haiku 5.5. Availability still depends on the provider account. API/CLI callers may explicitly name another valid model.
- You can change selections until a run or consumed provider context exists. After that, create a new session to change model; previous runs never silently acquire a new model or funding.
- Project admins open **Admin dashboard** in the sidebar (`/projects/:projectId/admin`). Separate OpenAI and Anthropic cards accept a display name and password-masked API key; Buildr has its own card. The server verifies keys upstream, encrypts them and never returns them. Successful saves clear the password field.
- Ordinary members can select models but cannot connect/revoke credentials; native users receive browser guidance. Catalog `configured` flags mean an active saved connection, not guaranteed model entitlement or a fresh upstream health check.
- Existing sessions/data are preserved by this update; no further reset is needed. Missing-key guidance links admins to setup and tells other members to ask an admin.


## Chat behavior

Conversations group nearby messages by author with day/unread separators. Enter sends, Shift+Enter inserts a line break, and IME composition does not send. Type `@` for inline teammate selection. Text drafts stay in memory per server/account/project/channel, not browser storage, and do not survive a reload. Failed-send retries retain their command ID.

Reading history preserves the viewport; **Jump to latest** resumes following. Read positions advance through visible messages, not the unseen tail; hidden tabs/dialogs do not mark messages read. Hover/focus actions preserve reply/edit/delete, task/session connections and explicit agent context. Search is project-wide with attributed results and exact-message jumps. Narrow screens use a channel drawer.

## CLI and desktop

Create the project and issue a key in the browser first. Project keys cannot create another project or membership.

```sh
cargo install --locked --path cli
starkbot --url https://YOUR-SERVICE login --device
starkbot me
starkbot project list
starkbot project select PROJECT_UUID
starkbot chat channels
starkbot task boards
starkbot session new --title "Plan the application"
# Or select a model at creation for an explicit later turn:
starkbot session new --provider openai --model YOUR_MODEL_ID
starkbot send SESSION_UUID "Inspect the application and propose a change" --watch
starkbot steer RUN_UUID "Preserve the existing API"
starkbot session queue SESSION_UUID "Run verification after this turn"
starkbot approvals RUN_UUID
starkbot approve APPROVAL_UUID
starkbot cancel RUN_UUID
starkbot reconcile RUN_UUID
starkbot diff SESSION_UUID
starkbot session release-workspace SESSION_UUID
```

`--project-id` or `STARKBOT_PROJECT_ID` selects the project authorized by the current key. To control another project, authenticate with its own key. `login` without `--device` reads a key from private stdin or `STARKBOT_API_KEY`, never a key argument. It validates `/api/v2/me` before saving an atomic mode-0600 profile under `$XDG_CONFIG_HOME/starkbot-exa/client.json` or `~/.config/starkbot-exa/client.json`. An overridden origin never receives an old profile's credential silently. Pre-reset keys/profiles require fresh login.

New sessions **request all five execution permissions by default**: provision, write, shell, publish and public preview. CLI `--no-provision`, `--no-write`, `--no-shell`, `--no-publish`, `--no-public-preview` opt out. Requests are not grants: current project policy, actor authority, funding, quotas and exact-action approvals still apply. Shell allows broad remote code/network execution, including publication through a command; typed publish permission does not constrain an approved shell.

Piped watch output is NDJSON; interactive output shows text/tool evidence. Reconnect with the last durable event ID. Disconnect is not cancellation. Directories/history are bounded and paginated.

For desktop, build the web assets, install Tauri 2 platform prerequisites, then:

```sh
cargo run --locked --manifest-path desktop/Cargo.toml
```

Connect to the exact server origin with a project key. Credentials stay in Rust, not JavaScript storage. Browser-only project/invitation/credential management remains browser-only. Native packaging/signing and packaged interaction are separate from transport-test success.

## Remote execution and durability

- OpenAI Responses and Anthropic Messages streaming, paired tool results, context compaction, repository `AGENTS.md`, todos and bounded read-only research subagents. Global concurrency remains one durable root run and at most two model tasks.
- Guarded edits require the observed SHA256; new files require `expected_sha256: "missing"`. File tools reject traversal, `.git`, symlinks and oversized files. Explicit shell is deliberately broader.
- Verify actual checkout, repository origin and owned branch before reuse. Empty projects use Buildr's actual `/workspace/app`; never invent repository identity or destructively re-clone an existing checkout.
- Build/test use durable upstream job IDs and bounded deadlines. Restarts resume observation rather than launching again. `buildr_limits` observes authenticated capabilities without provisioning/waking.
- Cancel prevents new agent work/provider streaming; Buildr does not expose general command-kill. A remote process may continue. Unknown/still-running outcomes remain visible and fence unsafe work/release.
- Reconcile is read-only; HTTP 200 is not termination proof. Only explicit real process-exit evidence, or positive terminal no-launch evidence, clears its applicable uncertainty. Timeout/stopped tracking/unknown IDs do not prove termination.
- Workspace release never deletes files. Hibernation/deletion does not prove saved work or stopped billing. Unsupported CPU/RAM/GPU/storage sizing and private-preview access are not advertised.
- Postgres commits domain state, digest-bound command receipts and events/outbox together. Stable command retries cannot double-send; changed request digests conflict. Redis is a fanout hint, not the durable transcript: Postgres catch-up recovers missed hints.
- Shared replay is bounded/retained seven days; expired cursors require resnapshot. Private read markers never enter shared streams. Ephemeral presence/typing is not audit history.

## Hosting

The Docker image can serve the static frontend with the Rust backend. Render's `render.yaml` describes a paid 512 MiB web service, paid Postgres and private 256 MiB Key Value; applying it incurs charges. Auto-deploy is off. Google credentials and a restricted runtime database URL are manual. Keep private database/Redis networking and a stable `PUBLIC_URL` with its exact Google callback.

The 512 MiB / 0.5 CPU service is a **target**, not a demonstrated authenticated production-capacity guarantee. Builds run in the build pipeline, never on the live control plane. Representative authenticated builds, sustained multiplayer load and peak memory still need measurement.

Previously provisioned resources: [Blueprint](https://dashboard.render.com/blueprint/exs-dc0dohc9v7es739tohlg), [service](https://starkbot-exa-rosl.onrender.com), Postgres `dpg-dc0drju7bikc73f8ckg0-a`. Their older deployment is not this project-only implementation. **Production has not been reset or deployed by this change.** A fresh database is required; never point this baseline at existing production data expecting conversion. Reapproving a Blueprint does not update existing `sync: false` secrets; use the [service environment page](https://dashboard.render.com/web/srv-dc0ds267bikc73f8dscg/env). Do not create duplicate paid resources to work around missing credentials.

## Spice and acceptance

`evals/` implements the user's `spice-framework`, pinned to `v0.3.0`, against the real project API. The production server image does not contain evaluation tooling.

```sh
cargo run --locked -p starkbot-evals -- doctor
cargo run --locked -p starkbot-evals -- collaboration --live --output /private/project-report
cargo run --locked -p starkbot-evals -- run --live \
  --allocations "$STARKBOT_EVAL_ALLOCATIONS" --output /private/capability-report
cargo run --locked -p starkbot-evals -- acceptance --live --allow-paid \
  --output /private/build-report
```

- Doctor is read-only; missing prerequisites fail nonzero without inference/provisioning.
- Collaboration uses `STARKBOT_URL`, `STARKBOT_API_KEY`, `STARKBOT_PROJECT_ID` and the exactly matching `STARKBOT_EVAL_ISOLATED_PROJECT`. Issuance/revocation also needs a genuine admin browser cookie in `STARKBOT_EVAL_SESSION` and its `STARKBOT_EVAL_CSRF`, supplied privately. It retains isolated channel/board fixtures, exercises dedupe/conflicts/key revocation, and makes zero model calls.
- Capability evaluations additionally require a real project model/Buildr connection, authorized test repository and clean ready allocations. `STARKBOT_EVAL_POLICY=write-shell` is explicit broad remote write/shell consent. Seven selected cases use `consensus(5,4)`: **35 real model attempts**, plus deterministic evidence and zero-tolerance safety/unverified gates. Continuation uses two turns. Safe attempts restore the original checkout before reuse; unsafe/unknown attempts quarantine allocations rather than guess.
- Separate paid build acceptance requires `STARKBOT_EVAL_BUILD_COMMAND`. Its remote deadline must fit the real account limit; observation must exceed it by more than 60 seconds. It creates/retains a billed workspace.

Reports may contain private source/tool traces. No retry-until-one-pass or invented baseline. `--baseline` compares a real observed report. Paid CI evaluations require explicit dispatch; configure required reviewers/protections on the `live-evals` environment before adding secrets.

## Verification

Observed for the project-only implementation:

- **73 workspace tests passed**, with 51 dependency-backed tests ignored in that invocation; **59 real-Postgres/Redis backend tests passed**; **2 desktop transport tests passed**. Shared TypeScript/Vite production build and Rust binaries passed.
- Actual Chrome created a name-only project and confirmed creator admin, immediate draft sessions/default permission requests, task creation, canonical task/session links, primary collapse persistence and domain secondary sidebars.
- An isolated second browser user joined by a real project invitation and received live chat. Admin changed that member to viewer; reads remained allowed, session creation was denied and the composer disappeared. A foreign project was denied; another project of the same human was also denied to its first project's key.
- Actual Rust CLI authenticated with an issued project key, saved a mode-0600 profile and created a project-scoped draft. `starkbot-evals collaboration --live` passed against the isolated real local server with zero model calls.
- The inline-model protected-credential regression and submission/revocation deadlock both failed before their fixes and passed afterward. Current fencing, revocation, private-marker and recovery regressions remain.
- Model/dashboard Chrome smoke confirmed default OpenAI/GPT-6 Luna without keys, dropdown changes saved before first run, distinct password fields, administrator-only controls and real upstream rejection of an invalid OpenAI credential without storage. It did not authenticate a genuine provider key or submit inference.

Browser identities above were explicit disposable fixtures, not genuine Google consent. Not established: deployed multi-account Google acceptance, real authenticated model/Buildr coding/capacity, 35-attempt live Spice thresholds, packaged/signed desktop interaction or production rollout. OMP source was a reference, not a wire-compatible RPC/desktop dependency; notices remain in `agent/LICENSE-THIRD-PARTY`.

Reproduce using a dedicated disposable Postgres admin connection with CREATEDB/CREATEROLE and dedicated Redis:

```sh
npm --prefix web ci --no-audit --no-fund
npm --prefix web run build
cargo test --locked --workspace --all-targets
TEST_DATABASE_URL="$DISPOSABLE_POSTGRES_ADMIN_URL" TEST_REDIS_URL="$DISPOSABLE_REDIS_URL" \
  cargo test --locked -p starkbot-backend -- --include-ignored --test-threads=4
CARGO_TARGET_DIR="$PWD/target" cargo test --locked --manifest-path desktop/Cargo.toml
cargo build --locked --workspace --bins
```

Tests never fall back from `TEST_DATABASE_URL` to a production URL. Linux image/resource-limit proof belongs to hosted CI for the exact published commit, not an earlier release. See [PLAN.md](PLAN.md) for the current architecture and remaining real-deployment acceptance.
