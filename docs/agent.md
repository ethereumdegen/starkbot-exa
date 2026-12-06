# Agent Chat

Agent Chat is the coding agent. It talks to a model provider and does all coding work (files, shell, builds, tests, previews, git) remotely on [Buildr](https://buildr.space). Nothing runs on the starkbot server or on your machine.

Paths below are web app routes (`/bots/...`) or API routes under `/api/v3` (see [api.md](api.md)).

## Bots and sessions

- **Bots.** A bot is a named, colored agent (`/bots`). Every user of the instance sees every bot and its sessions. Members and admins create bots; an admin, or the bot's creator while they are still a member or admin, renames and recolors it on the bot's **Settings** page.
- **Sessions.** A bot's Agent Chat holds many sessions (`/bots/{bot}/agent`). Each session is one shared conversation: everyone can read it, and members and admins can send messages, steer, queue inputs, approve and cancel.
- **Runs.** Each message starts a run. One run executes at a time on the whole instance; the next one comes from the bot that was served least recently. While a run is active you can **steer** it (added to the current turn) or **queue** an input for the next turn. Cancelling stops new agent work at once; it does not kill remote processes (see [Remote execution](#remote-execution-and-durability)).
- **Limits.** `STARKBOT_MAX_TURNS` (model turns per run, default 100), `STARKBOT_CONTEXT_BYTES` (context before compaction, default 524288) and `STARKBOT_MAX_RUN_SECS` (wall-clock limit, default 3600; a run reaching it fails and frees the queue). An admin can set a monthly token budget (**Admin → Budget, policy & usage**); once it is spent, new messages are refused with `budget_exhausted`.

## Models and connections

Connections are instance-level and managed by admins on **Admin → Connections** (`/admin/connections`). There is one live connection per kind:

| Kind | Used for | Checked on save |
| --- | --- | --- |
| ChatGPT plan (`chatgpt`) | Models of the connected ChatGPT plan, paid from that plan's usage | OpenAI sign-in: ID token and the granted plan-usage permission |
| OpenAI | Models from OpenAI, paid by API key | The provider's model list |
| Anthropic | Models from Anthropic | The provider's model list |
| Buildr | Workspaces and every coding tool | Buildr `whoami` |

The secret is verified upstream, encrypted and never shown again (see [security.md](security.md#connections-and-the-secrets-store)). Every bot uses the same connections; the bot's **Connections** page only shows them. Members and viewers see which connections exist, not their secrets.

- New sessions default to the ChatGPT plan's first model while a ChatGPT plan is connected and usable, otherwise to OpenAI `gpt-6-luna`. The session settings (gear icon) list the providers (`GET /api/v3/models`): the ChatGPT plan with its account's own models (from OpenAI's models endpoint, refreshed every few minutes), and a curated catalog for API keys: GPT-6 Luna, GPT-6.2 Sol, GPT-6.2 Astra, Claude Sonnet/Opus/Haiku 5.5. `configured` in the catalog means a usable live connection exists, not that the account can use every model.
- The ChatGPT plan is always listed. When it is not connected, needs re-connection, or the connected plan offers no models to starkbot, it shows as unavailable with the reason (for example "Not connected: an admin can use Continue with ChatGPT in Admin → Connections."), and sending in a session on it fails with "The ChatGPT plan isn't connected; an admin can connect it in Admin → Connections".
- The model can be changed until the session's first run (or consumed provider context). After that, start a new session.
- A run pins the live connections when it is queued. Revoking or replacing a connection stops runs pinned to the old one; they never switch to the new one. Adding Buildr takes effect on the next run.
- Without Buildr, the agent can still converse, but it has no remote tools and does not read repositories.

Buildr requirements: a write-scoped Buildr PAT with quota, the Buildr GitHub App installed on the accounts whose private repositories you want, and `/usr/bin/python3` on the Buildr workspace image.

### ChatGPT plan

An admin can run bots on their ChatGPT plan instead of an OpenAI API key, using OpenAI's [Sign in with ChatGPT](https://developers.openai.com/siwc) plan usage for open-source, self-hosted apps.

1. In **Admin → Connections**, **Continue with ChatGPT** opens OpenAI's sign-in in a new tab. Sign in, choose the workspace, and allow starkbot to use your ChatGPT plan.
2. After you approve, your browser shows a page that can't be reached at `127.0.0.1`. That's expected: copy the full address from the address bar (`http://127.0.0.1:1455/auth/callback?code=…`) and paste it into the box under the button, then **Finish connecting**. The sign-in expires after 10 minutes and works once, only in the browser session that started it.
3. The card then shows the account (name, email), **Using ChatGPT plan**, a **Manage usage** link to [ChatGPT settings → Usage](https://chatgpt.com/settings/usage), **Use a different ChatGPT account** and **Disconnect ChatGPT**.

Sessions choose it as provider **ChatGPT plan** (`chatgpt`). Which connection pays is the session's provider: a session on `openai` uses the OpenAI API key even when a ChatGPT plan is connected, and a session on `chatgpt` never falls back to the key. Each run pins the ChatGPT connection like any other; the composer shows **Using ChatGPT plan · Manage usage**.

- **Everyone's runs use the owner's plan.** Teammates' sessions on `chatgpt` draw from the connected account's plan, within its limits and any limit set for starkbot in ChatGPT settings.
- **Usage limit.** A run that reaches the limit fails with "ChatGPT plan usage limit reached … Manage usage: https://chatgpt.com/settings/usage" and the session shows a **Manage usage** button. Nothing switches to another billing path.
- **Declined.** If the sign-in is cancelled, or plan usage isn't allowed, nothing is connected and the card says so; the next **Continue with ChatGPT** asks for the permission again.
- **Needs re-connection.** Access tokens are renewed automatically before they expire. If OpenAI refuses the renewal for good (for example the app was disconnected in ChatGPT settings), the card shows **Needs re-connection** and **Continue with ChatGPT**; runs on the plan stop with that message until an admin reconnects.
- **Disconnect** ends the session at OpenAI and deletes the tokens here. If OpenAI does not confirm, the card says so; disconnect starkbot in ChatGPT settings as well.
- Plan usage does not support every Responses feature (for example `max_output_tokens`, hosted tools, audio). starkbot sends only what it allows: `store:false`, `stream:true`, the transcript as input, instructions, and its function tools grouped in one namespace.

## Todo list, plan mode, auto mode and skills

- **Todo list.** The agent tracks multi-step work with its `todo` tool: phases of tasks marked pending, in progress, completed, abandoned or blocked (with a reason). A progress strip above the composer shows `3/7`, the current task and blocked count; click it to open the **Todo & plans** panel. Members can edit the list between runs; the agent sees the edit as a reminder. The live list is kept in server memory and cleared when the server restarts.
- **Plan mode.** Toggle **Plan** in the session header (or `Alt+Shift+P`) while no run is active. The agent then only explores with read-only tools (provisioning still needs approval) and submits a plan with `propose_plan`. In the plan card, **Approve & execute** turns plan mode off and the agent implements the plan; **Request changes** sends your note back. Plan reviews expire after 7 days; past proposals are in the panel's **Plans** tab.
- **Auto mode.** Toggle **Auto** in the session header (any time, even during a run). While on, every permission the session requests (session settings → requested execution permissions) runs without an exact-action approval, as a standing approval by the user who turned it on. Each such call records a `tool_auto_approved` event naming them. It ends when it is turned off, or when that user's role, account status or credential changes. Approvals requested before it was turned on still need a decision. Uncheck a permission (for example publish, which covers `git push`, `pull_request` and `pull_request_review`) to keep approving it. `publish_repository`, plan review, checkout adoption and commands that use secrets always ask. Viewers cannot turn it on.
- **Skills.** Write reusable instruction packs in your **Skill library** (`/skills`) and enable each one per bot on the bot's **Skills** page (`/bots/{bot}/skills`). Enabling shares the skill's text with everyone who uses that bot. Only members and admins can enable their own skills; the owner or an admin can disable one. A skill stays active only while its owner is an enabled member or admin, and a bot has at most one active skill per name. Repositories can ship skills as `.starkbot/skills/<name>/SKILL.md` (or `.agents/skills`, `.claude/skills`) with `name`/`description` frontmatter; these load once a checkout exists and are treated as untrusted repository content. The agent loads a skill when a task matches its description; type `/skill:<name>` in the composer to load one explicitly.

## Working on repositories

No repository is pinned to a bot or a session. Each bot has **one persistent Buildr workspace shared by all its sessions**, and repositories are cloned into it on demand. Ask, for example, "clone my reclipr into a buildr space and tell me what the latest commit did".

### See what exists

- `buildr_workspaces {}` lists every workspace of the connected Buildr account, newest first (up to 25: id, name, status, created/last-active, `this_bot` for this bot's workspace) with the repositories checked out in each (`dir`, `repo`, `branch`, `default`). It only reads Buildr's records: nothing is attached, woken or provisioned, and no approval is asked. A workspace whose checkouts cannot be read carries `repos_error`.
- `github_repos {query?}` lists repositories your Buildr GitHub installations reach (`full_name`, `private`, `installation_id`, `account_login`, `default_branch`), filtered by a case-insensitive substring, at most 200. Unreachable installations are reported in `errors`. No workspace needed.

### Get a workspace

`workspace_create`, then `workspace_status` until ready.

- The first `workspace_create` for a bot provisions its workspace (provision permission or approval). Later sessions' `workspace_create` attaches to it **without approval** and without new compute, and returns its status and checkouts. This is decided from the session's binding, never from arguments.
- Attaching never wakes a hibernated workspace: it reports `hibernated`, and `workspace_wake` needs its own provision permission or approval. `workspace_hibernate` and `workspace_wake` act on the shared workspace.
- A provisioning approval is bound to "the bot has no workspace", so it becomes invalid if one appears before it runs.
- A bot workspace is reused only by runs funded by the Buildr connection that created it. After that connection is revoked or replaced, attached sessions appear unbound and the next `workspace_create` provisions a new one. If Buildr reports the workspace deleted, `workspace_create` retires it (no approval) and must be called again to provision a replacement. A workspace once recorded as a bot workspace is never recorded again.
- The workspace's own directory is the checkout `app`, which has no remote until it is [published](#publishing-the-app-checkout).

### Clone

`repo_clone {repo:"owner/name"}` (write permission; the approval names the repository) clones into a directory named after the repository (`reclipr`, or `reclipr-2` … `reclipr-9` if taken), verifies the actual git origin and returns `{repo, dir, head:{sha, subject, author, date}}`.

- A repository already checked out by any of the bot's sessions is only re-verified and returned, keeping uncommitted work.
- A clone interrupted after dispatch is indeterminate and never repeated automatically. A repository present in the workspace without a record is refused rather than recloned.
- Up to 10 repositories per workspace (Buildr's limit).
- `repo_list {}` shows the checkouts (`repo` is null for the unpublished `app`), this session's branch in each and who holds each lease.

### The `repo` argument

`read`, `glob`, `grep`, `write`, `edit`, `bash`, `build`, `test`, `serve` and `git` take an optional `repo`: `owner/name`, the checkout directory, or `app`. Omitted, it means the only cloned repository, or `app` when none is cloned; with several, the tool asks the agent to choose. Repositories never cloned into the workspace are refused.

Each session loads a checkout's `AGENTS.md` and repository skills once (kept through compaction): after cloning it, or before its first call on a checkout another session cloned.

### Git and session branches

- Read-only inspection never creates a branch: `git {op:"status"}` prints `## branch...upstream [ahead/behind]` and `HEAD <sha>`; `git {op:"log", limit}` (1–50) lists commits; `git {op:"show", rev?}` shows one commit's metadata, `--stat` and a bounded patch.
- The first `git commit` in a checkout creates the session branch `starkbot/<session-id>`. `git {op:"push"}` only ever pushes that branch and needs publish permission.

### Pull requests

`git commit`, `git {op:"push"}`, then `pull_request {repo, title, body?, base?, draft?}`:

- It always proposes this session's branch (`head` cannot be chosen). Omitted, `base` is the checkout's recorded default branch (from its clone; not necessarily `main`), sent explicitly; the agent passes `base` only when you name one.
- Needs publish permission (approval unless granted); unavailable in plan mode.
- Refused before the session branch exists, if it was never pushed, or while local commits are unpushed.
- Works on a hibernated workspace without waking it: the in-workspace origin and push checks are skipped (`local_check` in the result says so) and the pushed branch is proposed.
- Buildr returns an already-open pull request for the same head and base (`created: false`) instead of a duplicate, so an uncertain answer (a 5xx, including App Platform's replaced body, or a transport failure after dispatch) is settled by re-issuing the same request once, after re-checking the run's fence, authority, approval and cancellation; the result says so. Only if the re-issue is uncertain too does the call stay unresolved (see [Recovering a stuck session](#recovering-a-stuck-session)). Definite refusals (4xx, or Buildr's 502 with GitHub's reason) come back as an ordinary error result with that reason. The result carries `number`, `html_url` and `base`.

### Reviewing pull requests

- `pull_request_read {repo, number}` returns metadata, changed files with patches and the newest 50 comments, for any repository your installations reach (no clone needed). Read-only: no approval, no lease, available in plan mode. When the result is too large or Buildr capped it (100 files, 20000 characters per patch), `truncated` is true and `note` says what was left out.
- `pull_request_review {repo, number, body, comments?}` posts one review as a comment (never an approval or change request), with up to 30 inline comments `{path, line, body}` on head-side lines inside the diff. Needs publish permission. The approval card shows "Post review on <repo>#<n>", the body and each inline comment as `path:line — text`. A comment outside the diff is refused with its `path:line` and nothing is posted. The result is `{id, url}`.

### Seeing it in the UI

- The bot overview (`/bots/{bot}`) shows the workspace: status, checkouts, lease holders (linked to their sessions, with their state) and attached sessions (`GET /api/v3/bots/{bot}/workspace`).
- Session settings show the attached workspace and its checkouts (`…/sessions/{id}/checkouts`); `…/sessions/{id}/diff?repo=<owner/name|dir>` diffs one checkout.
- **Release workspace** on a session detaches it and releases its leases on clean trees (a dirty tree keeps its lease) and its `app` lease (refused while its publication is unfinished). It never deletes the workspace or its checkouts.

## Working-tree leases

A checkout's working tree is shared by all of the bot's sessions, so mutating calls (`write`, `edit`, `bash`, `build`, `test`, `serve`, `git commit`/`pull`/`push`) need the checkout's **lease**. Read tools never take it and see the current tree. Only one run executes in a workspace at a time.

### Taking a lease

- A session takes the lease when it is free or already its own.
- Another session's lease transfers only when that tree is verified clean (nothing staged, unstaged or untracked) and the holder is **idle**: no run queued, running or awaiting input, and no unresolved remote effects. Otherwise the call is refused and names the holder.
- On acquiring, the tree switches to the session's own branch. A holder whose tree was moved off its branch (for example by an interrupted switch) is switched back.
- Leases are not released when a run ends; the idle-holder rules below cover that.

### Fresh base

Taking a clean checkout's lease without a session branch there first moves the tree to the freshly fetched default branch: switch to the local default branch, fast-forward it with an authenticated `git pull` (hooks disabled), then detach at `origin/<default>`. The session's first commit creates `starkbot/<session>` from there, so its pull request never carries another session's unmerged commits.

- The result reports `checkout_synced {repo, dir, base, sha, previous}` and an event of the same name is recorded.
- If the update fails, the call is refused ("could not update <repo> to origin/<default>; retry"), nothing is written and the lease is released, so the next call syncs again.
- A returning session with its own branch gets that branch checked out instead.

### Idle holders

- When shell (`bash`, `build`, `test`, `serve`) meets an idle session's lease on another clean git checkout, the runtime releases that lease, records `checkout_lease_reclaimed {repo, dir, previous}` and continues. The holder's commits stay on its branch.
- If that checkout is dirty, shell still runs in its own checkout and nothing is taken over. Shell reaches every directory, so this is detection, not prevention: before and after the call the executor fingerprints each such checkout's uncommitted changes. Any that changed (or could not be re-read) adds a `warning` to the result naming the checkout and holder, and records `foreign_checkout_modified {repo, dir, holder, before, after}`.
- A mutating call on a dirty checkout with an idle holder asks for approval: **Take over uncommitted changes from session <id> in <repo>**. Approval re-verifies the same idle holder and fingerprint and records `checkout_adopted` with `previous: <holder>`.
- `bash`, `build`, `test` and `serve` are refused while an **active** session leases any other checkout, or while any other session leases `app`.

### Adoption of orphaned changes

A free lease on a dirty tree (uncommitted changes nobody owns, for example restored by a stale workspace checkpoint) is only taken with explicit approval: the call pauses with **Adopt uncommitted changes in <repo>**, listing the changed files (up to 200) and binding a fingerprint of HEAD, status, tracked diff and untracked contents.

- Policy and auto mode never grant adoption.
- On approval the runtime re-checks that the lease is still free and the fingerprint unchanged (otherwise "changed since you approved" and nothing is adopted), takes the lease, records `checkout_adopted` and runs the call. Its result carries `adopted_checkout` and tells the agent to review and commit or discard the changes deliberately.
- Denial leaves everything as it is.
- Adopting changes no branch or HEAD; the notice states the branch (or detached HEAD) and how far it is ahead of or behind `origin/<default>`.

### Unreconciled holders

Checkout listings (the `workspace_create` attach result, `repo_list`, `…/checkouts`, and the bot's `…/workspace`) show `lease: {session_id, holder, run_id?}` for a checkout another session holds:

| `holder` | Meaning | Blocks? |
| --- | --- | --- |
| `active` | The holder has a run queued or running, or awaiting input with nothing to reconcile (e.g. an approval) | Yes |
| `idle` | No run and no unresolved effects | No (except an idle `app` holder) |
| `unreconciled` | No run queued or running, but remote effects that could not be settled automatically, including a run paused awaiting their reconciliation; `run_id` names the run | Yes, and it never clears on its own: [recover it](#recovering-a-stuck-session) |

An ended run's unconfirmed file writes are settled automatically by reading the files back before a holder is reported `unreconciled` (see [below](#remote-execution-and-durability)). Listings and refusals tell the agent to send you to that session's **Resolve**, or to the bot's manager for **Release lease** on the bot page, never to Buildr: leases are Starkbot's. Refusals naming an active holder add that a stuck one can be released the same way.

### The unpublished `app` checkout

`app` has no git state that could prove it clean, so it behaves like a dirty checkout: a free `app` lease goes to the next mutating session, but a held one never transfers; other sessions are refused until the holder releases the workspace. An idle session's `app` lease still refuses shell everywhere. `git` there reports that it has no history until published.

## Publishing the `app` checkout

Ask the agent to create and build an app in the workspace's `app` checkout, then publish it to a **new** GitHub repository. Publication never clones over your app.

1. `github_installations {}` lists your connected destination accounts (no workspace needed). Choose the installation; the Buildr GitHub App needs **Repository creation: read/write**, and existing installations must accept the updated grant. Shell credentials or a personal token are not a fallback.
2. Attach or provision the workspace (`workspace_create`, `workspace_status`). Develop, build and test in `app` with the normal tools.
3. Review `.gitignore`, then `publication_snapshot {repo:"app"}` returns the exact candidate files, executable modes, per-file hashes and a snapshot SHA-256. Unsafe, symlinked or oversized manifests are refused.
4. `publish_repository {repo:"app", installation_id, name, visibility?, description?, commit_message, expected_snapshot}` always asks for approval (visibility defaults to **private**). The approval covers git preparation and repository creation/push and shows the source digest, destination and visibility. Denial leaves `app` unpublished and usable.
5. After approval the session takes `app`'s lease, commits on `starkbot/<session-id>`, and submits Buildr's publication API with a stable idempotency key and the exact commit SHA. It never force-pushes, resets history, reclones or deletes work. While the publication is unfinished, no other session can take `app`'s lease.
6. Only an authoritative repository ID, name, URL and verified remote SHA record the new remote on `app`, together with the publisher's branch. From then on `app` is an ordinary checkout under the lease and branch rules above.

Partial outcomes return the publication's `status`/`code` and what to do next. Fix the reported grant or access issue, then repeat **exactly the same** `publish_repository` arguments to resume the same operation. If the workspace hibernated, wake it (with approval) and wait for `workspace_status` first. An uncertain repository-creation response needs upstream reconciliation; a matching name never permits adoption or another create. Do not run `git init`, commit or push in `app` yourself before publishing: unexpected `.git` metadata is refused.

The destination can be changed with a new approval only when Buildr reports `status=failed`, `phase=preflight` and `repository_id=null` (authoritative proof nothing was created). Keep the same `expected_snapshot` and `commit_message`.

The publication journal belongs to the workspace, the publishing session and its original Buildr connection; only that session resumes it.

## Remote execution and durability

### What runs where

- Models: OpenAI Responses and Anthropic Messages streaming, with context compaction and bounded read-only research subagents (at most two model tasks at once).
- Tools: on Buildr only. A connected Buildr account is not a workspace binding: fresh conversations do not read repository files or provision compute until `workspace_create`.
- File tools reject path traversal, `.git`, symlinks and oversized files. Edits require the observed SHA-256; new files require `expected_sha256: "missing"`. Shell is deliberately broader.
- Build and test use durable Buildr job IDs and deadlines. After a server restart the runtime resumes observing the job instead of launching it again. `buildr_limits` reports the account's limits without provisioning or waking.
- Cancel stops agent work and model streaming. Buildr has no general command kill, so a remote process may keep running; unknown outcomes stay visible and block unsafe work and workspace release.
- Releasing a workspace never deletes files. Hibernation or deletion is not proof that work was saved or billing stopped.

### Indeterminate calls and retries

A mutation whose outcome is unknown (for example the connection dropped after dispatch) is **indeterminate** and never repeated automatically, with one exception:

- **File writes in a live run.** A `write`/`edit` with an unknown outcome is reconciled by reading the file back: if it holds the result, the call succeeded; if it still holds the expected original, the call is dispatched exactly once more under its compare-and-swap and read back again; anything else returns an error telling the agent to re-read the file. Each step is journaled, so an interrupted reconciliation resumes.
- A `pull_request` with an uncertain answer is re-issued once (Buildr never opens a duplicate) and settles from that answer.
- Other mutations (shell, build/test, git, push, publication) stay indeterminate.
- Effect-free Buildr requests (GETs and read-only helpers such as `read`, `glob`, `grep`, git `status`/`diff`/`log`/`show`) answered 502/503/504 are retried twice, after 1 s and 4 s. Mutations are never retried by the HTTP client.
- A Buildr deployment behind DigitalOcean App Platform gets any 5xx response replaced by App Platform's own HTML page with status 504; the original status survives only in `x-do-orig-status`. The Buildr client classifies and retries such a response by that original status and reports "App Platform replaced the response body".

### Settling an ended run

A `write`/`edit` left unresolved by a run that ended is **settled** by the same read-back, never re-dispatched: the result is `remote_finished`, `remote_not_started` or `remote_unknown_settled` (with the file's `sha256`). An unresolved `pull_request` of an ended run is settled by re-issuing it once (only while that run's initiating authority is intact). This happens automatically when another session's call meets that session's lease (shell, lease-taking calls, checkout listings), recording `file_mutation_settled` or `pull_request_settled`, and in reconcile.

On a hibernated workspace such a call settles without waking it: `remote_unknown_settled`, `sha256: null`, `reason: "workspace hibernated after the run ended"`. A hibernated workspace runs nothing, so nothing is in flight.

### Recovering a stuck session

A remote operation whose outcome Buildr never confirmed (an *unresolved operation*: a dispatched mutation with an uncertain answer, a remote job without an observed exit, a call interrupted by a run's end) is never repeated blindly. Until it is settled its session runs no new tools and keeps its checkout leases, and other sessions see it as an `unreconciled` holder. Three ways out, from most to least automatic:

1. **Reconcile** (session → Run actions → *Reconcile remote operations*; `POST /api/v3/bots/{bot}/runs/{run}/reconcile`, `starkbot reconcile RUN`; member) works on paused or ended runs. It settles from remote evidence: known Buildr jobs by their observed exit, `write`/`edit` of an ended run by reading the file back, and `pull_request` (of a paused run, or a failed/succeeded one) by re-issuing exactly its request once (a refusal is an ordinary error result; an uncertain answer leaves it unresolved). A pull request is never re-issued for a run whose cancellation was requested or while the instance's token budget is exhausted. A run paused on a pull request that this settles is queued again (`automatically_resumed: true`), like after an approval: the waiting call returns the settled result. Nothing else is relaunched; HTTP 200 is not proof of termination: only real process-exit evidence, or positive evidence a job never launched, clears its uncertainty.
2. **Resolve** (session → the *Resolve* panel above the run status, listing each unresolved operation's tool and key arguments): a member who knows what happened marks each one **Didn't happen** or **Happened**. `GET /api/v3/bots/{bot}/sessions/{session}/unresolved` lists them for anyone; `POST /api/v3/bots/{bot}/runs/{run}/resolve {"tool_call_id","outcome":"not_applied"|"applied"}` needs a member (viewers and read keys get `403`). The call completes with a result for the model: *not applied* is an error result saying you confirmed it did not happen and nothing was re-sent (`remote_not_started`); *applied* is a success by your attestation, with no result details (`remote_finished`). An `operation_resolved` event and audit entry name you. Nothing is dispatched. Once the session has nothing unresolved, its paused run (without a pending approval) is queued again; an ended run stays ended and its context carries the new result instead of the unknown one.
3. **Release lease** (bot page → Workspace → *Release lease* next to the checkout's holder; `POST /api/v3/bots/{bot}/workspace/release-lease {"dir","session_id"}`): an admin, or the bot's creator while a member, force-releases a checkout lease held by a stuck session after a confirmation. The holder's queued and awaiting runs are cancelled and a running one is asked to stop, its unresolved operations are settled as abandoned by you (`remote_unknown_settled`, `operation_abandoned` events naming you), and the lease is cleared (`checkout_lease_released` event and audit). Files are never touched: the response says whether the tree is clean, dirty (the previous holder's uncommitted changes then become an orphaned checkout, which the next session to change it must adopt with your approval) or could not be checked. `409` when the lease moved on since you looked (`session_id` is the holder you saw), or for `app` while the holder's publication is unfinished; `403` for other members and viewers. `GET /api/v3/bots/{bot}/workspace` returns `can_release_leases`.

### Durability

- The database commits domain state, command receipts and events together. Retrying a command with the same ID returns the stored result; the same ID with a different request is a conflict.
- Realtime events are replayed from the database for 7 days; older cursors must resnapshot. Presence and typing are in memory only.
- Model-facing prompts live in `agent/prompts.ron`, `backend/prompts.ron` and `buildr/prompts.ron` ([ADR 0001](adr/0001-prompts-live-in-ron-files.md)).

## Approvals and permissions

### Requested permissions and instance policy

A session requests five execution permissions. New sessions request all five unless you opt out (web session settings; CLI `--no-provision`, `--no-write`, `--no-shell`, `--no-publish`, `--no-public-preview`):

| Permission | Covers |
| --- | --- |
| provision | Creating or waking the workspace |
| write | File writes, edits, clones |
| shell | `bash`, `build`, `test`, `serve` (arbitrary remote code with network access) |
| publish | `git push`, `pull_request`, `pull_request_review` |
| public preview | Exposing a public preview |

An admin sets the instance policy (**Admin → Budget, policy & usage**, `PUT /api/v3/policy`); a fresh instance allows none of the five. A tool call runs without asking only when both the session's request **and** the instance policy allow it. Otherwise the run pauses for an **exact-action approval** of that specific call (unless auto mode covers it). Shell is broad: an approved shell command can publish through the command line, which the publish permission does not constrain.

Always asked, regardless of policy: `publish_repository`, plan review (`propose_plan`), checkout adoption, and any `bash`, `build`, `test` or `serve` call with `secrets` ([below](#secrets-in-commands)). Auto mode covers none of them.

### Deciding approvals

- Approval cards appear in the session; members and admins approve or deny them (`POST /api/v3/bots/{bot}/approvals/{id}/resolve`, `starkbot approve`).
- An approval is bound to a digest of the exact call and its target. It is re-checked when you approve and when the call runs; a changed target invalidates it.
- Approvals expire after 30 minutes (plan reviews after 7 days). An expired approval reads `expired` and the call fails with an explanation.
- A denial (optionally with a note) becomes an error result; the agent continues without the action.
- The approver's authority is re-checked when the approved call runs: if their role, account or credential changed, the approval no longer counts.

Requests are not grants: the instance policy, the user's role and credential, the token budget, Buildr funding and quotas all still apply.

### Secrets in commands

A bot can use Secrets Store entries that a user granted to it (the bot's page → **Secrets Store access**; [security.md](security.md#secrets-store)) without ever seeing their values:

- `secrets_list` (read-only) returns the granted entries' names, their `description` (the entry's `metadata.description`, if set) and whether each is `usable`. An entry is usable when its grant has scope `use`, its name is a valid environment variable name for Buildr (`^[A-Z_][A-Z0-9_]{0,63}$`, not reserved such as `PATH`, `HOME`, `LD_*`, `BASH_*`, `GIT_*`) and no other granted vault has an entry with the same name. Name entries like `DEPLOY_TOKEN` to make them usable.
- `bash`, `build`, `test` and `serve` take an optional `secrets: ["NAME", …]` (at most 32). A name that is not granted and usable is refused before anything is asked or run.
- Every such call waits for an exact-action approval; instance policy and auto mode never grant it, and plan mode refuses it. The approval card says **Uses secrets: A, B** and who owns each (the approvals list carries `binding.secrets[i].owner` `{user_id, name, email}`), and the approval binds each entry's id and version: replacing, revoking or ungranting one before the call runs invalidates the approval. Only the owner of every named secret can approve or deny it, from the browser: granting your vault lets the bot *ask* to use your secrets, and only you can approve each use. Other members, admins and API keys get 403.
- When the approved call runs, the server decrypts the entries and sends them to Buildr in the request's `env`, which exports them in the command's environment under the same names. Values must be 8–16384 bytes (at most 64 KiB together). A `serve` process keeps them until it is stopped.
- Buildr replaces each value in the command's output with `[redacted:NAME]`. The server does the same for every run of the bot and for the bot's API output (messages, traces, events, session diffs): it redacts the current value (8 bytes or longer) of every secret granted to the bot or ever used by one of its runs, so a value written into a file is still `[redacted:NAME]` when a later run reads it; event streams recompute the set for every batch, so a secret granted after you opened the stream is masked too. A tool call that contains a value is refused only when that run itself injected it; merely granted values are redacted, not refused. Redaction catches the value as written, not transformed copies (base64, split output), nor the old value of a secret that was since replaced: approve only commands you trust with the secret.
- Each injection is recorded in `secret_access_audit`: the entry, bot, run, tool call, approval and approver, and time.
