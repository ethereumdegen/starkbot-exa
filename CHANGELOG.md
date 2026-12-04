# Changelog

## Unreleased

### One persistent workspace per bot (repo model phase 2)

- A bot's Agent Chat sessions (agent-context projects without a repository) share one persistent Buildr workspace. The first `workspace_create` provisions it and records it in `bot_workspaces`; later sessions' `workspace_create` attaches with no new compute (waking a hibernated workspace under the same Provision authority) and returns its status and checkouts. The exact-action binding names the workspace attached (`target.bot_workspace`, `null` = create). A bot workspace is used only by runs funded by the Buildr connection that created it: after that connection is revoked or replaced, already-attached sessions see no binding and the next `workspace_create` attaches to or provisions the current one. A bot workspace Buildr reports deleted is retired and the call fails asking for a new `workspace_create`, so an attach approval never provisions.
- Checkouts belong to the workspace (`workspace_checkouts`), per-session branches to `checkout_branches`; every attached session sees every checkout and `repo_clone` of an existing one returns `already_cloned` without recording anything. Migration `0007` moves `session_checkouts` rows forward (the cloning session keeps the lease), then drops it; `sessions.workspace_id` uniqueness becomes a partial index over dedicated bindings (`sessions.bot_workspace` flag). A trigger admits a shared binding only to the agent context's own bot workspace and never with a session repository, and refuses a dedicated binding to a workspace any session shares or that ever was a bot workspace (`bot_workspace_history` tombstones).
- Working-tree lease: `write`, `edit`, `bash`, `build`, `test`, `serve` and `git commit`/`pull`/`push` on a checkout take its lease (compare-and-set in the fenced run transaction). Another session's lease transfers only when its tree is verified clean and it has no unresolved remote effects; otherwise the call is refused naming the holder. A free lease on a dirty tree is never taken. On acquiring, the tree switches to the session's branch or, without one, the checkout's default branch; a holder whose clean tree sits on the default or another session's branch (e.g. after an interrupted switch) is switched back, one moved elsewhere is refused. In a shared workspace `bash`/`build`/`test`/`serve` are refused while another session leases any other checkout, since shell reaches every directory. Read tools never take a lease. New helper operations `tree` (origin, branch, cleanliness) and `switch` (clean tree, existing branch only).
- `publish_repository` and `publication_snapshot` are refused in a shared bot workspace (publish from a dedicated workspace; checkout publication is phase 3).
- Release on a bot session detaches it and releases its leases on verified-clean trees only (checked only while none of its runs is active, and refused if a run started since); the bot workspace and its checkouts stay. Dedicated (legacy repository project / child project) workspaces are unchanged.
- Explicit per-workspace run guard: `starkbot_next_run()` skips runs whose shared workspace already has a running run, and claim/attach/lease re-check it under a workspace advisory lock.
- Each session bootstraps a checkout's `AGENTS.md` and skills once: after cloning it, or before its first call targeting one another session cloned.
- `GET /api/v2/projects/{id}/bot-workspace`; the bot page shows the workspace (status, checkouts, lease holders, attached sessions) and session settings show the attached workspace and each checkout's lease.

Verification: `cargo test --locked --workspace --all-targets` (agent 24 unit + 7 integration, Buildr 55); real-PostgreSQL backend suite 84 of 85 (only the Redis realtime test fails without `TEST_REDIS_URL`, as before); `cargo clippy` 36 warnings, identical to the baseline; `npm run build`. No live model, Buildr, GitHub or eval run was used.

### Existing repositories in Agent Chat (repo model phase 1: checkouts)

- Agent Chat sessions (empty agent-context projects) can now work on existing GitHub repositories: `github_repos {query?}` lists reachable repositories with per-installation errors, `repo_clone {repo}` clones one into the session's ready workspace (Write approval naming the repository), verifies its origin and reports `{dir, head}`, and `repo_list` shows the session's checkouts. Several repositories can share a workspace.
- `read`, `glob`, `grep`, `write`, `edit`, `bash`, `build`, `test`, `serve`, `git` and `skill` take an optional `repo` (`owner/name` or checkout dir). Repositories this session never cloned are refused; exact-action approvals bind the resolved repository/dir/branch.
- `git` gains read-only `log {limit≤50}` and `show {rev?}`. Read-only work never creates a branch; the first commit in a checkout creates `starkbot/<session-id>` and push only pushes that branch.
- New `session_checkouts` table (migration `0006`, tenant RLS) is the authority record, written only by a successful journaled `repo_clone` inside the cloning run's fenced transaction; interrupted clones stay indeterminate and are never repeated, and unrecorded repositories found in the workspace are not recloned. Releasing a workspace drops its checkout rows into the audit log.
- The agent loads each new checkout's `AGENTS.md` and repository skills once (kept through compaction, also when several are cloned in one batch); `skill list` results carry their checkout, every checkout's skills stay `/skill:`-invocable, and a load without `repo` uses the unique checkout defining the skill; the prompt describes the resolve → provision → clone → inspect workflow. `GET /sessions/{id}/checkouts`, `GET /sessions/{id}/diff?repo=`, and session settings list checkouts. Repository projects and `workspace_clone` are unchanged.
- Tests use a new loopback Buildr simulator (`starkbot_buildr::testing`, `testing` feature) backed by real local git checkouts and the real remote helper.

Verification: `cargo build --workspace --bins`, `cargo test --workspace --all-targets` (agent 24 unit + 7 integration, Buildr 50), real-PostgreSQL backend suite 79 of 80 (only the Redis realtime test fails, as before without `TEST_REDIS_URL`), `cargo clippy` with no new warnings, and `npm run build`. No live model, Buildr, GitHub or eval run was used.

### Todo list, plan mode and skills in Agent Chat

- Replace the whole-list `todo` tool with one-op-per-call phases (`init`, `start`, `done`, `drop`, `block`, `unblock`, `rm`, `append`, `view`), blocked/abandoned states, atomic ops and a once-per-run reminder when the agent stops with open tasks. Agent Chat shows a progress strip and a side panel that members can edit between runs. The UI copy lives in server memory only (`GET/PUT /sessions/{id}/todo`) and is cleared on restart; old-format lists are not read.
- Add plan mode (`sessions.mode`, header **Plan** toggle, `Alt+Shift+P`): read-only tools plus workspace provisioning, enforced again in the runtime. `propose_plan` goes through exact-action approval (`PlanApproval`, 7-day expiry) with a plan review card/panel; approval leaves plan mode and resumes with full tools, **Request changes** returns the note (`approvals.note`) to the agent. `GET /sessions/{id}/plans` lists proposals.
- Add account-owned skills enabled per bot (`account_skills`, `bot_skills`; `/skills` and `/bots/:botId/skills`). Owners enable, bot admins can disable, active names are unique per bot. Repository skills (`.starkbot|.agents|.claude/skills/<name>/SKILL.md`) are indexed through internal Buildr helper ops. Active skills are listed in run instructions and loaded on demand by the `skill` tool (also for subagents); `/skill:<name>` in messages, queued inputs or steering loads one explicitly, with composer autocomplete.
- Render tool calls with per-tool views paired with their results (todo, plan, skill, subagent with child activity, read/grep/glob/bash/edit/write) and keep raw JSON one click away. Split `Agent.tsx` into transcript, approvals, composer, settings and side-panel components; Boards and Agent Chat share `.side-panel` styles. Plans and skills render Markdown via `react-markdown` + `remark-gfm` without raw HTML.
- Evals: cases may set `mode: "plan"`; ships `evals/suites/primary-bot-plan-mode.json`.

Verification: 23 agent unit + 5 agent integration tests, 40 Buildr, and 66 of 67 real-PostgreSQL backend tests passed, including new plan-mode, todo and skills tests (the Redis realtime test fails identically before this change). `npm run build` passes. Chromium against a local server and throwaway database exercised the plan toggle, todo editing/409/restart wipe, plan request-changes and approve, every tool renderer, skills CRUD with a cross-owner 409, admin disable, `/skill:` autocomplete and stored invocation, and mobile dialogs; four UI bugs found there were fixed. No live model or Buildr compute was used, and the plan-mode eval suite has not run live.

### JSON eval suites with Jev judges, bot API keys

- Add `starkbot-evals check` and `starkbot-evals suite`: JSON-configured Spice suites against a bot's Agent Chat over its project API key. Cases set prompts, follow-up turns, consensus, permissions, approval handling and deterministic expectations; typed Jev (TypeSafe System One) questions (`noul`, `choice`, `score`) with per-question pass rules grade each attempt in one request. `results.json` records every attempt with its session link, trace summary and structured Jev answers for automated improvement loops. Ships `evals/suites/primary-bot.json`.
- Add an **API keys** page to every bot (`/bots/:botId/keys`): create, reveal once, list and revoke keys for the bot's agent project, with the bot ID and API base needed by scripts and evals.
- Restore the project router that the bot-first change dropped: project detail, members, invitations and API key endpoints returned 404, so key issuance, member management and invitations failed in the browser and for API clients.
- Deploy from CI: pushes to `main` push the smoke-tested image to DigitalOcean and roll the app to it; a `PRE_DEPLOY` job runs forward migrations from the same image first. Local Docker is no longer needed to ship.
- Give the publication test's `git commit` an explicit identity; CI runners have none, so `offline` had failed on every push since November 22.

Verification: 24 evals tests, including a real HTTP round trip through the jev client and a stub control API that checks approval denial, archiving and attempt recording, plus 11 real-PostgreSQL project identity tests covering the restored key and invitation routes. Live against production with the Primary bot: the seven shipped cases passed, a negative-control suite failed on both its Jev question and its assertion, and a `--case` run with `--baseline` reported no false regression. Chromium against a local server and throwaway database created a bot, issued a key on its API keys page, used it, and revoked it (the key then received 401).

### Authorization, recovery and collaboration correctness fixes

- Consume an email's entire outstanding invitation set when one is accepted, so a token issued before acceptance can no longer restore membership an administrator removed.
- Fence workspace-bound tool calls that share an assistant batch with `workspace_create`: the new workspace's root `AGENTS.md` now loads before any later call in that batch mutates the checkout, and the fenced calls keep paired, actionable results.
- Complete an interrupted publication `git init` when the durable journal owns the operation, instead of permanently refusing resume. Repositories holding real refs or commits are still never reinitialized, reset or retargeted.
- Reject an explicit null `column_id` on `note.move` rather than silently reporting the unchanged column as success; every note always belongs to a column. Remove the phantom "Unassigned" Kanban column and option that could never hold tasks.
- Send the destination column when deleting a board column, so deleting a column that holds tasks now relocates them as the confirmation promises instead of failing with HTTP 409.
- Retain failed and in-flight chat sends in memory per server/account/project/channel, so leaving Chat for Tasks or Agent Chat no longer discards a message that never reached the server; retry still delivers exactly one message.
- Prune expired OAuth attempts and device authorizations in bounded batches alongside realtime retention, so unauthenticated login/device starts cannot grow the database without limit.

Verification: 64 backend tests (real PostgreSQL), 39 Buildr, 12 agent and the remaining crate suites passed; the Redis-only realtime test was skipped because no local Redis was available. New regressions for stale-invitation reuse, column placement/deletion, batched workspace bootstrap and interrupted publication initialization each fail against the previous behavior. A real local server and Chromium exercised invitation replay after removal, Kanban column moves and nonempty column deletion, and retained offline sends across Tasks and Agent Chat navigation with a successful retry. No model inference or paid Buildr compute was used.

### Mobile interaction polish

- Replace the persistent phone navigation rail with a project header and modal Menu drawer; keep full-width content, domain drawers, focus restoration, desktop collapse preferences and project RBAC.
- Centralize visual-viewport height/offset tracking without resizing around pinch zoom. Add safe-area layout, 16px mobile fields, touch-sized actions and phone-landscape layouts.
- Make phone Enter insert a newline in chat, agent messages and task capture; keep explicit submit controls, desktop shortcuts, drafts and IME guards. Fit conversation composers, dialogs and action menus into short viewports.
- Default phone task boards to Kanban with column swiping, independent column scrolling and non-drag moves. Add dedicated canvas move handles, cancellation-safe pointer cleanup, measured viewport discovery and Find task. Fit the task editor to the visible viewport and preserve content drafts during column moves.
- Give phone approval review its own full-height scrollable panel, retaining exact action/binding details, error visibility, authorization and Approve/Deny controls.

Verification: TypeScript/Vite production build passed. Real-backend Chromium smoke covered 320px/390px phones, 844×390 coarse-pointer landscape, 360px-height composition, light/dark themes, project creation, provider selection, chat send/mention/reply/channel drafts, offline retry with one durable message, saved task edits/column moves, native touch pan/drag/resize/cancellation, approval focus/controls and viewer restrictions. Desktop navigation and Enter-to-send were also exercised. No model inference or paid compute was used; physical iOS/Android devices were not tested.

### Empty-project publication from Agent Chat

- Add read-only installation discovery and exact Git-ignore-aware source snapshots, plus an explicitly approved compound `publish_repository` tool. Shell/write/publish are a compound authority boundary; provisioning consent never authorizes repository publication.
- Journal preparation and stable upstream idempotency, fence ordinary source operations during partial publication, and support safe continuation with exact original arguments and actionable missing-App-grant/reconciliation states.
- Adopt only authoritative verified repository identity/SHA, atomically refresh only the publishing session's repository and owned branch, and read durable bindings for subsequent tools without replacing workspace, model, history or funding. Authorize later turns from that session's succeeded publication receipt without changing project source defaults or allowing arbitrary repository/branch retargeting.
- Add forward publication-state migration and show full source/workspace/branch bindings alongside exact destination arguments in the existing approval UI; no schema reset or conversation redesign.
- Frame helper results inside Buildr's combined terminal stream rather than parsing login-shell diagnostics as JSON. Keep workspace wake available during a partial publication, without bypassing provisioning approval or relaxing source-effect fences.

Verification: 85 nonignored workspace tests and all 63 backend PostgreSQL/Redis tests passed; Rust binaries and the web production bundle built. The retained noisy-terminal consumer regression failed before and passed after the framing fix. Real Sprites/API acceptance created, tested and committed an empty-workspace project, published a new private personal repository, preserved local source and proved both admission and completed-operation idempotency. After the owners accepted the App's creation grant, genuine model-backed chat published a new private organization repository through browser-approved exact-action consent. Independent GitHub reads verified both repository IDs, privacy, source bytes and exact published commits. The same successful chat run then used ordinary read/edit, passed a Python assertion and obtained Git status without replacing its session, workspace, model, provider or funding.

Follow-up verification: the next-turn regression failed with HTTP 409 before the receipt-authorization fix and passed with HTTP 202 afterward; wrong repository, session, branch and unfinished receipts remain rejected. A real later model-backed turn woke the same published workspace, committed the tested edit through ordinary Git tools, requested separate push approval and successfully pushed. Independent GitHub reads verified the new commit, its original publication parent and exact changed bytes. Both final source trees were clean and Git configurations were credential-free. The updated local server was restarted without resetting user data.

### Agent sessions: workspace bootstrap and conversation-first UI

- Defer automatic root `AGENTS.md` reads until a durable workspace is bound. Connecting Buildr no longer makes a fresh conversation attempt an unbound repository read; coding still requests provisioning through the existing exact-action approval path.
- Scope repository-context markers to the workspace and preserve them through compaction. Earlier unbound attempts and unrelated conversation summaries cannot suppress instruction loading after provisioning or a new binding.
- Move model selection, requested permissions, workspace management and usage guidance into header Settings. Keep the transcript central, anchor a mostly-text composer at the bottom, and tuck advanced run actions/evidence away without hiding pending approvals.
- Submit on Enter, insert a newline on Shift+Enter, protect IME composition and duplicate sends, and retain failed drafts. Keep New session only in the secondary sidebar; combine title and linked-task-ID filtering into one Search.

Verification: the fresh funded-session regression failed before and passed after the fix. Twelve agent tests and 60 backend tests, including real Postgres/Redis coverage, passed. A standalone scripted-provider consumer exercised conversation without compute, provisioning approval, and resumed instruction loading after binding. TypeScript/Vite and the local backend built; the local server was restarted. Chrome against the real local server with an isolated identity exercised saved model settings, keyboard/IME input, missing-key rejection with draft retention, combined search, long-history scrolling, mobile/light/dark layouts and viewer restrictions. No genuine model inference or paid Buildr provisioning was performed.

### Luna defaults, model dropdowns and provider dashboard

- Default new sessions to OpenAI / `gpt-6-luna` without a credential or model-typing prerequisite. Replace freeform UI model identifiers with provider/model dropdowns from one curated backend catalog.
- Permit selection changes before any run/consumed provider context, while retaining protected-binding checks and immutable started-session context/funding.
- Add a visible project-admin dashboard with separate OpenAI and Anthropic API-key password forms, connected metadata and preserved Buildr setup. Keep real upstream verification, encryption, write-only responses and role checks.
- Simplify provider setup to API-key-only forms with automatic provider labels; no display name is required. Browser smoke confirmed key-only submission reaches real upstream verification without a name field.
- Add the read-only project model catalog to the native transport allowlist; preserve existing data and configuration without another reset.

Verification: 73 workspace tests, 59 real-Postgres/Redis tests, 2 native tests and both UI/Rust builds passed. Real Chrome exercised defaults, saved dropdown changes, password controls and admin/member boundaries. An invalid OpenAI credential was rejected by actual upstream verification and not stored. Genuine provider authentication/inference remains unverified; no paid calls or CI wait were required.

### Quick-add tasks and sidebar editing

- Replace task-title prompts and automatic editor opening with single-text quick add on Canvas and Kanban. Preserve the full task body, derive a short heading, retain failed drafts and return focus for repeated capture.
- Replace the centered task modal with a right-docked, nonmodal desktop sidebar. Show title/description first and collapse metadata and linked-context controls until needed.
- Preserve task fields, comments, placement, archiving, project/session links, viewer restrictions and draft-preserving conflict resolution. Use a full-width, focus-contained editor on narrow screens.

Verification: TypeScript/Vite production build passed. Chrome with disposable HTTP/WebSocket fixtures exercised single/multiline creation without editor opening, column quick add, failure/empty-input handling, repeated-capture focus, right-docked editing, metadata/checklists, comments, concurrent-edit reapply, read-only permissions and responsive keyboard dismissal. Light/dark layouts were visually inspected. Real-backend and packaged-native acceptance were not rerun for this UI-only change.

### Project-only workspaces and RBAC

- Replace organizations with projects as the sole membership, security and execution-policy boundary. Project creators become admins; admin/member/viewer roles, verified-email invitations and last-admin protection are project-scoped.
- Add the collapsible primary sidebar with selected-project, Agent Chat, Tasks and Chat pills. Project selection/creation opens from the project pill; each domain's secondary sidebar sits immediately to its right.
- Atomically create name-only projects, creator membership and same-name default chat. Preserve immediate saved sessions, many boards/channels/sessions, inline model selection and all-on requested permissions without bypassing current project policy.
- Replace all API, CLI, native and Spice scope contracts with project-only paths/keys. Keys cannot create tenants/memberships or access another project of the same user. Keep model/Buildr funding pinned per run, including intentionally absent compute.
- Replace incremental schema history and imported containers with one clean project-only baseline. The user explicitly authorized the local database/Redis reset; Google/environment configuration remains. This is greenfield-only, not an automatic production upgrade.
- Reject protected credential data during inline model setup. Remove the obsolete exclusive project lock that could deadlock member turn submission against administrator revocation; retain current authority and funding checks.

Verification: 73 workspace tests, 58 real-Postgres/Redis backend tests and 2 desktop transport tests passed. Shared UI and Rust binaries built. Actual Chrome/CLI smoke exercised creator admin, invitation acceptance, viewer write denial, same-user key isolation, two-user live chat, saved drafts/default requests, tasks, project selection, persistent sidebar collapse and canonical deep links. The real collaboration scenario passed with zero model calls. Both targeted regressions failed before and passed after fixes. Genuine deployed Google/model/Buildr, paid Spice thresholds and packaged desktop acceptance remain separate.

### Conversation-first chat

- Add grouped author messages, initials, day/unread separators, quieter message actions and warm light/dark conversation styling.
- Replace the large composer and member dropdown with bounded auto-growth, IME-safe Enter/Shift+Enter handling, inline mention selection and memory-only account/project/channel drafts.
- Preserve history anchors during pagination and incoming messages; add jump-to-latest and viewport/visibility-aware read tracking instead of marking the unseen tail read.
- Add a compact channel sidebar, mobile channel drawer, channel creation toggle and dedicated project search with attributed results, exact-message jumps and stale-request cancellation.
- Keep task/project/agent flows and edit-conflict drafts intact; retain original command IDs on failed-send retries. Copied links use the connected server origin in the native client.

Verification: TypeScript/Vite production build passed. The compiled UI was visually inspected in Chrome in light/dark themes, at desktop/mobile widths and in a reduced-height viewport. Disposable HTTP/WebSocket fixtures exercised two-user delivery, history/read boundaries, draft switching, keyboard/IME/mention input, retries, replies, search, channel creation, edit conflicts, deletion and viewer restrictions. The native origin lifecycle used a simulated bridge. This does not establish real-backend, packaged-native or physical software-keyboard acceptance for this UI change.

### Prior Buildr/runtime changes

- Require Buildr's durable execution contract before paid build/test dispatch; expose effective account limits through the read-only `buildr_limits` tool.
- Add optional per-run build/test deadlines and deadline-aware observation beyond the former fixed half-hour window.
- Require explicit process-exit evidence for completion, reconciliation and evaluation-workspace reuse; separately accept positive no-launch evidence without inventing an exit. Stopped trackers and legacy numeric exits remain uncertain.
- Extend opt-in live acceptance with a selected remote deadline and an independent observation budget. Live provider/capacity acceptance remains unverified.
- Provide the nonroot runtime user with a shell, home and private `.ssh` directory required by Render Shell; exercise the configured user shell and directory permissions in the small-instance image smoke.

Earlier pre-organization verification: [CI on `3dfa678`](https://github.com/ethereumdegen/starkbot-exa/actions/runs/44839421413) passed deterministic tests, real-Postgres contracts, release builds and nonroot Linux image smoke under 512 MiB / 0.5 CPU limits, including the configured user's shell and private SSH directory. That first Render deployment reached live; it is not verification of this organization cutover.

## 0.1.0

- Added a Rust hosted coding agent with OpenAI Responses and Anthropic streaming, paired tools, context compaction, repository instructions, todos and bounded read-only subagents.
- Added Buildr-only repository execution, guarded atomic edits, recoverable builds/tests, git and preview/browser tools. Isolated Python imports; prevented destructive re-clones and false process-termination claims.
- Added authenticated Axum/Postgres sessions, durable events, exact-action approvals, scoped revocable keys, steering, cancellation, fenced recovery and evidence-based remote-job reconciliation.
- Added the Rust CLI, safe browser control surface and independent Tauri desktop client, including paginated history, reconnect and workspace-release controls.
- Added opt-in Spice consensus evaluations with isolated fixtures, independent probes, zero-tolerance safety/unverified gates and baseline regression checks.
- Added Render/Docker/CI configuration, private configuration examples and operational documentation. Disabled bulky local debug/incremental artifacts and shared build output with the desktop.

Verification: 47 agent/tool/CLI/eval tests, 11 real-Postgres/backend tests and one native desktop transport test passed. Actual local service/CLI/browser smoke exercised the coding loop, approvals, Unicode streaming/replay, same-job restart recovery, cancellation and reconciliation using controlled third-party HTTP fixtures. Public Buildr health/schema checks passed.

The `linux/amd64` release image built successfully using a pinned native ARM compiler and GNU x86 cross tools/headers. Actual nonroot runtime smoke passed under 512 MiB / 0.5 CPU limits, including isolated Postgres migrations, control-key creation, configured readiness and authenticated API access. External credential values were inert placeholders with unused loopback endpoints; this did not authenticate either external service.

At initial 0.1.0 verification, real provider/Buildr capacity, Render deployment and native packaging/signing were unverified; no paid infrastructure had been provisioned.
