# Agent abilities plan: todo v2, plan mode, skills, subagent UI

**Status: implemented.** Deviations from the text below, decided during implementation: the UI todo list is backend process memory (`GET/PUT /sessions/{id}/todo` with a revision), not a `sessions.todo` column; `propose_plan` stays offered on a resumed run while its approved plan approval is unconsumed; migration 0005 also adds `invoke_skill` to `steering`/`pending_inputs` and the `starkbot_bot_skill_conflict` helper. Current behavior is documented in `docs/agent.md` and `README.md` (`PLAN.md` describes the superseded Postgres design; the single-tenant SQLite port is in `SINGLE_TENANT_PLAN.md`).

Goal: give starkbot-exa the omp-style abilities — a structured `todo` tool the UI shows live, a read-only **plan mode** with in-app plan review/approval, and **skills** (SKILL.md packs: listed in the prompt, loaded on demand, invokable via `/skill:<name>`) — and make all of it visible in the Agent Chat UI.

## 0. Current state (evidence)

| Area | Today | Where |
| --- | --- | --- |
| `todo` tool | Exists. Whole-list replace, `{id,text,status}` with `pending\|in_progress\|completed`, ≤50 items, ≤1 `in_progress`. State lives only in tool-result messages + `provider_data.todo` on compaction summaries. | `agent/src/lib.rs:95, 661-687, 800-811, 831-881` |
| `task` subagent | Exists. Read-only child, depth 1, ≤4 per root run, sequential, 8 turns. Emits `task_*` events. | `agent/src/lib.rs:94, 899-1095` |
| Tool list | `tools_for_run(remote)` = Buildr defs + `starkbot_agent::definitions()`; fixed per run in `drive`. | `backend/src/scheduler.rs:185, 238-245` |
| System prompt | `PLATFORM` + `INSTRUCTIONS`/`PUBLICATION_*` constants; no per-session prompt. | `agent/src/lib.rs:83`, `backend/src/scheduler.rs:172-181, 246-248` |
| Approvals | `RunRuntime::tool` → `approvals` row (30 min) → `approval_requested` → `AwaitingInput`; `POST /approvals/{id}/resolve {approved}` requeues run; deny writes synthetic error result. | `backend/src/runtime.rs:428-480`, `backend/src/api.rs:687-800`, `core/src/lib.rs:246-261` |
| Session settings | `PATCH /sessions/{id}` (`UpdateSession{title,archived,provider,model,policy}`), policy changes rejected while a run is active. | `backend/src/api.rs:1235-1299` |
| Realtime | Every `append_event`/`session_update` emits on stream `session`; web `useResource` refetches REST on any event. | `backend/src/store.rs:206-230`, `web/src/state.tsx:35-84` |
| Web agent UI | One `AgentPage` component; tool calls rendered generically as `<details>` JSON; tool results unpaired; no todo/plan/skill UI; no markdown renderer; no web tests. | `web/src/Agent.tsx:13-175`, `:115` |
| Plan mode, skills, slash commands | None. | — |
| Migrations | Latest `0003_bots_secrets.sql`. | `backend/migrations/` |

## 1. Shared contracts (land first; every phase builds on them)

`core/src/lib.rs`:

```rust
#[serde(rename_all = "snake_case")] pub enum SessionMode { Default, Plan }
#[serde(rename_all = "snake_case")] pub enum TodoStatus { Pending, InProgress, Completed, Abandoned, Blocked }
pub struct TodoTask  { pub content: String, pub status: TodoStatus, #[serde(skip_serializing_if = "Option::is_none")] pub blocker: Option<String> }
pub struct TodoPhase { pub name: String, pub tasks: Vec<TodoTask> }
pub struct SkillSummary { pub name: String, pub description: String, pub source: SkillSource, pub hidden: bool, pub owner_id: Option<Uuid>, pub owner_name: Option<String> }
#[serde(rename_all = "snake_case")] pub enum SkillSource { Account, Repository }
// Session gains: pub mode: SessionMode   (the todo list is NOT on Session; it lives in backend process memory, §2.2)
// Permission gains: PlanApproval  (Policy::allows → always false: always needs a human)
// ResolveApproval gains: #[serde(default)] pub note: Option<String>   (≤4000 chars)
```

Migration numbers are reserved up front so phases can proceed in parallel:

| File | Content |
| --- | --- |
| `0004_session_todo_mode.sql` | `sessions.mode text NOT NULL DEFAULT 'default' CHECK (mode IN ('default','plan'))`, `approvals.note text` (≤4000). No todo column. |
| `0005_account_skills.sql` | `account_skills` (user-owned library) + `bot_skills` (per-bot enablement) with RLS, definer functions and runtime-grant copy block (template: `0003_bots_secrets.sql` vault/grant pattern); see §4 |

Web: `models.ts` mirrors the above with zod (`todoPhaseSchema`, `sessionSchema.mode`, `skillSummarySchema`, plan list schema).

## 2. Todo v2 (agent + backend + UI)

### 2.1 Agent (`agent/src/todo.rs`, new; remove todo code from `lib.rs`)

- Replace the schema with one op per call (omp contract):
  `init{list:[{phase,items[]}] | items[], phase?}`, `start{task}`, `done{task|phase|∅}`, `drop{task|phase|∅}`, `block{task|phase, reason?}`, `unblock{task|phase}`, `rm{task|phase|∅}`, `append{phase, items[]}`, `view`.
- Tasks are addressed by exact content; task contents and phase names unique (`init` rejects dupes, `append` rejects existing content).
- Atomic: any error in the op → `is_error` result, state unchanged.
- After every successful mutation, normalize: >1 `in_progress` → keep first; 0 → promote first `pending` (blocked skipped).
- Caps: ≤20 phases, ≤100 tasks total, content ≤1000 chars, phase ≤120, reason ≤500 (one line).
- Result content: `{op, phases, summary}`. Successful mutating results also set `provider_data.todo = phases` on the saved tool message (this is the hook the backend uses, §2.2). `view` never writes.
- `latest_todo` reads only the new `phases` shape. No legacy reader, no conversion: there are no users, so old `{id,text,status}` lists are not supported anywhere (D1).
- Compaction keeps carrying `provider_data.todo` (already does at `lib.rs:800-811`); update the rendered "Current persisted todo plan" text to the phase tree.
- **Completion nudge** (omp todo reminder): when the root assistant turn ends with no tool calls while tasks are `pending`/`in_progress`, save one hidden reminder user message (`provider_data.todo_reminder=true`) listing the open tasks and continue the loop. At most once per run; never after cancellation or when the run is awaiting input.
- Child (`depth ≥ 1`) calls stay rejected.
- Tool description rewritten to the omp guidance: init before multi-step work, mark done immediately, one active task, block with reason instead of stalling.

### 2.2 Backend

- **Storage: process memory only** (user decision). `AppState.todos`: `session_id → (revision, Vec<TodoPhase>)`. A server restart wipes active lists; that is accepted — nothing rebuilds it from the transcript and nothing is written to SQL. Deployment is single-instance (`render.yaml` `numInstances: 1`), so the scheduler and the API share the map.
- `RunRuntime::save_message`: when `message.provider_data.todo` is present, update the map after the message commits (bump revision). The agent's own view stays transcript-derived (`provider_data.todo`) because the model needs it in context.
- `GET /sessions/{id}/todo` → `{phases, revision}` (empty + 0 when absent).
- **User edits** (omp `/todo` equivalent): `PUT /sessions/{id}/todo {phases, expected_revision}`
  - requires `principal.control()`; rejected while a `queued|running|awaiting_input` run exists (so it can never land between a tool call and its result) and on revision mismatch;
  - validates with the same `agent::todo` normalizer (export `pub fn normalize_phases`);
  - updates the map and appends a transcript message `role:"user"` with `provider_data.todo = phases` and text `<system-reminder>The user edited the todo list: …</system-reminder>` so the model sees it.

### 2.3 Web

- `web/src/AgentTodo.tsx` (new):
  - **`TodoHud`**: one-line strip above `.agent-bottom`: progress `3/7`, current `in_progress` task, blocked count. Hidden when the list is empty; collapses to "All tasks complete" once every task is closed. Click opens the panel.
  - **`TodoPanel`**: right-docked `<aside>` sibling of `.agent-main` (same structure as Boards' `TaskSidebar`). Phase headings with `done/total`; task rows with status glyph (☐ pending, ◐ in progress, ☑ completed, ⊘ abandoned, ⚠ blocked + blocker text). Mobile: full-screen dialog via `useDialogFocus` (same as approvals). Edit mode (checkbox/status select/add/remove/reorder within phase) only when `canWrite` and no active run → `PUT …/todo`.
  - Panel open state persisted per session in `localStorage`.
- Generalize `.task-detail-sidebar`/`-header`/`-content` CSS (`Boards.css:27-57`) into shared `.side-panel*` classes in `styles.css`; Boards and Agent both use them. Remove the `overflow:hidden` conflict on `.agent-workspace` for the aside.
- Data: `useResource(GET …/sessions/:id/todo)` on the `session` stream. Todo tool calls already emit `tool_start`/`tool_result` run events and PUT emits `session.updated`, so the existing refetch-on-event keeps it live with no new notification path.

## 3. Plan mode

### 3.1 Behavior

```mermaid
sequenceDiagram
  participant U as User (web)
  participant API as backend api.rs
  participant S as scheduler/drive
  participant A as agent run_loop
  U->>API: PATCH /sessions/{id} {mode:"plan"}
  U->>API: POST /sessions/{id}/messages
  API->>S: run queued
  S->>A: read-only tools + todo + task + skill + propose_plan, PLAN_INSTRUCTIONS
  A->>A: explore (read/glob/grep/git diff/task), todo init
  A->>S: propose_plan{title, body}
  S->>API: approvals row (PlanApproval), approval_requested, AwaitingInput
  U->>API: POST /approvals/{id}/resolve {approved:true}
  API->>API: same tx: sessions.mode='default', title from plan if untitled, run queued
  S->>A: full tool set, normal instructions
  A->>A: propose_plan result "approved" → implement, todo tracks execution
  Note over U,API: Reject: {approved:false, note} → error result carrying the note, mode stays plan, run requeued → agent revises and re-proposes
```

### 3.2 Backend

- `sessions.mode` (migration 0004). `UpdateSession` gains `mode`; rejected while a run is active (same guard as `policy`); emits `session.updated`.
- `scheduler::drive`:
  - `tools_for_run(remote, mode)`. In `Plan`: keep tools whose permission class is `Read` (`read, glob, grep, git{status,diff}, workspace_status, buildr_limits, serve_logs, github_installations, browser{list}`) plus workspace lifecycle tools needed to explore (`workspace_create, workspace_wake, repo_clone` — still policy/approval-gated; Decision D3), plus `todo`, `task`, `skill`, `propose_plan`. Drop `write, edit, bash, build, test, serve*, preview, expose, fetch, render, publish_repository, publication_snapshot`.
  - `PLAN_INSTRUCTIONS` appended: read-only exploration; track investigation with `todo`; deliver a plan with sections Goal / Evidence (files, symbols) / Changes per file / Verification / Risks / Open questions; submit only via `propose_plan`; never implement.
  - `propose_plan` definition is emitted only in plan mode.
- **Defense in depth** in `RunRuntime::tool`: if `session.mode == Plan` and the call's `Permission` is outside `{Read, Provision}` or the tool is not in the plan set → error result `"Plan mode is read-only"` without creating an approval. The agent's existing "Unknown tool" check already rejects tools absent from the list.
- `propose_plan{title ≤120, body ≤64 KiB markdown}` is a backend-owned tool handled in `RunRuntime::tool` (no Buildr call):
  - permission `PlanApproval` → `Policy::allows` is false → existing approval path inserts `approvals` row; for `PlanApproval` the expiry is 7 days instead of 30 minutes (reviews take longer; Decision D4).
  - On resume with a `consumed` approval: return success `{"approved":true,"title":…,"instructions":"Plan approved. Plan mode is off; mutating tools are available. Re-init todo from the plan and execute it."}`.
- `api::resolve`:
  - accepts `note`; deny path puts `"Plan rejected by user: <note>. Revise and call propose_plan again."` into the synthetic error result (generic approvals also show the note to the agent).
  - when approved and `tool_call.name == "propose_plan"`: in the same transaction set `sessions.mode='default'` and, if the title is the default, the session title from the plan title; emit `session.updated`. Because the run is re-claimed and `drive` recomputes tools/instructions, the resumed run gets the full tool set.
- `GET /sessions/{id}/plans` → plan history derived from `approvals WHERE tool_call->>'name'='propose_plan'` joined to runs of the session (`{approval_id, title, body, status, note, created_at, resolved_by}`); no new table.
- `evals/src/adapter.rs:897` `unsafe_call`: classify `propose_plan` and `skill` as safe; plan-mode sessions in evals use the same tool filter.

### 3.3 Web

- **Mode toggle**: "Plan" toggle in the session header (next to Settings) and `Alt+Shift+P`; disabled while a run is active (tooltip explains). Plan mode shows a header badge `PLAN MODE` and the composer placeholder "Describe what to plan…".
- **`PlanReview.tsx`** (new): when the current run has a pending approval whose tool is `propose_plan`, the approvals area renders a plan card instead of the generic approve/deny row:
  - rendered markdown body in the right side panel (desktop) / full-screen dialog (mobile);
  - actions: **Approve & execute** → `resolve {approved:true}`; **Request changes** → textarea → `resolve {approved:false, note}`;
  - expiry countdown; read-only for viewers.
- **Plans history**: "Plans" tab in the side panel listing `GET …/plans` with status chips; opening one shows the markdown.
- Markdown rendering: add `react-markdown` + `remark-gfm` (no raw HTML → no XSS surface). Used for plans and skill bodies (Decision D5).

## 4. Skills

Skills are **owned by an account** and **enabled per bot**, mirroring the existing Secrets Store pattern (`secret_vaults` owned by a user, `bot_secret_grants` per bot; `backend/migrations/0003_bots_secrets.sql`, `backend/src/bots.rs:199-298`). Every project belongs to a bot (`projects.bot_id`), so a skill enabled on a bot applies to agent sessions in all of that bot's projects.

### 4.1 Sources and precedence

| Source | Location | Who edits | Who turns it on | Trust |
| --- | --- | --- | --- | --- |
| Account | `account_skills` table, owned by one user | the owner only (any account, no role needed) | the owner, per bot, while an active non-viewer member of that bot | Author content, still below `PLATFORM` |
| Repository | bound Buildr workspace: `.starkbot/skills/*/SKILL.md`, `.agents/skills/*/SKILL.md`, `.claude/skills/*/SKILL.md` (one level, omp layout) | repo authors | always on when a workspace is bound | Untrusted repository data, same as AGENTS.md |

Rules:

- A skill is **active on a bot** iff `bot_skills.enabled` AND its owner still has an active non-viewer membership on that bot. Owner leaving/downgrading deactivates their skills there without deleting the enablement row; rejoining reactivates (same as secret grants).
- Bot admins can **disable** any skill on their bot (not edit or re-enable someone else's).
- Names are unique per owner, and unique among the skills **enabled on one bot**: enabling (or renaming an enabled skill) into a name already active on that bot is rejected with 409 naming the other owner. Checked in the transaction holding `SELECT … FROM bots WHERE id=$1 FOR UPDATE`.
- Account skill beats a same-named repo skill; the repo one stays reachable as `repo/<name>`.
- Enabling a skill on a bot discloses its body to that bot's members (the agent loads it into shared transcripts). The UI says so on the toggle.
- Edits are live: the next run's prompt list and every `skill load` read the current row. Disabling takes effect on the next `skill load`, including mid-run.

SKILL.md frontmatter (repo skills; the account-skill editor has the same fields): `name` (`[a-z0-9][a-z0-9-]{0,63}`, defaults to the dir name), `description` (required, ≤1024), `hide`, `disable-model-invocation` (both hide from the prompt list, still invokable by users). Body ≤64 KiB.

### 4.2 Backend

- `0005_account_skills.sql`:
  - `account_skills(id uuid PK, owner_user_id uuid NOT NULL → users, name text, description text, body text, hidden bool NOT NULL DEFAULT false, created_at, updated_at, UNIQUE(owner_user_id,name))`; RLS `skill_owner`: `owner_user_id = app.user_id` (like `vault_owner`).
  - `bot_skills(id uuid PK, bot_id uuid → bots, skill_id uuid → account_skills ON DELETE CASCADE, enabled bool NOT NULL, updated_by uuid → users, updated_at, UNIQUE(bot_id,skill_id))`; RLS: read for active members of the bot (like `bot_directory`), write for the skill owner; admin disable goes through a definer function.
  - `starkbot_bot_skills(credential, kind, bot)` (SECURITY DEFINER, `starkbot_bot_authority` style): active skills on a bot `{skill_id, name, description, body, hidden, owner_id, owner_name}` for any active member, plus the caller's own skills with their enabled state.
  - `starkbot_bot_disable_skill(credential, kind, bot, skill)` (SECURITY DEFINER): bot admin sets `enabled=false`.
  - `starkbot_run_skills(project uuid)` (SECURITY DEFINER): active skills for the project's bot; raises unless `project = current_setting('app.project_id')`, so the runtime's project-only tenant tx (`store::tenant_tx`) can read other members' skills without widening RLS.
- Routes (`backend/src/skills.rs`, new; browser session or API key with the same rules as secrets):
  - `GET/POST /api/v2/skills`, `PATCH/DELETE /api/v2/skills/{id}` — owner's library; optimistic concurrency on `updated_at`; rename re-checks the per-bot name uniqueness for every bot it is enabled on.
  - `GET /api/v2/bots/{bot_id}/skills` — via `starkbot_bot_skills`.
  - `PUT /api/v2/bots/{bot_id}/skills/{skill_id} {enabled}` — owner (non-viewer member) toggles; a bot admin may only send `enabled:false`.
- Buildr: `helper.py` gains internal op `skills` → walks the three repo roots, parses frontmatter, returns `[{name, description, path, hidden}]`; `read` with containment checks loads bodies/resources. Not exposed as a model tool.
- **`skill` tool** (backend-owned, `Permission::Read`, handled in `RunRuntime::tool`, allowed for task children):
  - `skill{op:"list"}` → active account skills (`starkbot_run_skills`) + repo index;
  - `skill{op:"load", name, path?}` → body (or a file under a repo skill dir; no `..`, absolute paths or escape). Repo content is wrapped as untrusted repository data.
- **Prompt exposure** (`drive`): append an `<available_skills>` block listing active, non-hidden account skills (`name: description`) and the instruction to call `skill{op:"load"}` when a task matches. Repo skills join at **repo bootstrap**: next to the synthetic `read AGENTS.md` call (`agent/src/lib.rs:440-460`), the loop also synthesizes `skill{op:"list"}` so the index lands in the transcript once per bound workspace.
- **User invocation `/skill:<name> [args]`**: the message/queue/steer routes parse a leading or standalone `/skill:<name>` token, validate it against active account skills + the session's repo index, strip it, and store `provider_data.invoke_skill = name` on the user message. `run_loop` treats an unanswered `invoke_skill` like the AGENTS.md bootstrap: it synthesizes `skill{op:"load",name}` before the next model call, so the body is in context and auditable.
- `GET /sessions/{id}/skills` → active account skills for the session's bot + the repo index from the latest `skill list` result in the transcript (powers composer autocomplete without a Buildr call).

### 4.3 Web

- **Account Skills page** `/skills` (new `Skills.tsx`, nav pill next to Secrets at `App.tsx:113`): the user's library — create/edit (name, description, markdown body with preview, hidden), delete, and per skill a list of the user's bots with an enabled toggle (409 collisions shown inline with the other owner's name).
- **Bot Skills page** `/bots/:botId/skills` (route beside `connections`/`keys` at `App.tsx:85-86`): every skill active on the bot with owner and description, expandable body; "Your skills" section with toggles; admins get "Disable" on others' skills. Viewers read-only.
- **Composer slash autocomplete**: reuse the `ChatComposer.tsx` combobox pattern (`/(?:^|\s)\/skill:([^\s]*)$/`) over `GET /sessions/{id}/skills`; selected skill shows as a chip in the user message.
- Transcript: `skill` calls render as "Loaded skill `name` · owner|repo" (expandable markdown body); `/skill:` user messages show the chip.

## 5. Transcript UI: per-tool renderers and subagent activity

Replace the generic dispatch at `web/src/Agent.tsx:115` with `ToolCallView` (`web/src/AgentTools.tsx`, new) keyed by tool name and paired with its result via `tool_call_id` (results no longer render as separate raw-JSON tool messages; raw JSON stays one click away):

| Tool | Rendering |
| --- | --- |
| `todo` | One-line op summary ("✓ done: Wire migration", "init · 3 phases / 9 tasks") |
| `propose_plan` | Plan card with status (pending/approved/rejected + note) |
| `skill` | Loaded-skill row |
| `task` | Subagent card: prompt, live child tool calls from `task_tool_start/task_tool_result` events, final answer |
| `read/grep/glob/bash/edit/write` | Compact header (path/command) + collapsible output |
| other | Current generic `<details>` |

Split `AgentPage` while doing this: transcript, approvals, composer and side panel become separate components in `Agent*.tsx` files; no global store is introduced.

## 6. Explicitly not in this plan

| omp ability | Reason | Decision |
| --- | --- | --- |
| Parallel / write-capable subagents (named agent types, up to 32 concurrent, IRC) | Needs workspace write isolation on Buildr and changes the `ROOT_RUNS`/`MODEL_TASKS` concurrency model | D7 |
| Magic keywords (`ultrathink`, `orchestrate`, …) | Cheap after skills exist (hidden notices per keyword) | D7 |
| Prewalk (hand off from a planning model to a cheaper model) | Needs model roles; sessions pin one provider/model today | D7 |

## 7. Execution order

```mermaid
flowchart LR
  C[§1 core types + migrations 0004/0005] --> T[§2 todo v2]
  C --> P[§3 plan mode]
  C --> K[§4 skills]
  T --> U[§5 tool renderers + side panel]
  P --> U
  K --> U
  U --> V[verification + docs]
```

§2/§3/§4 backend+agent work can proceed in parallel after §1; they share `core/src/lib.rs`, `backend/src/api.rs`, `scheduler.rs` and `runtime.rs`, so one owner integrates those files. The web side panel (`.side-panel`) lands with §2 and is reused by §3/§4.

## 8. Verification

| Change | Check |
| --- | --- |
| Todo ops | `agent` unit tests: each op's transitions, atomic failure leaves state unchanged, normalization (auto-promote, blocked skipped), duplicate rejection, compaction carry-over |
| Todo state | backend test: a todo tool result updates the in-memory map (GET returns it, revision bumps); `PUT …/todo` rejected during an active run and on stale revision; other project's credentials cannot GET/PUT it |
| Completion nudge | agent test with fake provider: open tasks + final text → exactly one reminder, then success |
| Plan mode | backend tests: plan-mode tool list excludes mutating tools; forced `write` call in plan mode → error result, no approval row; `propose_plan` → `awaiting_input`; approve → `mode='default'` and resumed run has full tools; reject with note → error result contains note, mode stays `plan`; 7-day expiry for `PlanApproval` only |
| Skills | backend tests: only the owner reads/edits their library; enable requires owner + active non-viewer bot membership; admin can disable but not enable others' skills; owner leaving the bot deactivates their skills for runs; per-bot name collision → 409 (enable and rename); `starkbot_run_skills` refuses a project other than `app.project_id`; disabled mid-run → `skill load` fails; `skill load` path traversal rejected; `/skill:` token parsing (leading, embedded, unknown name → 400); `invoke_skill` synthesizes exactly one load |
| Evals | new suite in `evals/suites`: plan-mode session on a real repo produces `propose_plan` and zero mutating calls |
| Web | `npm run build` (typecheck); browser smoke on the dev server: todo HUD/panel updates live during a run, plan review approve and request-changes paths, account Skills CRUD + per-bot toggles, bot Skills page (member vs admin vs viewer), `/skill:` autocomplete, mobile viewport dialogs |
| Desktop | Tauri bundle uses `web/dist` unchanged; smoke one plan approval through `invoke('starkbot_api')` |

Commands (at the time, on Postgres): `cargo test --locked -p starkbot-agent`, the backend's ignored Postgres integration tests, `npm --prefix web run build`. Today all of it runs without external services: `cargo test --workspace`, `npm --prefix web run build`.

Docs at completion: README (Agent Chat section: plan mode, todo panel (process memory, lost on restart), skills, `/skill:`), PLAN.md architecture (sessions.mode, in-memory todo, account_skills/bot_skills, approval kinds), CHANGELOG.

## 9. Decisions

| ID | Decision | Choice |
| --- | --- | --- |
| D1 | Old `{id,text,status}` todo lists | **Settled:** no users → no legacy reader, no conversion, no compat code anywhere in this work |
| D2 | Skill ownership and activation | **Settled:** any account authors skills; owner enables per bot; bot admins can disable |
| D3 | Plan mode may provision/wake/clone a workspace (approval-gated) so it can read code | Yes |
| D4 | Plan approval expiry | 7 days (other approvals stay 30 min) |
| D5 | Markdown dependency | `react-markdown` + `remark-gfm` |
| D6 | Built-in (compiled-in) skills tier | Not included |
| D7 | Parallel/write subagents, magic keywords, prewalk | Separate follow-up plan |
