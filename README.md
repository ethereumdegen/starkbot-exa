# starkbot-exa

A project-shared Rust coding agent and team workspace. Render hosts the small control plane; **buildr.space owns coding files, shell commands, builds, tests and previews**. No local coding/execution fallback runs on Render or the desktop.

## Project workspaces

**Project is the only tenancy, membership and permission boundary.** There is no parent organization. A Google account can belong to multiple projects; the creator of a project automatically becomes its **admin**.

- **Primary sidebar:** selected-project pill, Agent Chat, Tasks and Chat. Click the project pill to create/select a project. Collapse the sidebar into a thin icon rail; the preference persists.
- **Secondary sidebar:** immediately to the right, listing the active domain's sessions, boards or channels. Project settings has its own section navigation.
- **Agent Chat:** shared, conversation-first sessions with a bottom-anchored text composer. Enter sends; Shift+Enter inserts a newline, and IME composition does not submit. **New session** lives only in the secondary sidebar; one **Search** matches session titles or linked task IDs. Header **Settings** contains model selection, execution permissions and workspace management. Approvals remain visible; run actions and remote evidence stay accessible without crowding the composer.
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

The project-tenancy baseline is `backend/migrations/0001_project_tenancy.sql`. Later changes use forward migrations, including `0002_session_publications.sql` and `0003_bots_secrets.sql`; run the migration binary against existing project-tenancy databases without resetting data. Earlier pre-project schema conversion remains unsupported. A past explicitly authorized local reset does not authorize any further local or production reset.

Requirements: Rust **1.91.0**, Node **22.12+**, Postgres 17+, Redis/Valkey and a Google OAuth web client. Inference needs a genuine model connection; remote coding additionally needs a genuine Buildr write-scoped PAT/quota. Private GitHub repositories need the appropriate Buildr GitHub App access. Remote checkout requires `/usr/bin/python3` on Buildr.

Copy `.env.example` into a private environment file:

| Variable | Purpose |
| --- | --- |
| `MIGRATION_DATABASE_URL` | Schema-owner/operator connection, never the web runtime login |
| `DATABASE_URL` | Restricted runtime connection |
| `PUBLIC_URL` | Exact external origin; otherwise Render origin, then local loopback |
| `GOOGLE_CLIENT_ID`, `GOOGLE_CLIENT_SECRET` | Genuine OAuth web-client credentials |
| `REDIS_URL` | Private Redis/Valkey for fanout and presence |
| `INTEGRATION_ENCRYPTION_KEY` | Base64-encoded **32 random bytes**, stable and privately backed up for project integrations |
| `SECRET_STORE_ENCRYPTION_KEY` | Separate base64-encoded **32 random bytes** for user Secrets Store values |
| `WEB_ASSETS_DIR` | Defaults to `web/dist`; packaged image uses `/opt/starkbot/web` |

Generate both encryption keys with a secret manager or `openssl rand -base64 32`. Never commit them or provider credentials. Losing/changing either key makes its existing ciphertext undecryptable. A new Render Blueprint generates correctly encoded values.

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

Sign in and create a bot with a name and color. Each bot owns one persistent Agent Chat and can create child projects. No model/Buildr credentials are needed to create bots, projects, chat, tasks or saved sessions. New sessions default to OpenAI / GPT-6 Luna. Connect an OpenAI API key in the agent project's **Admin dashboard** before inference, or choose another provider/model from the dropdown and connect its key. Buildr remains separate and is needed for remote coding. The encrypted Secrets Store requires an explicit bot grant and `SECRET_STORE_ENCRYPTION_KEY`.

- `/health/live`: process liveness, not acceptance.
- `/health/ready`: database/schema and required Google configuration presence; not authentication/quota/capacity proof.
- `/docs`, `/api/v2/openapi.json`: generated project API documentation.
- Global identity/project directory: `/api/v2/me`, `/api/v2/projects`.
- Project resources: `/api/v2/projects/{project_id}/...`.
- Project WebSocket: `/api/v2/projects/{project_id}/realtime`.

Tenancy comes from the project path, not a second body/query project selector. Buildr's upstream API remains `/api/v1`; Starkbot does not restore its former v1/shared-owner interface.

## Mobile interface

- Phones use a compact project header and **Menu** drawer instead of a persistent sidebar. Sessions, task boards and channels have separate drawers. Coarse-pointer screens up to 1000px keep the phone layout in landscape; desktop navigation remains collapsible.
- The shell and overlays follow the visual viewport and safe-area insets. Mobile inputs use 16px text to avoid focus zoom, important controls have touch-sized targets, and browser pinch zoom remains enabled.
- In Agent Chat, Team Chat and task capture, phone Enter inserts a newline; tap the explicit Send/Queue/Add button to submit. Desktop Enter-to-submit, Shift+Enter and IME protection remain.
- Tasks initially open in **Kanban** on phones. Swipe between columns, scroll long columns, or use **Move to column** without dragging. Changing a column in task details preserves an unsaved content draft. Explicit view choices survive viewport changes.
- **Canvas** remains available: pan over the board or task text; drag the dotted handle to move and the corner to resize. **Find task** reveals distant notes. Canceled gestures do not commit placement.
- **Review approval** opens a full-height, scrollable phone panel with exact action details, Approve/Deny and an explicit Close control. This does not broaden project authorization or provision compute automatically.

Verified in Chromium against isolated real Postgres/Redis: 320px/390px phone layouts, 844×390 touch landscape, reduced-height keyboard layouts, light/dark themes, project creation, provider selection, chat delivery/mentions/replies/channel drafts, offline retry, task capture/edit/move/pan/resize/cancellation, approval review and viewer restrictions. Physical iPhone Safari and Android keyboard behavior still need device verification.


## Models and provider API keys

- New sessions default server-side to `openai` / [`gpt-6-luna`](https://developers.openai.com/api/docs/models/gpt-6-luna), including CLI/API creation without an explicit pair.
- The **Provider** and **Model** dropdowns in session **Settings** use a curated, documented catalog from `GET /api/v2/projects/{project_id}/models`; there is no freeform model input. OpenAI choices include Luna, GPT-6.2 Sol and GPT-6.2 Astra; Anthropic choices include Claude Sonnet/Opus/Haiku 5.5. Availability still depends on the provider account. API/CLI callers may explicitly name another valid model.
- You can change selections until a run or consumed provider context exists. After that, create a new session to change model; previous runs never silently acquire a new model or funding.
- Project admins open **Admin dashboard** in the sidebar (`/projects/:projectId/admin`). OpenAI, Anthropic and Buildr cards ask only for the password-masked API key; provider labels are automatic. The server verifies keys upstream, encrypts them and never returns them. Successful saves clear the password field.
- Ordinary members can select models but cannot connect/revoke credentials; native users receive browser guidance. Catalog `configured` flags mean an active saved connection, not guaranteed model entitlement or a fresh upstream health check.
- Existing sessions/data are preserved by this update; no further reset is needed. Missing-key guidance links admins to setup and tells other members to ask an admin.


## Publish an empty project from Agent Chat

Ask the agent to create/build your app without a repository, then publish it to a **new** GitHub repository. The managed workflow never clones over your app:

1. `github_installations {}` discovers your connected destination accounts without a workspace. Choose the exact installation; the Buildr GitHub App needs **Repository creation: read/write** (`repository_creation:write`) and existing installations must accept the updated grant. Shell credentials or a personal GitHub token are not a fallback.
2. Provision with `workspace_create`, wait for `workspace_status`, and use `workspace_clone` to verify the empty `/workspace/app` directory (no actual clone). Develop, build and test with normal tools, under their existing write/shell authority.
3. Review `.gitignore`, then `publication_snapshot {}` returns the exact candidate filenames, executable modes, per-file hashes and snapshot SHA256. It uses Git's hierarchical ignore semantics, never initializes the source checkout, and refuses unsafe/symlinked or oversized manifests rather than approving an incomplete set.
4. `publish_repository` takes `installation_id`, `name`, optional `visibility` (defaults **private**), optional `description`, `commit_message`, and the returned `expected_snapshot`. It always requests exact-action approval covering Git preparation **and** repository creation/push. Review the exact source digest, destination and visibility in the approval card. Public publication must be explicitly requested; workspace provisioning is not publication consent. Denial leaves the empty project usable.
5. After approval the source is rechecked before preparation. The compound tool journals a controlled deterministic commit on `starkbot/<session-id>`, submits Buildr's publication API with a stable UUID `Idempotency-Key` and exact commit SHA, and observes the durable publication ID. It never force-pushes, resets history, reclones or deletes user work.
6. Only an authoritative repository ID/name/URL and exact verified remote SHA permit the atomic identity transition. The same session/workspace immediately supports ordinary edits and Git operations, including within that run. Subsequent turns authorize this session's published repository and owned branch from its succeeded receipt, not by retargeting the project. Provider/model, context/history, pinned funding, other sessions and project source defaults remain unchanged.

Known partial outcomes return the publication's honest `status`/`code` and continuation guidance. Accept missing App grants or resolve the reported access/ruleset issue, then repeat **exactly the same** `publish_repository` arguments to observe/resume the same operation. Ordinary source effects stay fenced while identity is changing. If the workspace hibernates, `workspace_wake` remains available under the normal provisioning authorization/approval; wait for `workspace_status` to report ready before resuming. An uncertain repository-creation response requires upstream reconciliation; a matching name never permits adoption or another create. Do not manually run `git init`, commit or push in an empty-project session, since the normal empty-binding guard intentionally still refuses unexpected `.git` metadata.

A rejected destination can be changed with a **new exact-action approval** only when Buildr reports all three: `status=failed`, `phase=preflight`, and explicit `repository_id=null`. This is authoritative no-create evidence, not merely a missing ID. Keep the same `expected_snapshot` and `commit_message`; Starkbot preserves the prepared commit/history and uses a new destination-bound operation key. Blocked grants and unknown create outcomes do not qualify for this exception.

The durable `session_publications` row is scoped to the session and its original Buildr connection/version. Existing local project data is upgraded forward, not reset. A session can publish its own source without silently changing the project's default repository.

## Chat behavior

Conversations group nearby messages by author with day/unread separators. Desktop Enter sends and Shift+Enter inserts a line break; phone Enter inserts a newline and the Send button submits. IME composition does not send. Type `@` for inline teammate selection. Text drafts stay in memory per server/account/project/channel, not browser storage, and do not survive a reload. Failed-send retries retain their command ID.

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
- A connected Buildr account is not a workspace binding. Fresh conversations do not automatically read repository files or provision compute. Remote coding requests use `workspace_create` through the existing authorization/approval flow; root `AGENTS.md` loads only after a durable workspace binding exists. Context tracking is scoped to that workspace and retained through compaction, so earlier unbound attempts cannot suppress instruction loading after approval.
- Guarded edits require the observed SHA256; new files require `expected_sha256: "missing"`. File tools reject traversal, `.git`, symlinks and oversized files. Explicit shell is deliberately broader.
- Verify actual checkout, repository origin and owned branch before reuse. Empty projects use Buildr's actual `/workspace/app`; never invent repository identity or destructively re-clone an existing checkout.
- File and identity helpers frame their structured results inside Buildr's combined terminal output. Login-shell diagnostics are not parsed as JSON; missing, malformed or duplicate result frames fail closed.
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

- **85 nonignored workspace tests passed**; **all 63 real-Postgres/Redis backend tests passed**, including next-turn publication authorization. Shared TypeScript/Vite production build and Rust binaries passed. The earlier **2 desktop transport tests passed**; desktop transport was unchanged and not rerun for publication.
- Actual Chrome created a name-only project and confirmed creator admin, immediate draft sessions/default permission requests, task creation, canonical task/session links, primary collapse persistence and domain secondary sidebars.
- An isolated second browser user joined by a real project invitation and received live chat. Admin changed that member to viewer; reads remained allowed, session creation was denied and the composer disappeared. A foreign project was denied; another project of the same human was also denied to its first project's key.
- Actual Rust CLI authenticated with an issued project key, saved a mode-0600 profile and created a project-scoped draft. `starkbot-evals collaboration --live` passed against the isolated real local server with zero model calls.
- The inline-model protected-credential regression and submission/revocation deadlock both failed before their fixes and passed afterward. Current fencing, revocation, private-marker and recovery regressions remain.
- Model/dashboard Chrome smoke confirmed default OpenAI/GPT-6 Luna without keys, dropdown changes saved before first run, distinct password fields, administrator-only controls and real upstream rejection of an invalid OpenAI credential without storage. It did not authenticate a genuine provider key or submit inference.
- Real empty-project publication acceptance used isolated local control planes with genuine model, Sprites and GitHub App credentials. Personal HTTP publication and browser-approved organization chat publication created private repositories with independently verified IDs, source bytes and remote SHAs. The same chat run edited and tested the published source; a later turn woke the same workspace, committed through ordinary Git tools and pushed after a separate exact-action approval. Both final worktrees were clean and `.git/config` contained no credentials.

Browser identities above were explicit disposable fixtures, not genuine Google consent. Not established: deployed multi-account Google acceptance, sustained authenticated model/Buildr capacity, 35-attempt live Spice thresholds, packaged/signed desktop interaction or Starkbot production rollout. The lightweight publication workflow above is real external-provider proof, not those broader capacity/hosting claims. OMP source was a reference, not a wire-compatible RPC/desktop dependency; notices remain in `agent/LICENSE-THIRD-PARTY`.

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
