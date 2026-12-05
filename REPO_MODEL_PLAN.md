# Repo model plan: bot → workspace → checkouts

Goal: a bot's Agent Chat can be told "clone ethereumdegen/reclipr into a buildr space and tell me what the latest commit did" and just do it. Measured by `evals/suites/examples/latest-commit.json` (Jev-graded against the real latest commit).

Status: Phase 1 (checkouts) implemented 2026-12-04, verified with stubbed Buildr/real Postgres tests; the live eval (`examples/latest-commit.json`) has not been run. Phase 1 implementation choices beyond this text: the migration also has the tenant FK `(project_id, session_id) → sessions(project_id, id)`; releasing a workspace deletes its checkout rows (audited) so the `(session_id, dir)` key does not block re-cloning into a new workspace; repository projects keep their bound repository as the default target (`repo` omitted) and `repo:"app"` selects an empty project's own directory; `publication_snapshot` takes no `repo` (always `app`); `pull`/`push` on a checkout require its session branch (created by the first commit); the approval binding gains `target` only for repository-scoped tools and `repo_clone`, so other digests are unchanged; the `skill` tool also takes `repo`; calls batched after a fresh clone wait one turn for that checkout's `AGENTS.md`. Phase 2 (workspace per bot) implemented 2026-12-04, verified with stubbed Buildr/real Postgres tests (live eval not run). Phase 2 choices beyond this text: "agent-context session" means an agent-context project with `source_kind='empty'` and an empty session repo (legacy repository projects are agent contexts too and stay dedicated); the partial unique index is `sessions(workspace_id) WHERE NOT bot_workspace`, with a new `sessions.bot_workspace` flag guarded by a trigger (a shared binding must be the agent context's bot workspace and has no session repository; a dedicated binding never takes a workspace any session shares or one in `bot_workspace_history`, the tombstones of every workspace ever recorded as a bot workspace); `publish_repository`/`publication_snapshot` are refused in a shared workspace (publish from a dedicated one; checkout publication is phase 3); a run only sees a shared workspace its pinned Buildr connection may reuse, otherwise the session appears unbound until `workspace_create` re-attaches or provisions; a bot workspace Buildr reports deleted is retired and `workspace_create` must be called again (an attach approval never provisions); `workspace_checkouts` also records `default_branch` (the clone's branch; NULL for migrated rows, then guessed as the single local non-session branch); migrated checkouts keep their cloning session as lease holder; `git push` also takes the lease; the lease never transfers while the holder has unresolved remote effects, and a free lease on a dirty tree is never taken; a holder with its own branch is switched back to it from the default or another session's branch when clean and refused on any other branch, a holder without one is switched back only off another session's branch; in a shared workspace shell tools (`bash`, `build`, `test`, `serve`) are refused while another session leases any other checkout, and the shared app directory itself is not leased (not a git checkout); release checks cleanliness only while none of the session's runs is active and refuses if a run started since; releasing a dedicated workspace still deletes its checkouts, and a dirty bot-workspace lease survives release; the bot workspace endpoint is `GET /api/v2/projects/{agent_project_id}/bot-workspace`. Phase 3 (cleanup) implemented 2026-12-04, verified with stubbed Buildr/real Postgres tests (live eval not run); the phase 1/2 notes above describe their state at the time. Phase 3 choices beyond this text: migration `0008` also refuses dedicated session workspaces and any existing `session_publications` row (both would otherwise orphan remote state), drops `projects.is_agent_context` (every project is one: `projects.bot_id` NOT NULL and unique) and `sessions.bot_workspace`, admits a session only to its project's current bot workspace, never records a tombstoned workspace again (any bot), and adds the `app` checkout of every existing bot workspace (`run_id`/`call_id` NULL); a new bot workspace's `app` checkout is recorded with it; omitted `repo` resolves to the single checkout with a remote, else to `app` when it is the only checkout; `publication_snapshot` and `publish_repository` require `repo`; the unpublished `app` checkout has no git state to prove clean, so it is treated as dirty: a free `app` lease is taken, a held one never transfers (refused naming the holder, in the tool and again in the lease compare-and-set), it is released by the holder's release-workspace unless its publication is unfinished, and, like every leased checkout, it refuses other sessions' shell tools; on success the published remote is recorded with the publisher's `starkbot/<session-id>` as the checkout's default branch and that session's branch; `session_publications` is keyed by `workspace_id` (state gains `dir`) and only its publishing session resumes it.

## Why (evidence)

- Agent Chat sessions live in the bot's agent-context project, which is always empty (`backend/src/bots.rs` create → `source_kind='empty'`); a session copies the project's repo (`api.rs` CreateSession) and can never change it (`UpdateSession` has no repo).
- `workspace_clone` takes no arguments and only clones `context.repo` (`buildr/src/tools.rs` `"workspace_clone"`); for an empty project it verifies `app/` and clones nothing.
- One repo per workspace is enforced (`buildr/src/lib.rs` `workspace_binding`: `entries.len() != 1`), although Buildr allows 10 and handles directory allocation.
- A dedicated `starkbot/` branch is created and verified even for read-only inspection.
- Live eval run 2 (2026-12-04): `github_installations → workspace_create → workspace_status → workspace_clone` all succeeded, then the agent had to ask which repo, because no tool could clone one.

## Model

| Concept | Meaning |
| --- | --- |
| Bot | Tenancy: members, provider/Buildr connections, API keys, Agent Chat sessions. Internally its agent-context project row stays the storage/RLS key. |
| Workspace | A Buildr machine bound to a session (phase 2: owned by the bot, reused across sessions; one active run at a time). |
| Checkout | A repository directory inside the workspace, cloned on demand by the agent. Buildr's `/workspaces/{id}/repos` is the physical source of truth; `session_checkouts` is the authority record. |

## Phase 1: checkouts (this change)

### Data: `backend/migrations/0006_session_checkouts.sql`

```sql
CREATE TABLE session_checkouts (
  project_id uuid NOT NULL REFERENCES projects(id),
  session_id uuid NOT NULL REFERENCES sessions(id),
  workspace_id uuid NOT NULL,
  repo text NOT NULL CHECK (repo ~ '^[A-Za-z0-9_.-]{1,100}/[A-Za-z0-9_.-]{1,100}$'),
  dir text NOT NULL CHECK (dir ~ '^[A-Za-z0-9_.-]{1,100}$' AND dir NOT IN ('.','..','app')),
  branch text CHECK (branch IS NULL OR branch = 'starkbot/' || session_id::text),
  run_id uuid NOT NULL,
  call_id text NOT NULL,
  created_at timestamptz NOT NULL DEFAULT now(),
  PRIMARY KEY (session_id, dir),
  UNIQUE (session_id, workspace_id, repo)
);
```
RLS on `project_id` exactly like `session_publications` (0002), and the same runtime-role grant loop as 0003.

### Tools (`buildr/src/tools.rs` definitions + permission mapping + execute)

| Tool | Permission | Behavior |
| --- | --- | --- |
| `github_repos {query?}` | Read, no workspace | `GET /api/v1/github/repos`; returns `[{full_name, private, installation_id, account_login, default_branch}]` filtered by case-insensitive substring on `full_name`, ≤200 entries, plus per-installation `error`s. Lets "my reclipr" resolve to `ethereumdegen/reclipr`. |
| `repo_clone {repo}` | Write (exact-action approval binding includes `repo`) | Requires a bound, ready workspace and a session with no legacy project repo (empty-project sessions; repo projects keep `workspace_clone`). Validates `owner/name`. If this session already has a checkout of `repo` in this workspace: verify origin and return `{already_cloned, repo, dir, head}`. Else choose `dir` = sanitized repo name (suffix `-2`…`-9` if Buildr already has that dir), journal the effect (`dispatching`), `POST /workspaces/{id}/clone {repo_full_name, dir, replace:false}`, verify origin with the helper, insert the `session_checkouts` row in the run's fenced transaction, return `{repo, dir, head:{sha, subject, author, date}}`. Clone failure returns the bounded Buildr result as an error and records nothing. An interruption after dispatch is indeterminate (never reclone blindly), like `workspace_clone`. |
| `repo_list {}` | Read | This session's checkouts `{repo, dir, branch}` for the bound workspace. |
| `read, glob, grep, write, edit, bash, build, test, serve, git, publication_snapshot` | unchanged | New optional `repo` (`owner/name` or checkout dir). Resolution: explicit `repo` must be a checkout of this session+workspace (or equal the legacy session repo); omitted → the single checkout if exactly one; else the legacy repo dir / empty `app` dir as today; else an error listing checkouts. Approval binding records the resolved repo/dir. A `write`/`edit` whose Buildr outcome is unknown (e.g. 502 after dispatch) is reconciled with the read-only helper `mutation_state` (journaled `reconciling`): applied → success; still the expected original → dispatched once more, then read back; else an error result to re-read the file. Read-only calls retry Buildr 502/503/504 twice (1 s, 4 s). |
| `git` | status/diff/log/show Read; commit/pull Shell; push Publish | New read ops `log {limit≤50}` and `show {rev?}` (bounded output, `--stat` plus patch truncated). On a checkout, `commit` lazily creates the session branch `starkbot/<session-id>` (helper `bind_branch`) on first commit and records it in `session_checkouts.branch`; `push` only ever pushes that branch. Read ops never create branches. |
| `workspace_clone` | unchanged | Kept for legacy repo projects only (removed in phase 3). Description says to use `repo_clone` for anything else. |

Buildr client (`buildr/src/lib.rs`): `workspace_binding`/`repo_dir` resolve a checkout dir from `session_checkouts` instead of requiring exactly one workspace repo; `check_reservation_intent` no longer blocks clones into an empty-project workspace; the helper's `verify` also returns HEAD `{sha, subject, author, date}`.

### Agent loop (`agent/src/lib.rs`)

Repository context bootstrap (AGENTS.md read and, from the abilities work, the repo skills index) is keyed by checkout (`workspace_id` + `dir`), not by workspace: after each successful `repo_clone` the loop injects the synthetic `read {repo, path:"AGENTS.md"}` (and skills list) for that checkout once. Compaction keeps the set of bootstrapped checkouts.

### Prompt (`backend/src/scheduler.rs`)

Add: to work on an existing repository, resolve it with `github_repos` (when the user says "my …", prefer their personal account), ensure a workspace (`workspace_create`, `workspace_status`), `repo_clone` it, then pass `repo` to file/shell/git tools. Read-only questions need no branch; commits go to `starkbot/<session-id>`. Report concrete evidence (SHA, files) from tool results.

### Server/UI

- `GET /sessions/{id}/checkouts` (project-scoped, read) and `?repo=` on `GET /sessions/{id}/diff`.
- Agent session settings list checkouts (repo, dir, branch) instead of the single read-only repo label.

### Tests

- buildr: stub-Buildr tests for `github_repos` filtering/errors, `repo_clone` (fresh, already cloned, dir collision, failure records nothing, interruption indeterminate), repo resolution (none/one/many/unknown), lazy branch on first commit, push restricted to the session branch, `git log/show` read-only, `write`/`edit` reconciliation after an injected 502 (applied, lost and retried once, unknown, resumed) and read retries through 503s.
- backend (real Postgres): `session_checkouts` RLS/tenant isolation; checkout authority (a repo never cloned by this session is refused); approval binding carries the repo.
- agent: per-checkout AGENTS.md bootstrap fires once per checkout and survives compaction.
- Live: `evals/suites/examples/latest-commit.json` passes.

## Phase 2: workspace per bot

Scope: agent-context sessions (Agent Chat). Legacy repo projects and child projects keep per-session workspaces until phase 3.

### Data: `0007_bot_workspaces.sql`

- `bot_workspaces(project_id PK → projects (agent context), workspace_id UNIQUE, integration_id, integration_version, created_by_session, created_at)`: one Buildr workspace per bot, owned by the Buildr connection that created it. RLS on `project_id`, runtime grants like 0006.
- `sessions.workspace_id` stops being globally unique: replace the UNIQUE constraint with a partial unique index that still applies to sessions outside agent-context projects.
- Checkouts move from session to workspace: `workspace_checkouts(project_id, workspace_id, repo, dir, created_by_session, run_id, call_id, lease_session_id, created_at)`, `PRIMARY KEY (workspace_id, dir)`, `UNIQUE (workspace_id, repo)`; per-session branches in `checkout_branches(session_id, workspace_id, dir, branch = 'starkbot/'||session_id)`. Existing `session_checkouts` rows migrate forward; then drop `session_checkouts`.

### Behavior

- `workspace_create` in an agent-context session: if the bot already has a workspace, attach this session to it (no new compute; wake under the same Provision approval if it is hibernated) and return its status and checkouts. Otherwise create it, record it in `bot_workspaces` in the fenced transaction, and attach. Funding stays pinned per run; a bot workspace created by a revoked or replaced Buildr connection is not reused across connections (create a new one).
- Every session attached to the bot workspace sees all its checkouts. `repo_clone` of a repo already checked out returns `already_cloned` without recording anything.
- **Working-tree lease.** A checkout's working tree is shared, so mutating calls (`write`, `edit`, `bash`, `build`, `test`, `serve`, `git commit`/`pull`) need the checkout's lease. A session takes it when it is free or already its own. If another session holds it, the lease transfers only when that holder's tree is clean (verified remotely, no uncommitted changes); otherwise the call fails with a message naming the holder session. On acquiring, the tree switches to the session's branch if it has one (`starkbot/<session>`), else stays on the current default-branch HEAD. Read tools never take the lease and see the current tree.
- **Orphaned checkouts.** A free lease on a dirty tree (uncommitted changes nobody owns, e.g. after Buildr restored a stale checkpoint on wake) is never taken silently, and is not a dead end either: the lease-taking call requests an exact-action approval of the dedicated `CheckoutAdoption` permission (never granted by policy, like `PlanApproval`) as a synthetic `adopt_checkout` call `<call-id>:adopt`, bound to the checkout (repo, dir, workspace), its bounded `git status` entries and a fingerprint (SHA256 of HEAD, `git status --porcelain=v1 -z`, `git diff --binary HEAD` and untracked contents) from a read-only helper. On approval the runtime re-verifies inside the fenced transaction that the lease is still free and the fingerprint unchanged (else "changed since you approved; review again", lease stays free), compare-and-sets the lease to the session, emits `checkout_adopted {repo, dir, files, previous: null}` and continues the original call, whose result carries an `adopted_checkout` notice to review the changes before committing. Denial or expiry completes the original call with an error and changes nothing. A lease held by another session is unchanged (refused, naming the holder); `app` keeps its rules.
- **Idle holders.** A session is idle when it has no run queued, running or awaiting input and no unresolved remote effects. Leases persist after runs end, but an idle holder's lease no longer blocks: (a) shell meeting an idle holder's lease on another git checkout with a verified clean tree releases it (CAS holder → NULL in the fenced transaction, idleness re-checked under the row lock, event `checkout_lease_reclaimed {repo, dir, previous}`) and continues; a dirty one does not block shell either (taking over unrelated work just to run a test elsewhere is wrong) but is watched: its changes fingerprint (read-only helper `changes` op, no transaction held across it) is taken before dispatch and again after the call ends, success or failure (for `build`/`test` the fingerprints ride in the polling checkpoint, so resumed observation compares too); a difference, or a failed re-read, appends a `warning` to the result naming the checkout and holder and records `foreign_checkout_modified {repo, dir, holder, before, after}`. **Tradeoff:** this is detection, not prevention. Shell reaches every directory of the shared workspace and cannot be sandboxed per checkout, so a command can still change an idle holder's uncommitted work; the warning makes it visible to the agent and user instead of silently mixing it into another session's changes. The alternative, refusing shell until the agent adopts the unrelated checkout, made a live eval open its PR untested. An idle holder of the unpublished `app` checkout has no git state to fingerprint, so it keeps refusing shell everywhere until it releases the workspace; active holders keep refusing shell everywhere; (b) clean-tree transfers to a mutating call require the holder to be idle (an active holder is refused, as is any `app` lease); (c) a dirty tree held by an idle session goes through the orphaned-checkout adoption approval with `previous: <holder>` ("Take over uncommitted changes from session <id> in <repo>"); approval re-verifies the same holder is still idle and the fingerprint unchanged before CAS holder → session and `checkout_adopted {previous: <holder>}`. Leases are not released at run completion: that would need a remote clean check in the scheduler's terminal path, so the lazy path covers it. Checkout listings shown to the model add `lease: {session_id, holder: active|idle}` for another session's lease, with guidance when relevant (idle holders never block, not even shell elsewhere, and their checkouts must not be modified from shell; an idle `app` holder and active holders block), so the model acts on idle holders instead of waiting for them.
- **Fresh base.** Taking a clean tree's lease without a session branch there syncs it: switch to the local default branch, Buildr `git pull` (ff-only, authenticated), helper `sync_base` detaches at `origin/<default>`; recorded as `checkout_synced` in the result and as an event. A definite failure refuses the call and releases the just-taken lease (no stale base, next call retries); an interrupted pull stays indeterminate. A session with its own branch gets it checked out. A holder without its own branch keeps its tree unless it is clean on another session's branch (then it syncs). Dirty adoption changes no branch or HEAD; its notice states branch/HEAD and ahead/behind `origin/<default>`. `git status` shows the branch header and HEAD.
- **Unreconciled holders.** A `write`/`edit` an ended run left unresolved (indeterminate after an unconfirmed dispatch) is settled by reading its file back with the helper's read-only `mutation_state`, never re-dispatched: `remote_finished`, `remote_not_started` or `remote_unknown_settled` (resolved; records the file's sha256), event `file_mutation_settled`. On a hibernated workspace it settles as `remote_unknown_settled` with `sha256: null` and `reason: "workspace hibernated after the run ended"`, without a read-back or wake (nothing runs while hibernated). The runtime does this before a call that meets an unreconciled holder's leases (no transaction across the read-back), then re-evaluates idleness; `POST /runs/{id}/reconcile` does it for that run. Listings show a holder with no active run but other unresolved effects (e.g. a remote job) as `holder: "unreconciled"` with the `run_id` to reconcile; it blocks, and the agent tells the user to reconcile instead of waiting.
- `release-workspace` detaches the session and releases its lease when the tree is clean. It never deletes the bot workspace or its checkouts. `workspace_hibernate`/`workspace_wake` act on the bot workspace.
- Run admission stays one active root run globally (today's scheduler), which already serializes a workspace; add an explicit per-workspace guard so this holds if concurrency is raised later.
- Repository context bootstrap (AGENTS.md + repo skills) happens per checkout per session: when a session first targets an existing checkout it did not clone, the loop injects that checkout's bootstrap once.
- UI: the bot page shows its workspace (status, checkouts, which session holds each lease); session settings show the attached workspace.

### Tests

Two sessions of one bot share a workspace: B attaches without provisioning and reads A's checkout; B cannot mutate while A holds a dirty lease, can after A commits (tree clean); branches stay per session; release keeps the workspace and checkouts; other bots and projects never see the workspace (RLS); the legacy per-session path is unchanged. Live: the coding eval passes twice in a row with the second run attaching to the existing workspace.

## Phase 3: cleanup

Goal: one path. Every Agent Chat session works in its bot's workspace through checkouts; no repository is pinned to a project or session.

Keep: bots, the agent-context project row as the tenancy/RLS key, memberships, invitations, API keys, integrations, tasks/boards, chat/channels, skills, todo/plan mode, publication's durable journal and safety rules.

Remove (clean cutover, no compatibility aliases):

- Child projects: `POST/GET /api/v2/bots/{id}/projects`, `starkbot_bot_projects`, the `BotProjects` UI and the bot sidebar "Projects" entry. Any route or UI that only served child projects goes too; features shared with the agent-context project stay.
- Repository pinning: `projects.repo`/`source_kind` (and the repo option of project/bot creation), `sessions.repo`/`sessions.branch`, `CreateSession.repo/branch/workspace_id`, the dedicated per-session workspace path, `workspace_clone`, `verify_workspace_branch`/reservation-intent checks, the `''`/NULL "no repo" sentinels and every empty-project special case. `validate_repo` exists once.
- The legacy `starkbot-evals run` harness (isolated repo project + workspace allocations); remote-coding evals are JSON suites (`evals/suites/examples/latest-commit.json`). `doctor`, `collaboration`, `acceptance`, `check`, `suite` stay.
- Migration `0008`: RAISES if any non-agent-context project or any project/session with a repository exists, instead of silently dropping data (production has none); otherwise drops the columns/functions above.
- Publication becomes "publish a checkout": the workspace's `app` directory is an ordinary checkout without a remote (`workspace_checkouts.repo` NULL until published). `publish_repository {repo:"app", ...}` runs under that checkout's lease in the shared bot workspace, keeps the existing journal, approval and idempotency rules, and on success records the new remote on the checkout (session branch rules then apply as for any checkout). The phase 2 refusal of publication in shared workspaces is removed.
- Prompts, README, PLAN.md, CHANGELOG, tests and evals are updated so nothing describes the removed model.
