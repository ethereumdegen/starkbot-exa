# Repo model plan: bot → workspace → checkouts

Goal: a bot's Agent Chat can be told "clone ethereumdegen/reclipr into a buildr space and tell me what the latest commit did" and just do it. Measured by `evals/suites/primary-bot-coding.json` (Jev-graded against the real latest commit).

Status: Phase 1 (checkouts) implemented 2026-12-04, verified with stubbed Buildr/real Postgres tests; the live eval (`primary-bot-coding.json`) has not been run. Phases 2–3 not started. Implementation choices beyond this text: the migration also has the tenant FK `(project_id, session_id) → sessions(project_id, id)`; releasing a workspace deletes its checkout rows (audited) so the `(session_id, dir)` key does not block re-cloning into a new workspace; repository projects keep their bound repository as the default target (`repo` omitted) and `repo:"app"` selects an empty project's own directory; `publication_snapshot` takes no `repo` (always `app`); `pull`/`push` on a checkout require its session branch (created by the first commit); the approval binding gains `target` only for repository-scoped tools and `repo_clone`, so other digests are unchanged; the `skill` tool also takes `repo`; calls batched after a fresh clone wait one turn for that checkout's `AGENTS.md`.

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
| `read, glob, grep, write, edit, bash, build, test, serve, git, publication_snapshot` | unchanged | New optional `repo` (`owner/name` or checkout dir). Resolution: explicit `repo` must be a checkout of this session+workspace (or equal the legacy session repo); omitted → the single checkout if exactly one; else the legacy repo dir / empty `app` dir as today; else an error listing checkouts. Approval binding records the resolved repo/dir. |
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

- buildr: stub-Buildr tests for `github_repos` filtering/errors, `repo_clone` (fresh, already cloned, dir collision, failure records nothing, interruption indeterminate), repo resolution (none/one/many/unknown), lazy branch on first commit, push restricted to the session branch, `git log/show` read-only.
- backend (real Postgres): `session_checkouts` RLS/tenant isolation; checkout authority (a repo never cloned by this session is refused); approval binding carries the repo.
- agent: per-checkout AGENTS.md bootstrap fires once per checkout and survives compaction.
- Live: `evals/suites/primary-bot-coding.json` passes.

## Phase 2: workspace per bot

Workspace ownership moves from session to bot: `bot_workspaces(bot_id, workspace_id)`; sessions attach to the bot workspace (drop `sessions.workspace_id UNIQUE`); one active run per workspace; checkouts become bot-level (`workspace_checkouts`), sessions keep their own branches. Release/hibernate act on the bot workspace.

## Phase 3: cleanup

Remove child projects (0 in production), `projects.repo/source_kind`, `sessions.repo/branch` gating, the `''`/NULL "no repo" sentinels and empty-project special cases, `workspace_clone`; `publish_repository` publishes a checkout that has no remote (dir `app` becomes an ordinary checkout). Single `validate_repo`. Docs, tests and evals updated.
