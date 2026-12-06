# starkbot-exa — project-only architecture

> **Superseded:** describes the former multi-tenant Postgres design (projects, Google sign-in, Postgres/Redis). The current single-tenant SQLite design is in `README.md`, `docs/` and `SINGLE_TENANT_PLAN.md`.

## 1. Product and implementation status

Project is the only membership and authorization boundary, and every project is a bot's agent context: creating a bot (or `POST /api/v2/projects {name}`) creates exactly one project, and its creator is admin. There are no child projects and no repository is pinned to a project or session. No parent organization, imported-board container, owner role or compatibility route remains.

The project-only Rust backend, React application, CLI, native bridge and Spice adapter are implemented and exercised locally. The dedicated local database and Redis were explicitly reset by the user; this is a greenfield release, not an old-data conversion. Production rollout, genuine remote coding and paid capability acceptance are separate gates.

## 2. Navigation

The global primary sidebar contains:

1. Selected-bot pill → bot selection/creation page (`/bots`; `/projects` redirects there) and the bot overview (`/bots/:botId`, showing its shared workspace).
2. Agent Chat.
3. Tasks.
4. Chat.

The sidebar collapses to a thin labeled-icon rail and remembers its preference. Project settings/account/theme controls sit at the bottom rather than creating another tenancy selector. Each domain places its secondary sidebar immediately to the right: saved sessions, task boards or chat channels. Settings uses the same secondary-navigation structure for members, integrations, credentials and budget/policy.

Canonical routes:

- `/bots`, `/bots/:botId`
- `/projects/:projectId/agent/:sessionId?`
- `/projects/:projectId/tasks/:boardId?note=:noteId`
- `/projects/:projectId/chat/:channelId?` with message hashes
- `/projects/:projectId/settings/{members,integrations,keys,usage}`
- `/projects/:projectId/admin` for project-admin provider keys and remote compute.
- Global Google sign-in, device approval and verified invitation acceptance.

Resource IDs, selected-note query parameters and message hashes remain intact. Authoritative project detail controls route admission; stale account summaries must not bounce a just-created project back to selection. Project creation/invitation acceptance refreshes identity. Remembered selection/drafts are validated against the current account/server, not trusted as authorization.

## 3. Accounts and project RBAC

Human identity is a verified Google issuer/subject. Authorization-code OIDC retains state, PKCE, nonce, signature/audience/expiry validation and safe return paths. Verified email is used for invitation matching, not account merging or automatic enrollment.

Project roles:

| Role | Authority |
| --- | --- |
| Admin | Project administration plus normal collaboration and agent contribution |
| Member | Read, chat, task editing and agent contribution/control under project policy |
| Viewer | Read-only project resources |

Creating a project atomically creates its admin membership and same-name default channel. Admins issue verified-email-bound, expiring, one-use invitations and manage member roles. Last-active-admin protection serializes concurrent changes. Membership version increments and key revocation prevent stale authority or remove/rejoin revival.

Browser sessions are opaque hashed HttpOnly cookies with CSRF/origin protection. A browser account can select all of its active memberships. A project API key is bound to one project, human user, membership and version; `/me`, directory/detail, subscription and effect authorization respect that scope even if the user owns other projects. Keys cannot create accounts, tenants, memberships or credentials. Device approvals choose a project in an authenticated browser.

## 4. Project-only data and API

The fresh schema is `backend/migrations/0001_project_tenancy.sql`. There is one baseline installer, no incremental old-data mapping or fallback decryption. Project resources carry `project_id`; composite foreign keys prevent foreign-project children, funding and resource references.

Core groups:

- Global accounts, external identities, browser/OAuth sessions.
- Projects, memberships, invitations, scoped keys/device approvals.
- Project-owned integrations, policy/budget and usage.
- Channels/messages/replies/revisions and private per-user read positions.
- Sessions/runs/messages/tools/approvals, pending inputs and attributed steering.
- Boards/columns/notes, content/placement revisions, comments and typed links.
- Transactional command receipts, resource heads/events/outbox and execution journals.

Global API: `/api/v2/me`, `/api/v2/projects`. Project-scoped API: `/api/v2/projects/{project_id}/...`, including resources, members, invitations, keys, integrations, settings, usage and realtime. Project creation is browser-only and returns HTTP 201 with actual admin/default-channel metadata.

Tenancy comes from the path: session/board directories do not require a redundant query project ID, and creation payloads do not select another tenant. New typed links validate same-project resources. No organization routes, fields, environment aliases or owner-key API remain. OpenAPI is generated at `/api/v2/openapi.json`.

## 5. Database and realtime authority

Runtime uses a separate nonowner, non-superuser, non-BYPASSRLS role without schema CREATE or database/role creation. Startup rejects unsafe credentials. Transactions establish local actor/project settings; security-definer identity/discovery helpers use fixed search paths. Schema-owner credentials are not required by the web process.

Postgres is authoritative. Domain mutation, digest-bound command receipt, audit attribution and resource event/outbox commit together. Reusing a command UUID with another digest conflicts rather than executing again. Resource head locks establish commit-order positions; rollback leaves no committed gap.

One authenticated WebSocket per project multiplexes bounded resource subscriptions and commands. Redis carries fanout hints and ephemeral presence/typing; Postgres catch-up/replay recovers lost hints. Expired replay cursors require explicit resnapshot. Slow clients are bounded/disconnected rather than consuming unbounded memory. Private read positions never enter shared replay or advance shared heads.

Submission and membership mutation must not acquire exclusive project/member locks in reverse order. Run admission retains principal/funding locks without the obsolete exclusive project lock; the deterministic concurrent submission/revocation regression exercises both completion and post-revocation denial.

## 6. Domain behavior

### Agent Chat

Each project has many sessions. New saves immediately without keys, defaulting server-side to OpenAI / `gpt-6-luna`. Provider/model dropdowns use a curated documented project catalog, not freeform model text. Selection can change before any run or consumed provider context; afterward a new session is required. Credential-shaped binding data is rejected before storage, response or broadcast.

All five requested execution permissions default true; they remain requests, intersected with project policy, actor/key authority, exact funding, quotas and approvals. Restrictive internal defaults and explicit evaluation policies remain unchanged.

The project-admin dashboard has separate OpenAI and Anthropic password forms plus Buildr. Existing verified, encrypted, write-only integration APIs remain authoritative. Members cannot mutate credentials; native users receive browser guidance. `GET /models` is project-readable metadata with defaults, choices and active-connection flags, not secrets or entitlement proof. Missing provider keys are setup guidance, not a prerequisite for saving a session.

Shared sessions retain attributed inputs, pending next-turn queues, steering, exact-action approvals, cancellation and live tool evidence. One active root run per session; queued input enters executable context only at authorized first claim. Rejected instructions remain audit, not later model context. A disconnected viewer does not cancel work.

**Todo.** The agent-owned `todo` tool takes one op per call (`init`, `start`, `done`, `drop`, `block`, `unblock`, `rm`, `append`, `view`) over phases of tasks (`pending`, `in_progress`, `completed`, `abandoned`, `blocked` + blocker note). Ops are atomic; one task is active at a time. The agent's own copy is transcript-derived (`provider_data.todo` on results, carried through compaction); a once-per-run reminder fires if the agent stops with open tasks. The UI copy lives only in backend process memory (`AppState.todos`, `GET/PUT /sessions/{id}/todo` with a revision): a restart clears it by design, nothing is stored in SQL. User edits are refused during an active run and append a `<system-reminder>` message so the model sees them.

**Plan mode.** `sessions.mode` is `default` or `plan`, changeable only between runs. Plan-mode runs get read-only tools plus workspace create/wake, `repo_clone`, `todo`, `task`, `skill` and `propose_plan`; `RunRuntime::tool` independently refuses anything else. `propose_plan{title,body}` uses the exact-action approval path with `Permission::PlanApproval` (never policy-allowed) and a 7-day expiry. Approval switches the session to `default` (and titles an untitled session) in the resolving transaction; the resumed run gets the full tool set. Rejection carries the reviewer's note (`approvals.note`) back to the agent, which stays in plan mode. `GET /sessions/{id}/plans` lists proposals.

**Skills.** Accounts own skills (`account_skills`; owner-only RLS) and enable them per bot (`bot_skills`). A skill is active on a bot while enabled and its owner remains an active non-viewer member; bot admins can disable others' skills but not enable or edit them. Active names are unique per bot (409 names the other owner). Repository skills under `.starkbot/skills`, `.agents/skills` and `.claude/skills` (`<name>/SKILL.md`) are indexed through internal Buildr helper ops and treated as untrusted repository data; account skills win name clashes (`repo/<name>`). Active, non-hidden account skills are listed in the run instructions; the backend-owned `skill{op:list|load}` tool loads bodies on demand (also for read-only subagents), and repository bootstrap lists repo skills once per workspace. `/skill:<name>` in a message, queued input or steering is validated, stripped and stored as `invoke_skill`; the loop then loads that skill before the next model call.

### Tasks

Many boards per project. Canvas and Kanban are views of the same notes, not separate task databases. Single-text quick add preserves body/derived heading without forcing the editor open. The right-docked editor supports explicit draft save, metadata/checklists, assignments, comments, links and archiving.

Content and placement versions are separate. Stale writes preserve the local draft and require an explicit comparison/reapply choice. Placement is bounded; drag hints are temporary, only committed moves are durable. Keyboard editing/movement and narrow-screen editor behavior remain available.

### Chat

Many channels, with a stable same-name default channel created per project. Grouped author messages, replies, mentions, search, visible-message read tracking, pagination anchors, jump-to-latest, retries and memory-only account/server/project/channel drafts remain.

Normal human chat never starts a model or silently enters agent context. Task/session actions are explicit. Member changes and current authorization apply to HTTP, WebSockets and writes; a viewer cannot send or mutate by bypassing UI controls.

## 7. Remote execution and funding

The Rust agent follows OMP behavior/source as reference, not an OMP subprocess or wire-compatible extension/RPC host. Applicable notices remain in `agent/LICENSE-THIRD-PARTY`.

OpenAI/Anthropic perform inference externally. Buildr owns repository inspection, edits, shell, installs, builds/tests and previews. No model weights or customer development environment run on the small control plane, and there is no host/desktop execution fallback.

Connections are encrypted AES-256-GCM project values with versioned identity/AAD. Operator-controlled origins and real upstream checks precede storage. Each run pins exact provider/Buildr integration IDs/versions. Revocation cannot select replacement funding; intentionally absent Buildr remains absent for that turn. Provider-only runs omit remote tool definitions/bootstrap reads; connecting compute enables a new turn, not an in-flight funding upgrade.

Repository model (REPO_MODEL_PLAN.md): bot → one shared Buildr workspace (`bot_workspaces`, reused only by runs funded by the Buildr connection that created it; retired/replaced workspaces are tombstoned and never recorded again) → checkouts (`workspace_checkouts`). Every Agent Chat session attaches to its bot's workspace with `workspace_create`; repositories enter it only through journaled `repo_clone`, and the workspace's own `app` directory is a checkout without a remote until `publish_repository` publishes it (exact-action approval, durable journal, stable idempotency, verified remote SHA; the new remote is then recorded on the checkout). Mutating a checkout takes its working-tree lease; per-session branches `starkbot/<session-id>` keep sessions' commits apart. Guarded file edits require observed hashes; shell is explicitly broader. Durable remote jobs persist their identity/deadline and resume observation through restarts. Cancellation does not imply upstream process-kill. Unknown effects fence unsafe new work/release until truthful process-exit or positive no-launch evidence is observed. Never clear fences, invent exits, destructively re-clone or delete remote files as recovery.

Global root concurrency remains one durable run, with at most two model tasks and bounded read-only research subagents. Provider/Buildr billing and actual account entitlement remain visible project concerns.

## 8. CLI, desktop and evaluations

CLI uses project-scoped keys/profiles and `STARKBOT_PROJECT_ID` (a bot's agent-context project); old org flags/commands/aliases are removed. Create bots in the Google browser surface, then authenticate with a project key or browser-approved device login. Selecting another tenant requires its own authorized key. Profiles are atomic mode0600 and exact-origin-bound; origin overrides never silently forward credentials. Sessions are created without a repository (`session new` has no repo/branch/workspace options).

Tauri bundles the shared web UI and enforces an enumerated project HTTP/SSE/WebSocket allowlist. Native keys cannot mutate browser-only membership/invitation/credential endpoints or open an arbitrary local execution bridge. Packaging/signing/interactive desktop acceptance is independent of transport tests.

The user's `spice-framework` is pinned to `v0.3.0`. Evaluations use real project APIs and independently observed remote evidence. `collaboration --live` targets an already authorized isolated project, gated by exact `STARKBOT_EVAL_ISOLATED_PROJECT == STARKBOT_PROJECT_ID`; it retains its own fixtures and makes no model calls. Capability and remote-coding evaluations are JSON suites (`check`, `suite`; e.g. `evals/suites/chat-basics.json`) run against a bot's Agent Chat with Jev judges. Paid provision/build acceptance is separately explicit; no fabricated baseline or retry-until-pass.

## 9. Greenfield operation and deployment

The user authorized resetting the dedicated local app database and its Redis, including accounts, projects, chat, tasks, sessions and keys. No runs, integrations or remote workspace bindings existed at reset. Google/environment configuration remained. Users sign in and create projects again; old keys do not survive.

Fresh setup: install the one schema as owner, provision a restricted runtime role, build static assets and run the web process with genuine Google configuration, private Postgres/Redis and stable encryption key. Commands read process environment, not `.env` automatically. Register the exact `PUBLIC_URL/auth/google/callback`; localhost and 127.0.0.1 are distinct origins.

`/health/live` proves process liveness; readiness proves schema and required configuration presence, not authenticated external capacity. Render's Blueprint/image remained small-instance targets. (Superseded: the live Render service now builds from the Dockerfile and auto-deploys pushes to `main` after CI checks pass; see `docs/hosting.md`.) Builds run in CI/image stages. Existing production resources were not reset/deployed by this work; do not apply the fresh baseline to existing data expecting conversion. New paid infrastructure, remote jobs or production destruction require separate authorization.

## 10. Verification and remaining acceptance

Observed locally for this implementation:

- 73 deterministic workspace tests; 51 dependency-backed tests ignored there.
- 59 real-Postgres/Redis backend tests, including role/scoped-key boundaries, creator/admin/invite behavior, last-admin concurrency, current funding/revocation/recovery, realtime, private reads, model defaults and schema FKs/RLS.
- 2 native transport tests, shared TypeScript/Vite build and Rust binary build.
- Actual Chrome project creation/selection, creator admin, immediate drafts/default requests, task creation, canonical deep links, all three secondary sidebars, collapse and persisted preference.
- Two isolated browser identities joined via a real invitation and exchanged live project chat. Viewer downgrade denied writes while retaining reads. Foreign-project and same-user foreign-project key requests were denied.
- Actual CLI project-key login, 0600 profile, draft creation and real collaboration scenario passed with zero model calls.
- Protected-binding and submission/revocation regressions failed before fixes and passed after.
- Actual model/dashboard Chrome smoke confirmed OpenAI/Luna defaults, pre-run dropdown changes, separate password fields, nonadmin denial and upstream rejection of an invalid OpenAI credential without persistence; no genuine key authentication/inference was claimed.

Those browser identities were disposable fixtures, not genuine Google consent. Remaining acceptance: real deployed Google accounts, authenticated provider/Buildr coding and restart recovery, 35-attempt Spice thresholds, packaged desktop interaction, production rollout and measured authenticated small-instance capacity. No test/demo fallback substitutes for these prerequisites.

## Source map

- Backend: `backend/src/{auth,identity,projects,integrations,collaboration,realtime,api,store,runtime,scheduler,skills}.rs`.
- Fresh schema/fixtures: `backend/migrations/0001_project_tenancy.sql`, `backend/src/{test_support,project_identity_tests,project_schema_tests}.rs` and current consumer tests.
- Shared UI: `web/src/`, with navigation in `App.tsx`, shared project scope in `state.tsx`, and `Projects`, `Agent*` (transcript/tool renderers, todo, plan review, composer, side panel), `Boards`, `Chat`, `Settings`, `Skills`/`BotSkills` pages plus chat subcomponents.
- Clients: `cli/src`, `desktop/src`, `evals/src/{adapter,collaboration,main}.rs`.
- Agent/compute: `agent/src`, `buildr/src`, `core/src/lib.rs`.
- Operation: `README.md`, `.env.example`, `render.yaml`, `Dockerfile`, `.github/workflows/ci.yml`.
