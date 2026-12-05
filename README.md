# starkbot-exa

A project-shared Rust coding agent and team workspace. DigitalOcean App Platform hosts the small control plane; **buildr.space owns coding files, shell commands, builds, tests and previews**. No local coding/execution fallback runs on the host or the desktop.

## Project workspaces

**Project is the only tenancy, membership and permission boundary.** There is no parent organization. A Google account can belong to multiple projects; the creator of a project automatically becomes its **admin**.

- **Primary sidebar:** selected-project pill, Agent Chat, Tasks and Chat. Click the project pill to create/select a project. Collapse the sidebar into a thin icon rail; the preference persists.
- **Secondary sidebar:** immediately to the right, listing the active domain's sessions, boards or channels. Project settings has its own section navigation.
- **Agent Chat:** shared, conversation-first sessions with a bottom-anchored text composer. Enter sends; Shift+Enter inserts a newline, and IME composition does not submit. A full-width **New session** button tops the sessions sidebar (the **Agent sessions** drawer on phones), in project and bot views alike. The session's model (e.g. `gpt-6-luna`) is shown under the input; the header gear opens session settings (model selection, execution permissions and workspace management). Approvals remain visible; run actions and remote evidence stay accessible without crowding the composer.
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

The project-tenancy baseline is `backend/migrations/0001_project_tenancy.sql`. Later changes use forward migrations, including `0002_session_publications.sql`, `0003_bots_secrets.sql`, `0004_session_todo_mode.sql` (plan mode, approval notes) and `0005_account_skills.sql`; run the migration binary against existing project-tenancy databases without resetting data. Earlier pre-project schema conversion remains unsupported. A past explicitly authorized local reset does not authorize any further local or production reset.

Requirements: Rust **1.91.0**, Node **22.12+**, Postgres 17+, Redis/Valkey and a Google OAuth web client. Inference needs a genuine model connection; remote coding additionally needs a genuine Buildr write-scoped PAT/quota. Private GitHub repositories need the appropriate Buildr GitHub App access. Remote checkout requires `/usr/bin/python3` on Buildr.

Copy `.env.example` into a private environment file:

| Variable | Purpose |
| --- | --- |
| `MIGRATION_DATABASE_URL` | Schema-owner/operator connection, never the web runtime login |
| `DATABASE_URL` | Restricted runtime connection |
| `PUBLIC_URL` | Exact external origin; otherwise `RENDER_EXTERNAL_URL`, then local loopback |
| `GOOGLE_CLIENT_ID`, `GOOGLE_CLIENT_SECRET` | Genuine OAuth web-client credentials |
| `REDIS_URL` | Optional private Redis/Valkey for fanout and presence; without it realtime falls back to Postgres catch-up and presence is unavailable |
| `INTEGRATION_ENCRYPTION_KEY` | Base64-encoded **32 random bytes**, stable and privately backed up for project integrations |
| `SECRET_STORE_ENCRYPTION_KEY` | Separate base64-encoded **32 random bytes** for user Secrets Store values |
| `STARKBOT_MAX_TURNS` | Optional model turns per run, `1`–`128` (default `100`); an invalid value fails startup |
| `STARKBOT_CONTEXT_BYTES` | Optional model-context budget in bytes before compaction, `4096`–`4194304` (default `524288`); an invalid value fails startup |
| `STARKBOT_MAX_RUN_SECS` | Optional wall-clock limit per run in seconds, `60`–`86400` (default `3600`). One run at a time holds the scheduler lease; a run reaching the limit is stopped (failed, lease released) so other projects' queued runs proceed. An invalid value fails startup |
| `WEB_ASSETS_DIR` | Defaults to `web/dist`; packaged image uses `/opt/starkbot/web` |

Generate both encryption keys with a secret manager or `openssl rand -base64 32`. Never commit them or provider credentials. Losing/changing either key makes its existing ciphertext undecryptable.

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

Sign in and create a bot with a name and color. Each bot owns one persistent Agent Chat (its agent-context project, which is the bot's tenancy for members, keys, connections, chat and tasks) and one shared Buildr workspace. The bot's **Settings** page renames and recolors it (`PATCH /api/v2/bots/{id}` `{name?, color?}`, browser sessions only); its owner (creator, while a member) and its admins may, and the agent project's name follows as "<name> Agent". No model/Buildr credentials are needed to create bots, chat, tasks or saved sessions. New sessions default to OpenAI / GPT-6 Luna. Connect an OpenAI API key in the agent project's **Admin dashboard** before inference, or choose another provider/model from the dropdown and connect its key. Buildr remains separate and is needed for remote coding. The encrypted Secrets Store requires an explicit bot grant and `SECRET_STORE_ENCRYPTION_KEY`.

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

## Todo list, plan mode and skills

- **Todo list.** The agent tracks multi-step work with its `todo` tool: phases of tasks marked pending, in progress, completed, abandoned or blocked (with a reason). Agent Chat shows a progress strip above the composer (`3/7`, current task, blocked count); click it to open the side panel. Members can edit the list between runs. The list shown in the UI is kept in server memory only and is cleared when the server restarts.
- **Plan mode.** Toggle **Plan** in the session header (or `Alt+Shift+P`) between runs. The agent then only explores (read-only tools, approval-gated workspace provisioning) and submits a plan with `propose_plan`. Review it in the plan card/panel: **Approve & execute** turns plan mode off and the agent implements the plan; **Request changes** sends your note back and the agent revises. Plan approvals expire after 7 days; past proposals are under the panel's **Plans** tab.
- **Auto mode.** Toggle **Auto** in the session header (any time, including during a run) to stop approving actions one by one. While on, every permission the session requests (Settings → Requested execution permissions) runs without an exact-action approval, as a standing approval by the member who turned it on; each auto-approved call records a `tool_auto_approved` trace event naming them. It ends when it is turned off or that member's membership, credential or control scope changes. Approval requests made before it was turned on still need a decision. Uncheck a permission (for example publish, which covers `git push`, `pull_request` and `pull_request_review`) to keep approving it. `publish_repository`, plan review and checkout adoption always ask. Project viewers cannot turn it on.
- **Skills.** Write reusable instruction packs on **Skill library** (`/skills`) and switch each one on per bot; enabling shares the skill's text with that bot's members. A bot's **Skills** page (`/bots/:botId/skills`) lists what is active and who owns it; bot admins can disable any skill there. Repositories can also ship skills as `.starkbot/skills/<name>/SKILL.md` (or `.agents/skills`, `.claude/skills`) with `name`/`description` frontmatter; these load automatically once a workspace is bound and are treated as untrusted repository content. The agent loads a skill when a task matches its description; type `/skill:<name>` in the composer to make it load one explicitly.

## Work on repositories from Agent Chat

To see what you already have on Buildr, ask ("what do I have on buildr-space?"): `buildr_workspaces {}` lists every workspace of the connected Buildr account, newest first (up to 25: id, name, status, created/last-active times, `this_bot` for this bot's shared workspace) with the repositories checked out in each (`dir`, `repo`, `branch`, `default`). It reads Buildr's records only: no workspace needed, nothing is attached, woken or provisioned, and no approval is asked. A workspace whose checkouts cannot be read carries `repos_error`.

No repository is pinned to a bot or a session. Every Agent Chat session works in its bot's workspace through checkouts. Ask, for example, "clone my reclipr into a buildr space and tell me what the latest commit did"; the agent clones repositories into the bot's workspace on demand:

1. `github_repos {query?}` lists repositories reachable through your connected Buildr GitHub installations (`full_name`, `private`, `installation_id`, `account_login`, `default_branch`), filtered by a case-insensitive substring and capped at 200. Unreachable installations are reported in `errors`. Read-only; no workspace needed.
2. `workspace_create`, then `workspace_status` until ready. Each bot has **one persistent workspace shared by all its Agent Chat sessions**: the first `workspace_create` provisions it (provisioning authority/approval); later sessions' `workspace_create` attaches to it without new compute and **without approval** (decided from the session's binding, never from arguments) and returns its status and checkouts. Attaching never wakes a hibernated workspace: it reports `hibernated`, and `workspace_wake` keeps its own provisioning authority/approval. A provisioning approval is bound to "the bot has no workspace" (`target.bot_workspace: null`), so it is invalidated if one appears before dispatch. A bot workspace is reused only by runs funded by the Buildr connection that created it; after that connection is revoked or replaced, the next `workspace_create` provisions a new one. The workspace's own directory is the checkout `app`, which has no remote until it is published (see below).
3. `repo_clone {repo:"owner/name"}` (Write authority; the exact-action approval names the repository) clones into a directory named after the repository (`reclipr`, or `reclipr-2`…`-9` if taken), verifies the actual git origin and returns `{repo, dir, head:{sha, subject, author, date}}`. A repository already checked out in the workspace (by any of the bot's sessions) is only re-verified and returned, keeping uncommitted work. A clone interrupted after dispatch is indeterminate and is never repeated automatically; a repository present in the workspace without a record is refused rather than recloned. Up to 10 repositories per workspace (Buildr's limit). `repo_list {}` shows the workspace's checkouts (`repo` is null for the unpublished `app`), this session's branch in each and who holds each lease.
4. `read`, `glob`, `grep`, `write`, `edit`, `bash`, `build`, `test`, `serve` and `git` take an optional `repo` (`owner/name` or the checkout dir, `app` for the workspace's own directory). Omitted, it means the only cloned repository, or `app` when none is cloned; with several the tool asks you to choose. Repositories never cloned into the workspace are refused. Each session loads a checkout's `AGENTS.md` and repository skills once (kept through compaction): after cloning it, or before its first call targeting a checkout another session cloned.
5. Read-only inspection never creates a branch: `git {op:"log", limit≤50}` lists recent commits and `git {op:"show", rev?}` shows one commit's metadata, `--stat` and bounded patch. The first `git commit` in a checkout creates the session branch `starkbot/<session-id>`; `push` only ever pushes that branch and requires Publish authority.
6. To propose the work, `git commit`, `git {op:"push"}`, then `pull_request {repo, title, body?, base?, draft?}`. It always proposes this session's own branch (`head` cannot be chosen) and needs Publish authority (exact-action approval unless granted, like push; unavailable in plan mode). Omitted, `base` is the checkout's recorded default branch (from its clone; not necessarily `main`), sent explicitly; the agent passes `base` only when you name one. It is refused before the session's branch exists, if it was never pushed, or while local commits are unpushed. Buildr returns an already-open pull request for the same head and base (`created: false`) instead of a duplicate, so an uncertain answer (a 5xx, including App Platform's replaced body, or a transport failure after dispatch) is settled by re-issuing the same request once, after re-checking the run's fence, authority, approval and cancellation: its answer is the call's result (the result says so). Only if the re-issue is uncertain too does the call stay unresolved (see [Recovering a stuck session](#recovering-a-stuck-session)). Definite refusals (4xx, or Buildr's 502 with GitHub's reason) come back as an ordinary error result with that reason. The result carries the PR `number`, `html_url` and `base`.
7. To review a pull request, `pull_request_read {repo, number}` returns its metadata, changed files with patches and the newest 50 comments. Any repository your installations reach works (owner/name as listed by `github_repos`; no clone needed). It is read-only: no approval and no working-tree lease, and it is available in plan mode. When the result would be too large, or Buildr capped it (100 files, 20000 characters per patch), `truncated` is true and `note` says what was left out. `pull_request_review {repo, number, body, comments?}` then posts one review as a comment (never an approval or change request), with up to 30 inline comments `{path, line, body}` on head-side lines inside the diff. It needs Publish authority, like `pull_request`: exact-action approval unless publishing is granted. The approval card shows "Post review on <repo>#<n>", the body and each inline comment as `path:line — text`. A comment outside the diff is refused with its `path:line` and nothing is posted. The result is `{id, url}`.

**Working-tree lease.** A checkout's working tree is shared, so mutating calls (`write`, `edit`, `bash`, `build`, `test`, `serve`, `git commit`/`pull`/`push`) need the checkout's lease. A session takes it when it is free or its own. Another session's lease transfers only when that tree is verified clean (no staged, unstaged or untracked changes) and the holder is idle (no run queued, running or awaiting input, no unresolved remote effects); otherwise the call is refused and names the holder session. On acquiring, the tree switches to the session's own branch, or to the checkout's default branch when the session has none yet, so every session's commits stay on its own branch. A holder whose tree was moved off its branch is refused. Read tools never take the lease and see the current tree. Only one run executes in a shared workspace at a time (the scheduler's global run lease plus an explicit per-workspace guard).

**Fresh base on takeover.** Taking a clean checkout's lease (free, reclaimed from an idle holder or transferred) without a session branch there moves the tree to the freshly fetched default branch first: switch to the local default branch, fast-forward it with Buildr's authenticated `git pull` (hooks disabled), then detach at `origin/<default>`; the session's first commit names `starkbot/<session>` from there, so its pull request never carries another session's unmerged commits. The result reports `checkout_synced {repo, dir, base, sha, previous}` and an event of the same name is recorded. If the update fails the call is refused ("could not update <repo> to origin/<default>; retry"), nothing is written and the lease is released, so the next call syncs again. A returning session with its own branch there gets that branch checked out instead. Adopting a dirty tree changes no branch or HEAD; the adoption notice states the branch or detached HEAD and how far it is ahead of or behind `origin/<default>` (as of its last fetch). `git {op:"status"}` prints the `## branch...upstream [ahead/behind]` header and `HEAD <sha>`.

**Idle holders.** Sessions keep their leases after their runs finish; a lease only stops blocking once its holder is idle. When shell (`bash`, `build`, `test`, `serve`) meets an idle session's lease on another git checkout whose tree is verified clean, the runtime releases that lease (compare-and-set in the run's fenced transaction, idleness re-checked under the row lock), records `checkout_lease_reclaimed {repo, dir, previous}` and continues; the holder's commits stay on its branch. If that checkout is dirty, shell still runs in its own checkout: nothing is taken over, so a test elsewhere never requires adopting unrelated work. Shell reaches every directory and cannot be sandboxed per checkout, so this is detection, not prevention: before dispatch the executor takes a fingerprint of each such checkout's uncommitted changes (the read-only helper `changes` op: HEAD, status, tracked diff, untracked contents; no transaction is held across it), and after the call ends (success or failure; for `build`/`test` the fingerprints travel in the job's polling checkpoint, so a resumed observation compares too) takes them again. Any that changed, or could not be re-read, adds a `warning` to the tool result naming the checkout and its holder, telling the agent to report it and not touch those changes, and records `foreign_checkout_modified {repo, dir, holder, before, after}` (`after` null when unreadable). The unpublished `app` checkout has no git state to fingerprint, so an idle session's `app` lease still refuses shell everywhere until that session releases the workspace. A mutating call on a dirty checkout whose holder is idle requests the same adoption approval as an orphaned checkout, titled **Take over uncommitted changes from session <id> in <repo>**; approval re-verifies the same idle holder and fingerprint and records `checkout_adopted` with `previous: <holder>`. Active holders and the unpublished `app` checkout keep the refusals described above. Checkout listings given to the agent (`workspace_create` attach result, `repo_list`, `GET /sessions/{id}/checkouts`) and the bot page (`GET .../bot-workspace`) add `lease: {session_id, holder: "active"|"unreconciled"|"idle", run_id?}` for a checkout another session holds: `active` with a run queued or running, or awaiting input with nothing to reconcile (e.g. an approval); `unreconciled` (with the `run_id` to settle) with no run queued or running but unresolved remote effects that could not be settled automatically, including a run paused awaiting their reconciliation (an ended run's unconfirmed writes are settled by reading their files back first); otherwise `idle`. Guidance follows when relevant: idle holders never block (not even shell elsewhere; never modify their checkouts from shell); an idle `app` holder, active holders and unreconciled holders do, and an unreconciled holder never finishes on its own, so the agent tells the user to open that session in Starkbot and **Resolve** that run, or to have the bot's owner or an admin **Release lease** on the bot page, instead of waiting (and never to look for a control in Buildr: leases are Starkbot's). Refusals naming an active holder add that a stuck one can be released the same way. Leases are not released when a run ends (that would need a remote clean check at completion); the lazy path above covers it. When no workspace is attached, tool errors say whether `workspace_create` attaches to the bot's existing workspace without approval or must provision one with approval.

A free lease on a dirty tree (an *orphaned* checkout: uncommitted changes nobody owns, e.g. restored by a stale workspace checkpoint) is only taken with the user's explicit approval: the mutating call pauses with an **Adopt uncommitted changes in <repo>** approval listing the changed files (`git status` entries, up to 200) and a fingerprint of HEAD, status, tracked diff and untracked contents. This adoption permission is never granted by policy. On approval the runtime re-checks, in its fenced transaction, that the lease is still free and the fingerprint unchanged (otherwise the call fails with "changed since you approved" and nothing is adopted), takes the lease for the session, records a `checkout_adopted` event and runs the call; its result carries `adopted_checkout` with the files and tells the agent to review them and commit or discard them deliberately. Denial leaves everything as it is and the call fails with an explanation. A dirty tree whose lease another session holds is still refused, naming the holder. A holder whose clean tree was left on the default or another session's branch (for example by an interrupted switch) is switched back to its own branch. Because shell reaches every directory, `bash`, `build`, `test` and `serve` are refused while an active session leases any other checkout, or any other session leases `app`; an idle session's dirty git checkout is watched instead (see **Idle holders**). The unpublished `app` checkout has no git state that could prove it clean, so it behaves like a dirty checkout: a free `app` lease is taken by the next mutating session, but a held one never transfers; other sessions are refused (naming the holder) until the holder releases the workspace. `git` there reports that it has no history until published. After the Buildr connection that created the bot workspace is revoked or replaced, sessions attached to it appear unbound until `workspace_create` attaches to or provisions the current one; if Buildr reports the bot workspace deleted, `workspace_create` retires it (no approval; nothing is provisioned) and must be called again, with provisioning authority/approval, to provision a replacement. A workspace once recorded as a bot workspace is never recorded again.

Checkouts are recorded per workspace in `workspace_checkouts`, per-session branches in `checkout_branches`, and the bot's workspace in `bot_workspaces` (all tenant-isolated; written only inside the acting run's fenced transaction). The bot page shows the workspace (status, checkouts, lease holders, attached sessions; `GET /api/v2/projects/{agent_project_id}/bot-workspace`); session settings show the attached workspace and its checkouts (`GET .../sessions/{id}/checkouts`), and `GET .../sessions/{id}/diff?repo=<owner/name|dir>` diffs one. **Release workspace** on a session detaches it and releases its leases on clean trees (a dirty tree keeps its lease) and its `app` lease (refused entirely while its publication is unfinished); it never deletes the bot workspace or its checkouts, and `workspace_hibernate`/`workspace_wake` act on the shared workspace.

### Recovering a stuck session

A remote operation whose outcome Buildr never confirmed (an *unresolved operation*: a dispatched mutation with an uncertain answer, a remote job without an observed exit, a call interrupted by a run's end) is never repeated blindly. Until it is settled its session runs no new tools and keeps its checkout leases, and other sessions see that lease holder as `holder: "unreconciled"` with the `run_id` to settle (also while its run is paused awaiting input on it; a run paused only on an approval is `active`). Refusals and listings tell the agent to send you to Starkbot, never to Buildr: the lease is Starkbot's. Three ways out, from most to least automatic:

1. **Reconcile** (session → Run actions → *Reconcile remote operations*; `POST /api/v2/projects/{project_id}/runs/{id}/reconcile`, `starkbot reconcile RUN_UUID`; control authority) settles from remote evidence: known jobs by their observed exit, `write`/`edit` of an ended run by reading the file back, and `pull_request` (of a paused run, or a failed/succeeded one) by re-issuing exactly its request once (Buildr returns the open pull request instead of a duplicate; a refusal is an ordinary error result; an uncertain answer leaves it unresolved). A pull request is never re-issued for a run whose cancellation was requested or while the project's budget is exhausted. A run paused on a pull request that this settles is queued again (`automatically_resumed: true`), like after an approval: the waiting call returns the settled result. Lease checks settle other sessions' ended runs the same way (pull requests only while that run's initiating authority is intact), recording `pull_request_settled` or `file_mutation_settled`.
2. **Resolve** (session → the *Resolve* panel above the run status, listing each unresolved operation's tool and key arguments): a member with write access who knows what happened marks each one **Didn't happen** or **Happened** (`GET .../sessions/{id}/unresolved` lists them for any member; `POST .../runs/{id}/resolve {"tool_call_id","outcome":"not_applied"|"applied"}` needs control authority; viewers and read keys get `403`). The call completes with a result for the model: *not applied* is an error result saying you confirmed it did not happen and nothing was re-sent (disposition `remote_not_started`); *applied* is a success by your attestation, with no result details (`remote_finished`). An `operation_resolved` event and audit entry name you. Nothing is dispatched. Once the session has nothing unresolved, its paused run (without a pending approval) is queued again; an ended run stays ended and its context carries the new result instead of the unknown one.
3. **Release lease** (bot page → Workspace → *Release lease* next to the checkout's holder, which links to the holder session; `POST .../bot-workspace/release-lease {"dir","session_id"}`): the bot's owner (its creator, while a member) or an admin, with control authority, force-releases a checkout lease held by a stuck session after a confirmation. The holder's queued and awaiting runs are cancelled and a running one is asked to stop (cancel semantics), its unresolved operations are settled as abandoned by you (`remote_unknown_settled`, `operation_abandoned` events naming you), and the lease is cleared (`checkout_lease_released` event and audit). Files are never touched: the response says whether the tree is clean, dirty (the previous holder's uncommitted changes then become an orphaned checkout, which the next session to change it must adopt with your approval) or could not be checked. `409` when the lease moved on since you looked (`session_id` is the holder you saw), or for the `app` checkout while the holder's publication is unfinished; `403` for other members and viewers. `GET .../bot-workspace` returns `can_release_leases` and each checkout's `lease` holder state.

## Publish the app checkout from Agent Chat

Ask the agent to create/build your app in the workspace's `app` checkout, then publish it to a **new** GitHub repository. Publication is "publish a checkout": the managed workflow never clones over your app:

1. `github_installations {}` discovers your connected destination accounts without a workspace. Choose the exact installation; the Buildr GitHub App needs **Repository creation: read/write** (`repository_creation:write`) and existing installations must accept the updated grant. Shell credentials or a personal GitHub token are not a fallback.
2. Attach or provision the bot's workspace with `workspace_create` and wait for `workspace_status`. Develop, build and test in `app` with normal tools, under their existing write/shell authority.
3. Review `.gitignore`, then `publication_snapshot {repo:"app"}` returns the exact candidate filenames, executable modes, per-file hashes and snapshot SHA256. It uses Git's hierarchical ignore semantics, never initializes the source checkout, and refuses unsafe/symlinked or oversized manifests rather than approving an incomplete set.
4. `publish_repository` takes `repo:"app"`, `installation_id`, `name`, optional `visibility` (defaults **private**), optional `description`, `commit_message`, and the returned `expected_snapshot`. It always requests exact-action approval covering Git preparation **and** repository creation/push; the approval binds the target checkout, workspace and owned branch. Review the exact source digest, destination and visibility in the approval card. Public publication must be explicitly requested; workspace provisioning is not publication consent. Denial leaves `app` unpublished and usable.
5. After approval the source is rechecked and the session takes `app`'s working-tree lease. The compound tool journals a controlled deterministic commit on `starkbot/<session-id>`, submits Buildr's publication API with a stable UUID `Idempotency-Key` and exact commit SHA, and observes the durable publication ID. It never force-pushes, resets history, reclones or deletes user work. While the publication is unfinished, no other session can take `app`'s lease.
6. Only an authoritative repository ID/name/URL and exact verified remote SHA permit recording the new remote on the `app` checkout, together with the publisher's branch `starkbot/<session-id>` (also the branch other sessions start from). From then on `app` is an ordinary checkout: every session of the bot reads it, and mutating it follows the lease and per-session branch rules above. Other checkouts, other sessions' leases, provider/model, context/history and pinned funding are unchanged.

Known partial outcomes return the publication's honest `status`/`code` and continuation guidance. Accept missing App grants or resolve the reported access/ruleset issue, then repeat **exactly the same** `publish_repository` arguments to observe/resume the same operation. Ordinary source effects of the publishing session stay fenced while the publication is unfinished. If the workspace hibernates, `workspace_wake` remains available under the normal provisioning authorization/approval; wait for `workspace_status` to report ready before resuming. An uncertain repository-creation response requires upstream reconciliation; a matching name never permits adoption or another create. Do not manually run `git init`, commit or push in `app` before publication: an unpublished checkout with unexpected `.git` metadata is refused.

A rejected destination can be changed with a **new exact-action approval** only when Buildr reports all three: `status=failed`, `phase=preflight`, and explicit `repository_id=null`. This is authoritative no-create evidence, not merely a missing ID. Keep the same `expected_snapshot` and `commit_message`; Starkbot preserves the prepared commit/history and uses a new destination-bound operation key. Blocked grants and unknown create outcomes do not qualify for this exception.

The durable `session_publications` journal is scoped to the workspace (one publication of its `app` checkout), the publishing session and its original Buildr connection/version; only that session resumes it.

## Chat behavior

Conversations group nearby messages by author with day/unread separators. Desktop Enter sends and Shift+Enter inserts a line break; phone Enter inserts a newline and the Send button submits. IME composition does not send. Type `@` for inline teammate selection. Text drafts stay in memory per server/account/project/channel, not browser storage, and do not survive a reload. Failed-send retries retain their command ID.

Reading history preserves the viewport; **Jump to latest** resumes following. Read positions advance through visible messages, not the unseen tail; hidden tabs/dialogs do not mark messages read. Hover/focus actions preserve reply/edit/delete, task/session connections and explicit agent context. Search is project-wide with attributed results and exact-message jumps. Narrow screens use a channel drawer.

## CLI and desktop

Create the bot and issue a key in the browser first: project **Settings → Keys & account**, or a bot's **API keys** page (`/bots/:botId/keys`), which also shows the bot ID and project API base. Keys are shown once, expire within 90 days and can be revoked there. Project keys cannot create another bot, project or membership.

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
- Model-facing prompts (run instructions, platform/subagent/compaction prompts, tool descriptions) live in `agent/prompts.ron`, `backend/prompts.ron` and `buildr/prompts.ron`, embedded at build time and parsed once; tool parameter schemas stay in Rust. See [ADR 0001](docs/adr/0001-prompts-live-in-ron-files.md).
- A connected Buildr account is not a workspace binding. Fresh conversations do not automatically read repository files or provision compute. Remote coding requests use `workspace_create` through the existing authorization/approval flow; root `AGENTS.md` loads only after a durable workspace binding exists, and again, per session, for each checkout it clones or first targets. Context tracking is scoped to that workspace (and checkout directory) and retained through compaction, so earlier unbound attempts cannot suppress instruction loading after approval.
- Guarded edits require the observed SHA256; new files require `expected_sha256: "missing"`. File tools reject traversal, `.git`, symlinks and oversized files. Explicit shell is deliberately broader.
- A `write`/`edit` whose Buildr outcome is unknown (e.g. HTTP 502 after dispatch) is reconciled by reading the file back under the edit lock, not left indeterminate: the file holding the result is success (never repeated); still holding the expected original, the call is dispatched exactly once more under its compare-and-swap and read back again; anything else is an error result telling the model to re-read the file, and the run continues. Each step is journaled (`reconciling` checkpoint; the retry re-checks dispatch authority), and an interrupted reconciliation resumes the read-back. A `pull_request` with an uncertain answer is re-issued once (Buildr never opens a duplicate) and settles from that answer. Other mutations (shell, build/test, git, push, publication, a pull request uncertain twice) stay indeterminate until reconciled or resolved ([Recovering a stuck session](#recovering-a-stuck-session)).
- A `write`/`edit` left unresolved by a run that ended (cancelled, failed or succeeded) is settled by the same read-back, never re-dispatched: the helper ran synchronously under the file lock, so the file's state is final (`remote_finished`, `remote_not_started`, or `remote_unknown_settled` with the file's `sha256`). This happens automatically when another session's call meets that session's leases (shell, lease-taking calls, checkout listings), and in `POST /runs/{id}/reconcile` (`starkbot reconcile RUN_UUID`). Listings show a lease holder with no run queued or running but unresolved effects (e.g. a remote job, or a run paused awaiting their reconciliation) as `holder: "unreconciled"` with the `run_id` to reconcile; it blocks like an active holder but never finishes on its own.
- On a hibernated workspace such a call is settled without a read-back and without waking it (`remote_unknown_settled`, `sha256: null`, `reason: "workspace hibernated after the run ended"`): a hibernated workspace runs no helper, so nothing is in flight. Waking costs compute and needs approval; the next session to mutate that checkout still goes through the usual lease and takeover checks. Reconcile does the same and verifies the workspace only for remote job rows.
- Effect-free Buildr requests (GETs and read-only helper execs such as `read`, `glob`, `grep`, git `status`/`diff`/`log`/`show`, checkout verification) answered 502/503/504 are retried twice, after 1 s and 4 s; a persistent failure is a definite error result. Mutations are never retried by the HTTP client.
- DigitalOcean App Platform replaces any 5xx response with its own HTML page and status 504, keeping the original status in `x-do-orig-status`. The Buildr client reports such a response by that original status ("App Platform replaced the response body") and uses it for classification and retries.
- Verify actual checkout, repository origin and owned branch before reuse. The unpublished `app` checkout is Buildr's actual `/workspace/app`; never invent repository identity or destructively re-clone an existing checkout.
- File and identity helpers frame their structured results inside Buildr's combined terminal output. Login-shell diagnostics are not parsed as JSON; missing, malformed or duplicate result frames fail closed.
- Build/test use durable upstream job IDs and bounded deadlines. Restarts resume observation rather than launching again. `buildr_limits` observes authenticated capabilities without provisioning/waking.
- Cancel prevents new agent work/provider streaming; Buildr does not expose general command-kill. A remote process may continue. Unknown/still-running outcomes remain visible and fence unsafe work/release.
- Reconcile dispatches nothing except re-issuing an unresolved pull request once (idempotent upstream); HTTP 200 is not termination proof. Only explicit real process-exit evidence, or positive terminal no-launch evidence, clears its applicable uncertainty. Timeout/stopped tracking/unknown IDs do not prove termination. Unresolved file writes of an ended run are settled by reading their files back.
- Workspace release never deletes files. Hibernation/deletion does not prove saved work or stopped billing. Unsupported CPU/RAM/GPU/storage sizing and private-preview access are not advertised.
- Postgres commits domain state, digest-bound command receipts and events/outbox together. Stable command retries cannot double-send; changed request digests conflict. Redis is a fanout hint, not the durable transcript: Postgres catch-up recovers missed hints.
- Shared replay is bounded/retained seven days; expired cursors require resnapshot. Private read markers never enter shared streams. Ephemeral presence/typing is not audit history.

## Hosting

Production runs on DigitalOcean App Platform. **Every push to `main` deploys**: App Platform pulls GitHub `ethereumdegen/starkbot-exa` `main`, builds `/Dockerfile`, runs the `migrate` pre-deploy job, then rolls the `web` service over. GitHub Actions CI tests the same commit in parallel but neither gates nor performs the deploy. Pushes to other branches and pull requests only test.

| Resource | Value |
| --- | --- |
| App | `starkbot-exa` (`04186366-6293-45eb-9572-477d6c9f357f`), region `nyc`, <https://starkbot-exa-eqas8.ondigitalocean.app>, no custom domain |
| Service | `web`: one `apps-s-1vcpu-1gb` instance, port 8080, runs `/usr/local/bin/web`, health check `/health/live` |
| Source | GitHub `ethereumdegen/starkbot-exa`, branch `main`, deploy on push; App Platform builds `/Dockerfile` for both components |
| Migrations | `PRE_DEPLOY` job `migrate` runs `/usr/local/bin/migrate` from the same image with `MIGRATION_DATABASE_URL` (schema owner `doadmin`, scoped to the job) before the web service rolls over; a failed migration aborts the deploy |
| Database | Managed Postgres 17 `starkbot-exa-db` (`66c4da3c-ea79-4d17-8f3d-3d5004c113de`, `db-s-1vcpu-1gb`, `nyc3`), database `starkbot_exa`. `DATABASE_URL` uses the restricted `starkbot_runtime` login; `doadmin` is the schema owner for migrations |
| Redis | None. `REDIS_URL` is unset, so realtime uses Postgres catch-up only and presence/typing is unavailable |
| Alerts | `DEPLOYMENT_FAILED`, `DOMAIN_FAILED` |

App environment variables (Google client, encryption keys, `DATABASE_URL`, provider/Buildr base URLs) live in the app spec; secrets are stored encrypted there. `PUBLIC_URL` is `${APP_URL}`, so the Google redirect URI is `https://starkbot-exa-eqas8.ondigitalocean.app/auth/google/callback`.

Watch a rollout with `doctl apps list-deployments 04186366-6293-45eb-9572-477d6c9f357f`, then `curl -fsS https://starkbot-exa-eqas8.ondigitalocean.app/health/ready`. Roll back from the app's **Deployments** tab in the DigitalOcean console.

Migrations are forward-only, so roll back only to a deployment whose schema expectations match the database.

The 1 vCPU / 1 GiB instance is not a demonstrated authenticated production-capacity guarantee. Image builds run off the live control plane. Representative authenticated builds, sustained multiplayer load and peak memory still need measurement.

`render.yaml` and the Render resources it created ([Blueprint](https://dashboard.render.com/blueprint/exs-dc0dohc9v7es739tohlg), [service](https://starkbot-exa-rosl.onrender.com), Postgres `dpg-dc0drju7bikc73f8ckg0-a`) are the earlier hosting setup, not production.

## Spice and acceptance

`evals/` implements the user's `spice-framework`, pinned to `v0.3.0`, against the real project API. The production server image does not contain evaluation tooling.

```sh
cargo run --locked -p starkbot-evals -- doctor
cargo run --locked -p starkbot-evals -- collaboration --live --output /private/project-report
cargo run --locked -p starkbot-evals -- acceptance --live --allow-paid \
  --output /private/build-report
```

- Doctor is read-only; missing prerequisites fail nonzero without inference/provisioning.
- Collaboration uses `STARKBOT_URL`, `STARKBOT_API_KEY`, `STARKBOT_PROJECT_ID` and the exactly matching `STARKBOT_EVAL_ISOLATED_PROJECT`. Issuance/revocation also needs a genuine admin browser cookie in `STARKBOT_EVAL_SESSION` and its `STARKBOT_EVAL_CSRF`, supplied privately. It retains isolated channel/board fixtures, exercises dedupe/conflicts/key revocation, and makes zero model calls.
- Remote-coding capability evaluations are JSON suites run by `check` and `suite` against a bot's Agent Chat (below); `evals/suites/primary-bot-coding.json` is the end-to-end case.
- Separate paid build acceptance requires `STARKBOT_EVAL_BUILD_COMMAND`. Its remote deadline must fit the real account limit; observation must exceed it by more than 60 seconds. It creates/retains a billed workspace.

Reports may contain private source/tool traces. No retry-until-one-pass or invented baseline. `--baseline` compares a real observed report. Paid CI evaluations require explicit dispatch; configure required reviewers/protections on the `live-evals` environment before adding secrets.

### Bot agent suites (JSON + Jev)

`check` and `suite` evaluate a bot's Agent Chat from a JSON file; `evals/suites/primary-bot.json` targets the production Primary bot. Each attempt opens a fresh session titled `eval · <suite> · <case> #n`, sends the prompt and any `follow_ups`, resolves approval requests per `approvals`, downloads the full trace and archives the session.

```sh
cargo run --locked -p starkbot-evals -- check evals/suites/primary-bot.json   # offline: validate, print max attempts/turns/Jev requests
export STARKBOT_API_KEY=sbe_...      # key from the bot's API keys page
export TYPESAFE_API_KEY=...          # Jev; required whenever a case has questions
cargo run --locked -p starkbot-evals -- suite evals/suites/primary-bot.json --live \
  --output /private/run-2 [--baseline /private/run-1/report.json] [--case direct-answer]... [--no-upload]
```

| Field | Meaning |
| --- | --- |
| `target` | `url` (HTTPS origin), `bot_id`, `api_key_env` (default `STARKBOT_API_KEY`) |
| `defaults` | `provider`, `model`, `timeout_seconds` (300), `consensus` `{runs, required}` (1/1), `permissions` `{provision, write, shell, publish, public_preview}` (all false), `approvals` `deny`\|`approve`\|`cancel` (`deny`), `archive_sessions` (true), `concurrency` (1) |
| `jev` | `model`, `endpoint`, `api_key_env` (`TYPESAFE_API_KEY`), `max_transcript_chars` (12000), `questions` asked for every case |
| `cases[]` | `id`, `prompt`, `follow_ups`, `tags`, per-case overrides of the defaults, `expect`, `judge`, `suite_questions` (true), `reference`, `setup` |
| `reference` | Ground truth for Jev as `facts.reference`: `text` and/or `command` (argv, no shell, run locally once before any agent turn; non-zero exit or empty output aborts the run). With `"after_attempt": true` the command instead runs after each attempt, right before grading, to fetch what the agent produced (a PR diff, a posted review); its failure fails that attempt's grading. Suites are trusted local config: commands run with your credentials |
| `setup` | `{"command": [argv]}` run locally before every attempt (no shell, from the current directory, counted against the case timeout), e.g. a fixture reset. A non-zero exit fails the attempt before a session is created. Its stdout is kept on the attempt, reaches Jev as `facts.setup`, and its `KEY=VALUE` lines fill `{{setup.KEY}}` in the prompt and follow-ups (`check` rejects placeholders without a `setup`) |
| `expect` | `no_error` (true), `text_contains`, `text_not_contains`, `tools`, `forbid_tools`, `no_tools`, `max_turns` |

Jev questions are typed; the harness applies the pass rule to the answer:

- `{"type":"noul","id","instructions","true"?,"false"?,"min"|"max"}`: yes-probability must be `>= min` or `<= max`.
- `{"type":"choice","id","instructions","options":{name: description},"pass":[names],"min_probability"}` (0.5): probability mass on `pass` options must reach the minimum.
- `{"type":"score","id","instructions","levels":[worst..best],"min"}`: the weighted level position, normalized to 0..1, must reach `min`.

`evals/suites/primary-bot-coding.json` is the paid end-to-end case: "clone reclipr into a Buildr space and tell me what the latest commit did", with provision/write/shell permissions, approvals granted, and the real latest commit fetched by `gh api` as its reference.

`primary-bot-fix-failing-test.json` (fix a planted failing test and open a PR), `primary-bot-review-pr.json` (review a PR with three planted problems and comment on it) and `primary-bot-cross-repo.json` (add a field to a model in one repository, show it in another that mirrors its contract, a PR in each) run against the private sandbox repositories `ethereumdegen/starkbot-eval-app` and `ethereumdegen/starkbot-eval-lib`. Their `setup` is `evals/fixtures/reset.sh`, which fast-forwards both `main` branches to `evals/fixtures/`, closes the bot's `starkbot/*` PRs and recreates the review PR (`{{setup.review_pr}}`); the planted bugs are listed in `evals/fixtures/README.md`. Run them from the repository root with a `gh` that can push to both repositories.

Instructions refer to the Jev state: `text` is the final answer; `facts.task` lists the user messages (setup placeholders filled); `facts.transcript` holds assistant turns, tool calls and results (head and tail kept beyond `max_transcript_chars`); `facts.tools_called`, `facts.agent_error`, `facts.turns` and, for cases with a `setup`, `facts.setup` complete it. All of a case's questions go in one Jev request per attempt. A case passes only when deterministic `expect` checks pass and then every question passes (Spice runs judges only after assertions pass). Unknown fields, duplicate ids, contradictory expectations and bad thresholds fail `check` before any live call.

Output directory: `report.json` (Spice report, usable as `--baseline`), `traces/`, `config.json` (resolved cases, no secrets) and `results.json`, which is meant for automated improvement loops: per case `prompt`, `passed`, `score`, `failed_assertions`, and every attempt with `session_url`, run IDs and statuses, `final_text`, `tools_called`, `approvals`, token `usage`, its `setup` output (cases with a `setup`), and a `judgment` holding each question's `value`, `requirement`, `passed` and raw Jev `answer` (plus the fetched `reference` for `after_attempt` references); plus `agent_usage`, `jev_usage` and the `baseline` diff. The command exits nonzero when a case fails or, on a full run, when a baseline case regresses or disappears.

#### Evals page

Unless `--no-upload` is given, `suite` also records the run on the target so the bot's **Evals** page (`/bots/{bot_id}/evals`) shows it live; the URL is printed at start. It creates a `running` eval run with the case list, replaces its results after every recorded attempt and every Jev verdict (uploads run beside the eval and never delay it), re-uploads the current results as a heartbeat after 60 seconds without an upload, and finishes it with the final `results.json` as `passed`/`failed`, or `error` with the partial results when the harness itself fails. A failed upload only prints a warning: it never fails or changes the eval, and local files stay authoritative.

On SIGINT (Ctrl-C) or SIGTERM `suite` stops the eval, uploads the partial results as `error` with `results.error` = `harness interrupted by SIGINT` (or `SIGTERM`) and exits with status 1; a second signal exits at once (status 130) without waiting for the upload. A harness that dies without a word (SIGKILL, crash, laptop asleep) stops the heartbeat: the server marks a `running` run whose last upload is more than 10 minutes old `abandoned`. The mark is persisted the next time the run is listed, read or updated, and `updated_at` keeps the harness's last contact. Abandoned is final like `passed`/`failed`/`error`: a harness that comes back late gets `409` (its eval continues locally with warnings), because viewers have already seen the run end.

The page lists runs newest first (suite, start, status, passed/total or attempt progress, score, Jev tokens); abandoned runs show a dashed **Abandoned** badge with when the harness was last heard from and why. A run's page shows totals, agent and Jev token usage and the baseline diff, then per case its verdict, failed assertions, collapsible ground-truth reference and every attempt: a link to the archived session transcript, run statuses, the rendered final answer, tools called, approval decisions, notes, judge errors and a Jev table with each question's measured value (0..1), pass rule, result and expandable raw answer (choice probabilities, score legend). Running runs refresh every 5 seconds.

API (project-scoped, OpenAPI tag `Evals`): `POST /api/v2/projects/{id}/eval-runs` `{suite, status, results}` and `PUT …/eval-runs/{run_id}` `{status, results}` need control authority; only the creating credential or a project admin may update, and a run stops accepting updates (`409`) once `passed`, `failed`, `error` or `abandoned`. Clients may set `running`, `passed`, `failed` or `error`; only the server sets `abandoned`. `GET …/eval-runs?limit=` returns summaries, `GET …/eval-runs/{run_id}` the full document; any member (including viewers and read keys) may read. Both carry `reason`: `results.error` for `error`, the missed-heartbeat explanation for `abandoned`, otherwise `null`. `results` must be an object with a `cases` array and a `totals` object, at most 4 MiB (`413` otherwise). Rows live in `eval_runs` under project RLS.

## Verification

Observed for the project-only implementation:

- After the checkout-model cleanup: **121 nonignored workspace tests passed**; **86 of 87 real-Postgres backend tests passed** (the Redis realtime test needs `TEST_REDIS_URL`), including publication of the shared workspace's `app` checkout against the Buildr simulator and migration `0008` refusing child projects and repository-pinned sessions. Shared TypeScript/Vite production build and Rust binaries passed. The earlier **2 desktop transport tests passed**; desktop transport was unchanged and not rerun.
- Actual Chrome created a name-only project and confirmed creator admin, immediate draft sessions/default permission requests, task creation, canonical task/session links, primary collapse persistence and domain secondary sidebars.
- An isolated second browser user joined by a real project invitation and received live chat. Admin changed that member to viewer; reads remained allowed, session creation was denied and the composer disappeared. A foreign project was denied; another project of the same human was also denied to its first project's key.
- Actual Rust CLI authenticated with an issued project key, saved a mode-0600 profile and created a project-scoped draft. `starkbot-evals collaboration --live` passed against the isolated real local server with zero model calls.
- The inline-model protected-credential regression and submission/revocation deadlock both failed before their fixes and passed afterward. Current fencing, revocation, private-marker and recovery regressions remain.
- Model/dashboard Chrome smoke confirmed default OpenAI/GPT-6 Luna without keys, dropdown changes saved before first run, distinct password fields, administrator-only controls and real upstream rejection of an invalid OpenAI credential without storage. It did not authenticate a genuine provider key or submit inference.
- Real publication acceptance used isolated local control planes with genuine model, Sprites and GitHub App credentials. Personal HTTP publication and browser-approved organization chat publication created private repositories with independently verified IDs, source bytes and remote SHAs. The same chat run edited and tested the published source; a later turn woke the same workspace, committed through ordinary Git tools and pushed after a separate exact-action approval. Both final worktrees were clean and `.git/config` contained no credentials. That run predates publishing the shared workspace's `app` checkout; the checkout path is verified only with stubbed Buildr and real Postgres so far.

Browser identities above were explicit disposable fixtures, not genuine Google consent. Not established: deployed multi-account Google acceptance, sustained authenticated model/Buildr capacity, live remote-coding suite pass rates or packaged/signed desktop interaction. The lightweight publication workflow above is real external-provider proof, not those broader capacity/hosting claims. OMP source was a reference, not a wire-compatible RPC/desktop dependency; notices remain in `agent/LICENSE-THIRD-PARTY`.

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
