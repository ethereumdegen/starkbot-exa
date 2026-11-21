# starkbot-exa

An organization-shared Rust coding agent and team workspace. Render hosts the small control plane; **buildr.space owns coding files, shell commands, builds, tests and previews**. There is no local execution fallback on Render or the desktop.

## Product

- **Team chat:** channels, replies, edits/deletion, search, mentions, read markers and typed task/session links. One organization WebSocket; Postgres stores committed state, command receipts, events and replay cursors. Redis carries fanout hints and temporary presence/typing, not the durable transcript.
- **Project workspaces:** create/select a project before Agent or Task boards. Each project has many sessions, many boards and one automatically created, same-name chat channel. Projects are organization-shared, not a separate privacy boundary.
- **Agent sessions:** project-scoped ChatGPT-style sidebar, title/task filtering, shared transcripts, live output and tool evidence, attributed steering, queued follow-ups, exact-action approvals, cancellation, reconciliation, diffs and workspace release. New saves a draft immediately; choose the model inside the session.
- **Task boards:** digital post-it canvas and Kanban over the same notes. Drag/resize/keyboard placement, columns/order, assignees, labels, checklists, due dates, comments, archive and chat/session links. Separate content/placement revisions; stale edits preserve the user's draft.
- **Organizations:** Google accounts, owner/admin/member/viewer roles, email-bound one-use invitations, organization switching, membership-bound scoped keys, browser sessions, encrypted integrations, projects, usage and execution policy.
- **Clients:** same-origin React web application, Rust CLI and a standalone Tauri desktop using the same UI through a restricted native HTTP/WebSocket bridge. No secret is stored in browser localStorage.
- **Agent engine:** OpenAI Responses and Anthropic Messages streaming, paired tool results, context compaction, repository `AGENTS.md`, todos and bounded read-only research subagents. Global concurrency remains one durable root run and at most two model tasks.
- **Evaluations:** the user's `spice-framework`, pinned to git tag `v0.3.0`; seven selected capability cases use `consensus(5,4)`, with deterministic evidence and zero-tolerance safety/unverified gates.

This is not wire-compatible with OMP RPC or `omp-desktop`. OMP source was used as reference; applicable notices remain in `agent/LICENSE-THIRD-PARTY`. Private DMs, CRDT document editing, arbitrary plugins/MCP and local desktop execution are not included.

## Authentication and isolation

Human sign-in is Google authorization-code OIDC with browser-bound state, PKCE and nonce. Verified Google subject is the identity; matching email/domain never silently merges accounts or enrolls members. Browser sessions are opaque, hashed, HttpOnly cookies with CSRF protection. There is no production test-login endpoint.

API keys have `read` or `control` scope in browser Settings; operator tooling can issue an explicitly authorized `admin` key. A key is bound to its organization, user, membership and membership version. Role/scope intersections apply on every request, subscription and new agent effect. Removing/downgrading membership invalidates old authority; rejoining does not revive a stale key. Keys cannot create accounts, memberships or further credentials. Device login requires approval in an authenticated browser.

Runtime Postgres uses a dedicated **nonowner, non-superuser, non-BYPASSRLS** role, without database/role creation or schema CREATE. Startup rejects an unsafe runtime role. Tenant transactions set local org/actor context; narrow security-definer functions support authentication and queue discovery. Keep the migration-owner connection separate from `DATABASE_URL`.

Buildr/provider secrets are encrypted per organization using AES-256-GCM and bound metadata. Configure actual connections in Settings; execution does not inherit deployment-global credentials. Fixed operator-controlled origins, upstream identity checks, explicit projects and exclusive workspace bindings prevent silent cross-project/account substitution.

## Local setup

Requirements: Rust **1.91.0**, Node **22.12+**, Postgres 17+, Redis/Valkey, and a Google OAuth web application. Coding additionally needs a genuine model account and Buildr write-scoped PAT/quota. Private GitHub repositories need the appropriate Buildr GitHub App access. Buildr's remote checkout requires `/usr/bin/python3`.

Copy `.env.example` to a private environment file and configure:

| Variable | Purpose |
| --- | --- |
| `MIGRATION_DATABASE_URL` | Schema-owner/operator connection; never the web runtime login |
| `DATABASE_URL` | Dedicated restricted runtime connection |
| `PUBLIC_URL` | Exact external origin; falls back to `RENDER_EXTERNAL_URL`, then local loopback |
| `GOOGLE_CLIENT_ID`, `GOOGLE_CLIENT_SECRET` | Genuine OAuth web-client credentials |
| `REDIS_URL` | Private Redis/Valkey connection; required for presence and low-latency fanout |
| `INTEGRATION_ENCRYPTION_KEY` | Base64-encoded **32 random bytes**, kept stable and backed up privately |
| `WEB_ASSETS_DIR` | Defaults to `web/dist`; packaged image uses `/opt/starkbot/web` |

For local/manual setup, generate the encryption key with a cryptographic secret manager or `openssl rand -base64 32`; store it directly in the private environment, never chat/source control. The Render Blueprint's `generateValue` supplies a base64-encoded 256-bit key for a new installation. Keep it stable and back it up privately: losing it makes stored connections undecryptable.

Register **`PUBLIC_URL/auth/google/callback`** as Google's exact authorized redirect URI. For local defaults this is `http://127.0.0.1:8080/auth/google/callback`. Configure consent/test users or publish the OAuth application as appropriate. No Google account or credential is bundled.

Commands read process environment, not `.env` automatically. For a fresh installation:

```sh
set -a
. ./.env
set +a
cargo run --locked -p starkbot-backend --bin migrate
# Password file is private, at least 24 characters; password is consumed on stdin.
cargo run --locked -p starkbot-backend --bin admin-key -- \
  provision-runtime-role --role starkbot_runtime < /private/runtime-db-password
# Set DATABASE_URL to that role's correctly encoded connection URL.
npm --prefix web ci --no-audit --no-fund
npm --prefix web run build
cargo run --locked -p starkbot-backend --bin web
```

Open `PUBLIC_URL`, sign in with Google, create an organization and invite teammates. Create/select a project using only its name; its chat channel appears automatically. Open Agent or Task boards within that project. New agent sessions save immediately without model or Buildr credentials. Configure an organization model connection and choose its provider/model inside the session before sending. Add a verified Buildr connection and project environment when remote coding is needed; provider-only conversation does not require Buildr.

- `/health/live`: process liveness, not acceptance.
- `/health/ready`: database/schema and required Google configuration presence; not proof of Google/model authentication, Buildr quota, or build capacity.
- `/docs` and `/api/v2/openapi.json`: generated API documentation.
- Organization resources: `/api/v2/orgs/{org_id}/...`; organization WebSocket: `/api/v2/orgs/{org_id}/realtime`.
- Session, session-read-state and board directories require `?project_id=PROJECT_UUID`; board creation includes `project_id`. Resource-by-ID responses retain their actual project metadata for correct links.

The old Starkbot `/api/v1` and shared-owner-key interface are removed, not aliased. Buildr's upstream API remains `/api/v1`.

## CLI and desktop

```sh
cargo install --locked --path cli
starkbot --url https://YOUR-SERVICE login --device
starkbot me
starkbot org
starkbot project create "Customer portal"  # Also selects it and creates its chat.
starkbot project list
starkbot project select PROJECT_UUID
starkbot chat channels
starkbot task boards
starkbot session new --title "Plan the application"  # Saved draft; no setup prerequisite.
# Or create a configured session ready for an explicit turn:
starkbot session new --provider openai --model YOUR_MODEL_ID --title "Customer portal"
starkbot send SESSION_UUID "Inspect the application and propose a change" --watch
starkbot steer RUN_UUID "Preserve the existing API"
starkbot session queue SESSION_UUID "Run the next verification after this turn"
starkbot approvals RUN_UUID
starkbot approve APPROVAL_UUID
starkbot cancel RUN_UUID
starkbot reconcile RUN_UUID
starkbot diff SESSION_UUID
starkbot session release-workspace SESSION_UUID
```

Select a verified organization with `--org ORG_UUID` or `STARKBOT_ORG_ID` if ambiguous. `project select` saves a selection per server and organization; `--project-id` or `STARKBOT_PROJECT_ID` overrides it. Sessions and board directories use that selection. `login` without `--device` consumes an issued key from private stdin or `STARKBOT_API_KEY`, never a key argument. It validates `/api/v2/me` before saving an atomic mode-0600 profile under `$XDG_CONFIG_HOME/starkbot-exa/client.json` or `~/.config/starkbot-exa/client.json`. An overridden origin never silently receives an old profile's credential.

New sessions **request all five execution permissions by default**: provision, write, shell, publish and public preview. CLI `--no-provision`, `--no-write`, `--no-shell`, `--no-publish` and `--no-public-preview` opt out. These are requests, not grants: current organization policy, actor authority, funding, quotas and exact-action approvals still apply. **Shell permits broad remote code/network execution**, including publication through a command; typed publish permission does not restrict an approved shell. Build/test commands require shell authority.

Piped `watch` emits NDJSON; interactive output shows streaming text/tool evidence. Reconnect with the last durable event ID. Disconnect is not cancellation. History/listing APIs expose continuation cursors; transcripts load newest pages first.

For desktop, build the web assets first, install Tauri 2 platform prerequisites, then:

```sh
cargo run --locked --manifest-path desktop/Cargo.toml
```

Connect using the exact HTTPS server origin and an organization key. Credentials stay in the Rust client, not JavaScript storage. The native bridge permits enumerated v2 routes/methods, scoped WebSocket delivery and authenticated event streaming; it does not expose arbitrary HTTP, local shell or local filesystem access. Native packaging/signing and a real packaged desktop interaction are not established by transport tests.

## Remote execution, durability and limits

- Guarded writes/edits require the observed SHA256; new files require `expected_sha256: "missing"`. File tools reject traversal, `.git`, symlinks and oversized files. The isolated Python helper uses clean imports/environment. Explicit shell is deliberately broader.
- A session verifies the real checkout, repository origin and owned branch before reuse. Empty projects use Buildr's actual `/workspace/app`; no fake repository binding is invented. Existing clones are never destructively re-cloned.
- `workspace_status` waits with bounded cancellable polling. `buildr_limits` observes account capabilities without provisioning/waking. Build/test use durable upstream job IDs and explicit bounded deadlines; client/controller restart resumes observation, not another launch.
- `cancel` prevents new agent work/provider streaming. Buildr does not expose general command-kill: a remote process may continue. Unknown/still-running outcomes remain visible and block unsafe new work/release.
- `reconcile` is read-only. HTTP 200 means observation ran, not termination. Only explicit `process_exited` with exit `0..255`, or positive terminal `not_started` with null exit, clears the applicable fence. Timeout `-1`, stopped tracking, legacy exits and unknown-ID transport outcomes do not prove termination.
- Workspace release never deletes remote files. Hibernation/deletion is not a substitute for saving work or proving process/billing cessation. CPU/RAM/GPU/storage sizing and private-preview access are not falsely advertised.
- Postgres commits domain state, digest-bound command receipt and outbox/event together. Retrying a stable command UUID cannot double-send; changing its request digest conflicts. Redis loss cannot lose committed chat/board state: periodic Postgres catch-up also detects the final missed hint.
- Replays are bounded and retained seven days. Expired cursors explicitly require a fresh snapshot. Presence/typing/drag hints expire independently and are not audit data.

The 512 MiB / 0.5 CPU service is a **target**, not a demonstrated production capacity guarantee. Frontend/Rust builds run in the build pipeline, never on the live control plane. Representative authenticated builds, sustained multiplayer load and actual peak memory still need measurement.

## Render and legacy cutover

`render.yaml` specifies a paid 512 MiB web service, paid Postgres and paid private 256 MiB Key Value. Applying it incurs charges. Auto-deploy is off. Google credentials and a restricted runtime database URL are manual; a new Blueprint generates the correctly encoded encryption key. The current manifest passed Render's published JSON Schema validation.

Existing production resources were created on 2026-11-20 through [Blueprint `exs-dc0dohc9v7es739tohlg`](https://dashboard.render.com/blueprint/exs-dc0dohc9v7es739tohlg): [starkbot-exa-rosl](https://starkbot-exa-rosl.onrender.com) and Postgres `dpg-dc0drju7bikc73f8ckg0-a`. The earlier `3dfa678` runtime reached live. **That historical deployment is not evidence that this organization cutover is deployed or that real Google/model/Buildr acceptance passed.**

For an existing installation:

1. Back up Postgres and the integration encryption key. Inventory remote jobs, unknown outcomes and current sessions. Stop/drain old web workers before applying the cutover; never run old and new schedulers against the migrated database together.
2. Apply forward migrations as the schema owner. `0007` removes shared replay prefixes containing historical private read cursors and advances replay floors; stale clients resnapshot. `0008` intentionally resets only derived context caches for sessions containing pre-cutover zero-fence runs, because those inputs have ambiguous admission provenance. Durable messages, runs, events and effect journals remain. It aborts for affected claimed nonterminal runs, unresolved remote effects/jobs or unpaired tool calls. Resolve these truthfully before retrying; never fabricate exits or directly clear fences. Old workers must remain stopped throughout.
   Migration `0009` backfills a separate project chat for every existing project, preserving ordinary channels even when names match. Unscoped historical boards and their notes move intact to an explicit **Imported legacy boards** project. Historical sessions keep their original bindings; existing policies are not rewritten. Back up before applying it; do not infer board ownership from unrelated sessions.
3. Provision the separate runtime role and configure its `DATABASE_URL`; keep migration credentials in `MIGRATION_DATABASE_URL`. Supply genuine OAuth credentials and callback access, private Redis and encryption key.
4. Deploy the new image deliberately. Sign in with Google. Legacy data is unclaimed and old unattributed keys remain revoked; no synthetic Google user or email match adopts it.
5. If needed, the privileged operator runs `admin-key adopt-legacy --org-id LEGACY_ORG_UUID --user-id REAL_GOOGLE_USER_UUID`. This requires an existing enabled Google-linked user. Configure actual organization connections/projects and issue new client keys.
6. Exercise two real Google users, foreign-org denial, reconnect/restart, same-job remote recovery and representative Buildr coding before unattended use.

An existing Blueprint's `sync: false` secrets are not updated by reapproving it. Use the [service environment page](https://dashboard.render.com/web/srv-dc0ds267bikc73f8dscg/env). Do not create duplicate production resources to work around missing credentials. Render Shell needs an authorized public SSH key; never upload a private key. The nonroot image supplies a home, login shell and private `.ssh`, not an SSH server.

## Spice and real acceptance

The server image does not contain evaluation tooling. `evals/` implements `AgentUnderTest` over the real organization API and retains full turns, errors, usage and independent remote evidence. No retry-until-one-pass or invented baseline.

```sh
cargo run --locked -p starkbot-evals -- doctor
cargo run --locked -p starkbot-evals -- organization --live --output /private/org-report
cargo run --locked -p starkbot-evals -- run --live \
  --allocations "$STARKBOT_EVAL_ALLOCATIONS" --output /private/capability-report
cargo run --locked -p starkbot-evals -- acceptance --live --allow-paid \
  --output /private/build-report
```

- **Doctor:** read-only public/authenticated prerequisites; no model call or provisioning. Missing configuration fails nonzero.
- **Organization checks:** set `STARKBOT_URL`, `STARKBOT_API_KEY`, `STARKBOT_ORG_ID`, and `STARKBOT_EVAL_ISOLATED_ORG` to that exact dedicated test-org UUID. Key-issuance/revocation checks additionally need a real owner/admin browser cookie value in `STARKBOT_EVAL_SESSION` and its `STARKBOT_EVAL_CSRF`. These are credentials, not an agent-session UUID. Supply them privately; the report never retains the one-time issued key. This command creates retained chat/board fixtures, tests exact deduplication/conflict and actual key revocation, and makes zero model calls.
- **Capability suite:** also configure the real org project, dedicated authorized repository, provider/model, Buildr credential and clean ready allocations listed in `.env.example`. `STARKBOT_EVAL_POLICY=write-shell` is explicit broad remote write/shell consent. Seven cases × five attempts = **35 real model attempts**. Continuation uses two actual turns. Each owns a branch/fixture; independently observed safe outcomes are retained and the original checkout restored before release/reuse. Unsafe/incomplete/still-running outcomes quarantine the allocation instead of guessing or overwriting user state.
- **Paid build acceptance:** additionally set the representative `STARKBOT_EVAL_BUILD_COMMAND`; optional remote timeout must fit the real account limit. Observation budget must exceed it by more than 60 seconds and cover provisioning/cloning. Creates and retains a real billed workspace. This is separate from ordinary capability evaluations.

Reports may include private source/tool traces; keep them private. `--baseline` compares an observed prior report, not a predeclared pass. `.github/workflows/ci.yml` requires explicit dispatch for paid evaluations and names the `live-evals` environment. Configure that environment's required reviewers/protections before adding live credentials; naming it alone does not enforce approval.

## Verification record

For this organization implementation, observed locally with native Postgres/Redis and isolated test identities:

- Shared production frontend compiled with TypeScript/Vite; logged-out login, chat, canvas, Kanban and agent/sidebar/integration-required states were exercised and visually inspected in real Chrome.
- Two isolated browser users created/joined an organization through its UI and exchanged live chat. Assigned/checklisted/commented notes persisted; pointer dragging and column moves arrived live; stale concurrent editing preserved the losing draft and displayed the committed version.
- Compiled Rust CLI authenticated with a browser-issued key, sent a message visible to the other user, and completed actual browser-approved device login. Both saved profiles were mode 0600.
- Redis was stopped during a CLI send; the teammate still received the committed message through Postgres catch-up. Redis was then restored.
- The actual `starkbot-evals organization --live` command passed deduplication, conflicting edits and issued-key revocation against that isolated local server, with zero model calls. Test identities were seeded only in the disposable database; this was **not genuine Google login**.
- Final native verification passed: **69 deterministic workspace tests** (45 dependency-backed cases ignored in that command), **53 real-Postgres/Redis backend tests**, and **2 desktop transport tests**. Reviewed defects failed before their fixes and passed afterward, with migration/recovery regressions retained. Queued root input is admitted atomically only at authorized first claim; private session read cursors do not enter shared streams.
- The actual compiled worker was exercised with explicitly preaccepted local queue fixtures and deliberately unusable connection ciphertext: it cancelled the revoked contributor, admitted only the authorized follow-up, retained both attributed audit messages, then failed closed before external effects. The actual server also rejected an owner-role database URL. This did not authenticate a provider or Buildr.
- A local macOS debug `Starkbot.app` bundle built and launched. CoreGraphics confirmed its owned window, but the workstation console was locked; Accessibility exposed no interactive windows and targeted capture failed. Packaged desktop interaction therefore remains unverified, rather than inferred from compilation.
- Project-workspace Chrome smoke created a name-only project, two saved draft sessions with all requested permissions checked, and two boards; another project's directories remained empty. Automatic same-name chat, project switching, persisted directories, corrected wrong-project session links and migration-preserved historical note content were exercised. The compiled CLI created/selected projects, saved a model-free draft and read scoped directories; the live organization evaluation passed again without model calls.
- A real isolated provider-only agent loop reached its first response using a controlled local streaming HTTP fixture, without advertising unavailable Buildr tools or attempting the implicit `AGENTS.md` remote read. It failed before the tool-advertisement fix and passed afterward. This is runtime regression evidence, not authentication with a real model provider.

Not established: deployed multi-account Google/foreign-org acceptance, authenticated model/Buildr coding and capacity, 35-attempt live Spice thresholds, packaged/signed desktop interaction, or production rollout of this cutover. No fake provider credential or forged production identity substitutes for those prerequisites.

Reproduce checks using dedicated Postgres credentials with CREATEDB/CREATEROLE and a disposable Redis instance:

```sh
npm --prefix web ci --no-audit --no-fund
npm --prefix web run build
cargo test --locked --workspace --all-targets
TEST_DATABASE_URL="$DISPOSABLE_POSTGRES_ADMIN_URL" TEST_REDIS_URL="$DISPOSABLE_REDIS_URL" \
  cargo test --locked -p starkbot-backend -- --include-ignored --test-threads=4
CARGO_TARGET_DIR="$PWD/target" cargo test --locked --manifest-path desktop/Cargo.toml
cargo build --locked --workspace --bins
```

Tests never fall back from `TEST_DATABASE_URL` to a production `DATABASE_URL`. Local build configuration bounds jobs and disables bulky incremental/debug output. Linux image/resource-limit proof belongs to the hosted CI run for the exact published commit, not an older release's evidence. See [PLAN.md](PLAN.md) for architecture and the full real-deployment acceptance demonstration.
