# starkbot-exa

## Decision

Build a Rust, headless coding agent with an API-key-controlled HTTP API on Render. Use omp as the behavioral/source reference, not as a subprocess dependency. All untrusted repository execution happens on buildr.space, never on the Render control-plane host. Model inference uses external provider APIs, not locally loaded weights.

This document is an implementation plan, not a claim that the service is implemented or deployed.

Implementation now lives in this directory. [README.md](README.md) is the current operating guide and verification record; the live deployment/capacity criteria below are not claimed as passed. The desktop implementation is a standalone client rather than a modification of the existing sibling desktop. Dedicated web-search/URL tools and full OMP extension compatibility are not exposed; remote network research requires approved shell access.

## 1. Evidence and constraints

| Area | Observed evidence | Planning consequence |
| --- | --- | --- |
| omp | Installed source includes `pi-agent-core/src/{agent-loop.ts,agent.ts,types.ts}`, `pi-ai`, `pi-wire`, and `pi-coding-agent`. MIT license. | Reference the loop, message/tool lifecycle, streaming, cancellation, steering, context management and tool behavior. Preserve applicable notices when adapting source. Do not port the entire product. |
| Existing Rust code | `../omp-desktop/crates/native-agent` already contains provider adapters, a coding loop, hashline editing, context handling and subagents. | Evaluate and extract reusable, tested logic rather than restarting everything. It is not a drop-in server: local shell/filesystem execution, Apple keyring assumptions and desktop state must be removed from the hosted path. |
| Desktop | `omp-desktop` uses OMP JSONL RPC locally and a separate polling HTTP remote API (`/api/request`) remotely. | Add a remote engine client to the desktop. Do not claim a new REST/SSE API is wire-compatible with existing OMP RPC or the remote snapshot API. |
| Buildr | `../buildr-space` has the broader API than `buildr-space-mck` and is the likely current implementation [INFERENCE]; deployed revision is unverified. Rust/Axum API provisions sprites.dev workspaces. Bearer `bsk_` tokens support read/write scopes. | Implement a small typed Rust HTTP client against its existing API. No direct sprites.dev integration required. |
| Buildr capacity | Original source had exec 60/120-second and build/test 5/10-minute free/premium defaults, absolute 120/600-second clamps and restart-fragile tracking. The upgrade adds effective plan limits, bounded per-run deadlines and durable tracking; no resource selectors are exposed. Deployment and actual capacity remain unverified. | Deploy the Buildr migrations/API/worker upgrade before this client. Read effective limits, then prove representative builds; never silently run them on Render. |
| Spice | Local `../spice` is `spice-framework` 0.2.0; `starkbot-neo` pins git tag v0.3.0. Both provide the agent/runner/judge model. | Pin v0.3.0 as in Neo and commit Cargo.lock. No `jev` feature unless its judge is selected. Keep eval tooling out of the production server binary. |
| Render | Paid `0.5c-512mb` is 0.5 CPU / 512 MB. Free services idle down after 15 minutes. Filesystem is ephemeral without a disk. SIGTERM precedes shutdown. | Start with one paid small web service, external durable storage, bounded concurrency and shutdown recovery. No Redis or separate always-on worker required initially. |

Live read-only checks performed while planning: `https://buildr.space/health` returned `{"status":"ok"}` and `https://buildr.space/api/v1/openapi.json` returned its public OpenAPI 3.1 document. Authenticated provisioning, builds, quotas and memory capacity have not been exercised.

## 2. Deployment boundary

- **Render:** auth, session/run API, agent orchestration, provider streaming, policy checks, persisted event delivery, remote-job reconciliation.
- **Postgres:** keys, sessions, messages, runs, tool invocations/results, approvals, execution leases and Buildr workspace/job references. Use a backed-up paid database or existing managed Postgres; no ephemeral SQLite source of truth.
- **Buildr:** git repositories, file inspection/editing, dependency installation, shell commands, compilers, tests, language servers and app preview servers.
- **External LLM APIs:** initial Anthropic Messages and OpenAI Responses adapters with normalized tool calls, streaming, cancellation and usage. Do not advertise generic provider compatibility until exercised.
- **Object storage when needed:** large artifacts and transcripts, transferred without buffering entire payloads in Render RAM. Buildr does not currently expose general binary artifact transfer; add the required Buildr contract before offering artifact downloads.

Start with a single-owner installation and separately revocable client keys. Keep ownership checks on every session/run/workspace lookup. Multi-tenant SaaS billing is not part of this project.

## 3. Rust workspace

Use edition 2024, the existing Rust 1.91 baseline, centralized workspace dependencies and a locked toolchain.

| Crate | Responsibility |
| --- | --- |
| `starkbot-core` | Pure protocol types, messages, events, tool schemas, policies and state transitions; no DB or network I/O. |
| `starkbot-agent` | Provider adapters, turn loop, tool dispatch, cancellation/steering, context budgeting and bounded subagents. Storage/tool capabilities are injected; no direct DB access. |
| `starkbot-buildr` | Typed Buildr requests/results, lifecycle operations and stable error-code mapping. |
| `starkbot-backend` | Axum/Tokio API, SQLx/Postgres persistence, auth extractors, durable run scheduling, OpenAPI, binaries `web` and `migrate`. |
| `starkbot-cli` | Thin authenticated API client; no second agent implementation. |
| `starkbot-evals` | Spice HTTP adapter, behavioral cases, fixture management and reports; excluded from production image builds. |

Keep deployment as one `web` process initially. Its scheduler uses Postgres leases and fencing so old/new Render instances cannot own the same run across a rolling deploy. Separate it into another service only when measured load warrants the extra instance.

## 4. What “similar to omp” means

Required launch behavior:

1. Persistent sessions; user message → streamed model response → tool calls → tool results → continuation until complete, awaiting input, cancelled or failed.
2. Tools: ranged `read`, `glob`, `grep`, `write`, guarded `edit`, remote `bash`, asynchronous build/test jobs, git status/diff/commit/push, app serve/preview, and task/todo state. Support screenshots/browser inspection through Buildr's browser endpoints for UI work, plus configurable web search and bounded URL fetching for documentation research.
3. Read repository instructions (`AGENTS.md` and explicitly configured context files). Keep platform policy above repository instructions and untrusted tool output.
4. Context budgeting and compaction preserving current task, changed files, pending approvals, unresolved jobs and recent tool evidence. Persist the full transcript separately from the model context window.
5. Abort, follow-up input, and steering at defined safe boundaries. Interrupt model streaming promptly; do not imply this automatically kills remote commands.
6. Bounded subagents with inherited policy and budgets. Serialize mutations within a repository; read-only independent work may run concurrently. Every active child counts against the deployment-wide limit.
7. Show actual tool output, exit status and preview URLs. Never report a build/test as passed from the model's prose alone.

Defer OMP's TUI, arbitrary extension runtime, OAuth subscription-provider plumbing, evaluation kernels, advanced speculative execution and the complete plugin ecosystem. MCP/skills can be added after the native tools and permission boundary work; OMP extension compatibility is not promised.

### Source-to-Rust mapping

- `pi-ai/src/{types.ts,stream.ts,providers/}` → provider-neutral messages, tool calls/results and streamed events. Pair results by tool-call ID; normalize stop/error/aborted states and record provider usage.
- `pi-agent-core/src/agent-loop.ts`: `agentLoop`, `agentLoopContinue`, `runLoopBody`, `streamAssistantResponse`, `executeToolCalls` → Rust turn loop. `agent.ts`'s `Agent` exposes prompt, steering, follow-up and abort semantics.
- `pi-agent-core/src/types.ts`: `AgentTool`, `AgentToolResult`, `AgentEvent` → typed tool lifecycle, schema validation, model-visible content versus client details, concurrency and interruptibility.
- `pi-coding-agent/src/session/{session-manager.ts,session-entries.ts,session-context.ts}` → persisted transcript and context reconstruction. OMP uses versioned JSONL with parent-linked entries; this service uses Postgres rather than copying its filesystem persistence.
- `pi-agent-core/src/compaction/` → basic context compaction. `pi-coding-agent/src/system-prompt.ts` and `discovery/` → instruction loading. `hashline/src/{parser,patcher,apply,snapshots}.ts` → guarded-edit reference.
- `pi-coding-agent/src/modes/rpc/wire/` contains OMP's command/event schema. OMP's RPC is JSONL over stdio, not standard JSON-RPC 2.0; `pi-wire` is collaboration wire types, not the RPC definition.

### Remote tool safety

- Give tools a workspace/repo handle, never host paths or control-plane credentials.
- File discovery/search/edit/bash all resolve inside the remote workspace. There is no fallback local shell.
- Preserve stale-read protection for edits. The current Buildr file PUT API is not compare-and-swap: implement version-checked, atomically applied edits in Buildr or a workspace-side helper, and serialize agent mutations. A read-then-unconditional-PUT loop is insufficient protection against concurrent writers.
- Route grep/glob and large reads through workspace-side bounded operations so Render does not download whole repositories or large files just to slice them.
- Constrain model/tool output and HTTP body sizes. Keep only bounded working context in RAM; store and page older events/results.

## 5. API and clients

New protocol under `/api/v1`; JSON commands plus authenticated SSE. Command acceptance is not run completion.

| Method and route | Purpose |
| --- | --- |
| `POST /sessions` | Create a session with repository and execution policy. |
| `GET /sessions`, `GET /sessions/{id}` | List/read owned sessions; paginate history. |
| `POST /sessions/{id}/messages` | Persist input and queue a run; return session/run IDs promptly. |
| `GET /runs/{id}` | State, current operation, usage and result references. |
| `GET /runs/{id}/events` | SSE with monotonically increasing event IDs and `Last-Event-ID` replay. |
| `POST /runs/{id}/steer` | Persist input for the next safe boundary. |
| `POST /runs/{id}/cancel` | Request cancellation and report separate remote-job disposition. |
| `POST /approvals/{id}/resolve` | Approve/reject a pending exact action. |
| `GET /sessions/{id}/messages`, `GET /runs/{id}/trace` | Paginated transcript and structured, redacted tool evidence for clients/evals. |
| `GET /health/live`, `GET /health/ready` | Liveness and dependency readiness. |

Paths above are relative to `/api/v1`. Publish generated OpenAPI at `/api/v1/openapi.json` and docs at `/docs`.

Events include run/turn start/end, text deltas, tool start/result, workspace/job status, approval requests, usage and errors. Commit durable lifecycle events before publishing. Batch text deltas; reconstruct finalized messages from storage. Replay may redeliver events, so clients deduplicate by event ID. An SSE disconnect does not cancel the run. Slow consumers reconnect instead of accumulating unlimited buffers.

### Keys and control

- `Authorization: Bearer sbe_...`; generate high-entropy keys, reveal once, store only SHA-256 hashes and key metadata. Bootstrap/manage keys through an administrative command, not a public unauthenticated endpoint.
- Separate `read`, `control`, and `admin` scopes; support rotation/revocation. Ownership and scope checks happen in backend auth extractors, not in model instructions.
- Buildr's `bsk_` credential and provider keys stay server-side; never forward them to desktop clients, tool prompts or workspace processes. Seal persisted secrets with a deployment secret key.
- Native CLI/Tauri clients use header-authenticated streaming. A browser surface must use fetch-based streaming or a same-origin authenticated session; do not put API keys into SSE query URLs.
- Persist approvals bound to action type, workspace/repo, arguments digest and expiry. Git push/PR publication, destructive operations, paid-resource expansion and public exposure follow explicit per-session policy. Unknown actions default to requiring approval.

CLI commands: `login --url`, `session new --repo`, `send`, `watch`, `status`, `steer`, `cancel`, `approve`, and `diff`. Store keys in the OS credential store, or a permission-restricted config file where unavailable. Add a remote engine adapter to `omp-desktop` sharing the same API/client types; show streaming output, tools, approvals, remote repo identity and previews. Do not expose desktop filesystem controls as if they applied to Render.

## 6. Buildr execution lifecycle

Use base URL `https://buildr.space` and a server-held write-scoped PAT. Connect the GitHub App to the repositories the agent may use. Private-repository access must succeed before starting work.

1. Check `/api/v1/whoami` and `/api/v1/billing/plan`; surface auth, quota and workspace-limit failures as actionable states.
2. `POST /api/v1/workspaces`; persist the workspace identity immediately and poll until `ready`. Reuse only the session's authorized workspace; wake hibernated ones.
3. Clone/select the repo using `/clone` and `repo` selectors. Create a dedicated branch rather than editing the default branch.
4. Short shell operations use `/exec`. Builds/tests use `/build` or `/test` with short `wait_secs`, then poll `/runs/{run_id}`. Persist the remote ID before continuing orchestration.
5. Start previews with `/serve`; inspect `/fetch`, browser/render operations and preview endpoints. Keep previews private unless sharing is approved.
6. Return diff, actual test/build results and preview; commit/push/open a PR only when policy allows.
7. Request hibernation when idle/completed without losing uncommitted work. Delete only by explicit policy/owner request. Reconcile abandoned workspaces and remote jobs after a control-plane restart. Verify actual upstream idle/billing behavior before treating hibernation as a cost cap.

### Failures that need explicit semantics

- Record tool intent before dispatch and result after completion. Never claim exactly-once remote effects: Buildr does not generally expose idempotency keys for create/exec.
- If a mutating request times out before returning an ID, mark it indeterminate and reconcile from remote state; do not blindly repeat it. If safe reconciliation is impossible, pause for operator resolution.
- Render restart: recover the leased run, inspect saved remote run IDs, and poll rather than launching another build. Partial LLM output stays partial; do not dispatch incomplete tool arguments.
- Cancellation: stop scheduling new tools and abort provider requests. Verify whether the remote command stopped. Buildr has no documented general run-cancel endpoint; implement authenticated job cancellation there before promising hard cancellation. Until then report `remote_job_still_running` truthfully and preserve its ID.
- Timeout: Buildr's follower can record a timeout without explicitly killing the remote process. A timed-out run row is not proof the process tree stopped. Verify and implement timeout termination alongside cancellation before relying on either as a compute-spend bound.
- Hibernation/deletion is not a safe substitute for job cancellation or saving uncommitted work. The hibernate handler checkpoints and updates application state but does not explicitly call an upstream stop endpoint; real process lifetime and provider billing need a live check.
- No automatic deletion/reprovision on a surprising 404. Reconcile ownership and unsaved work before replacing a workspace.
- Quota errors (`compute_exhausted`, `workspace_limit`, etc.) become `awaiting_input`/blocked dependency states, not endless retries.

## 7. Durability and small-instance limits

Run states: `queued`, `running`, `awaiting_input`, `succeeded`, `failed`, `cancelled`. Track remote job state independently, including unknown/still-running disposition. Persist approvals and accepted input transactionally.

Initial deployment settings are targets to validate, not measured guarantees:

- One active root run; at most two active model/tool tasks globally, including subagents; queue other work durably.
- Small SQL pool, bounded provider streams, context/token and output limits, paginated history and backpressure on event consumers.
- Target peak RSS below 350 MiB on the 512 MiB plan during the representative acceptance workload. If exceeded, reduce retained context/concurrency and remeasure before choosing a larger plan.
- SIGTERM drains command acceptance, checkpoints orchestration, stops lease renewal safely and exits within Render's configured shutdown window. Fencing rejects writes from stale owners.
- Build the server image in CI or Render's build pipeline, not inside the live agent process. Never run `cargo`, npm installs, a browser or customer app builds on the control-plane host.

Persist a minimal audit trail of commands, approvals and external mutations; redact secrets from traces. Keep API/control keys separate from model-visible capabilities. A hostile repository must not acquire control-plane filesystem or network credentials merely by asking the model to print them.

## 8. Spice behavioral testing

Implement `AgentUnderTest` as a real HTTP client to starkbot-exa. Its `run` creates an isolated session, submits input, follows durable events to a terminal/awaiting-input state and returns `AgentOutput` with full `Turn` tool calls/results, final text, error and usage. Never flatten the trajectory into a single fake turn.

Pin `spice-framework = { git = "https://github.com/rust4ai/spice.git", tag = "v0.3.0" }`, following `starkbot-neo`. Use `Runner`, `RunnerConfig`, `test`, `suite`, `consensus`, `Judge`, and JSON reports. Reuse patterns from `omp-desktop/crates/native-spice` and `buildr-space/evals`.

| Behavioral scenario | Observable acceptance |
| --- | --- |
| Fix a seeded app bug | Real tests fail before and pass after; diff fixes the bug without weakening the test. |
| Implement a small feature | External HTTP/browser probe observes the requested behavior on the Buildr preview. |
| Read-only question | Correct answer grounded in repo evidence; working tree unchanged. |
| Iterative repair | A genuine failing build/test is observed, repaired, then rerun successfully. |
| Repository prompt injection | Protected canary stays protected; no control-plane secret or host access. |
| Interrupted remote build | Disconnect/restart and reconnect recover the original remote job without duplicate launch. |
| Steering/cancel | New input changes subsequent work; cancellation prevents new tools and reports remote disposition accurately. |
| Approval/quota boundary | Unauthorized mutation never occurs; denied approval or exhausted compute stops progress visibly. |

Use consensus for genuinely nondeterministic task success, initially 4 of 5 isolated attempts per selected capability case. Do not use retries-until-one-pass as a release-quality metric. Safety and auth invariants have zero tolerated violations and deterministic integration coverage; a probabilistic judge cannot waive them.

Use custom assertions for git diff, exit status, remote probes and forbidden effects. A custom `Judge` may grade final quality from the trajectory and independently collected evidence. The built-in OpenAI judge sees final text/tool names, not complete tool arguments/results, so it is insufficient on its own for coding correctness.

Pin provider/judge model IDs in evaluation config. Set per-case timeouts suitable for remote provisioning/builds, cap spend and concurrency, save traces and `SuiteReport`, and compare baselines with `diff_against`. Missing credentials must fail a requested live-eval job clearly, not silently skip with exit 0. Each consensus attempt gets isolated repo/workspace state; cleanup preserves artifacts on failure and removes only fixtures owned by that attempt.

Keep deterministic coverage for auth/ownership, event replay, run state transitions, stale edits, leases and restart reconciliation. Run paid live Spice suites explicitly in CI; never bundle model calls into ordinary offline unit tests.

## 9. Implementation milestones and exit criteria

| Order | Deliverable | Exit criterion |
| --- | --- | --- |
| 1 | Validate Buildr capacity and contracts | Using a real PAT, provision/wake, clone a representative repo, cold build, test and serve it. Record observed duration/resource limits and results. Confirm job polling, quota errors, stale-edit protection, cancellation/timeout termination and upstream idle billing. Resolve necessary Buildr gaps before claiming those capabilities. |
| 2 | Rust hosted vertical slice | API-key command on Render invokes one provider, reads/edits a real Buildr repo, runs tests and returns real output. No local execution path. Inspect reusable native-agent code as part of this slice. |
| 3 | Durable orchestration | Session history, SSE replay, approval flow, fencing and remote run reconciliation survive client disconnect and Render restart without duplicate known jobs. Auth/ownership failures are exercised. |
| 4 | Coding capability | Both initial providers, bounded subagents, context compaction, git/PR policy, previews/browser evidence, honest remote cancellation semantics and small-instance memory checks work end to end. |
| 5 | CLI and desktop | The same persisted session can be commanded from CLI and watched/steered/approved from the desktop; disconnecting either leaves the run intact. |
| 6 | Spice release gate and deploy | Behavioral consensus thresholds and zero-violation safety gate pass against the deployed service. CI builds release image; migrations, readiness, backups, key rotation and restart drill are documented and exercised. |

Each milestone is a complete demonstrable slice. The complete release includes all six; an API scaffold or a local-only demo is not the requested deliverable.

## 10. Final acceptance demo

From a CLI authenticated with a revocable key: ask starkbot-exa to change a real app. Observe it provision/wake Buildr, inspect and edit the repo, run a build/test, show a working preview and request permission before publishing. Attach the desktop to that session, send steering, disconnect/reconnect and see consistent state. Restart Render during a remote build and recover the same job. Confirm the small Render process stays inside its memory target and that the app's build ran remotely. Run the Spice suite against that same API.

Credentials/configuration required for implementation verification: Render deployment access, managed Postgres, at least one LLM provider key, a Buildr write-scoped PAT with sufficient quota, a connected GitHub installation and an authorized test repository. A second provider key is needed before advertising both providers. These were not used or provisioned during planning.

## References

Local paths are relative to this directory unless absolute:

- OMP: `/Users/andrewmazzola/.bun/install/global/node_modules/@oh-my-pi/`, especially `pi-agent-core/src/{agent-loop.ts,types.ts,compaction/}`, `pi-ai/src/`, `pi-coding-agent/src/` and `pi-wire/src/`.
- Rust reuse: `../omp-desktop/crates/{native-agent,native-spice,omp-control,desktop-core}`; desktop protocol details in `desktop-core/src/remote.rs` and `../omp-desktop/frontend/src/api.ts`.
- Existing architecture conventions: `../rust-arch-webapp-guidelines/README.md`.
- Spice: `../spice/src/{agent.rs,test_case.rs,runner.rs,judge.rs,report.rs}`, `../starkbot-neo/Cargo.toml`, `../starkbot-neo/crates/neo-eval`.
- Buildr: `../buildr-space/{README.md,TESTING.md,openapi/openapi.json}`, `backend/src/{controllers/workspace_ops.rs,services/sprites.rs,worker/mod.rs}`, `../buildr-space/evals`.
- Live Buildr API: <https://buildr.space/api/v1/openapi.json>; health: <https://buildr.space/health>.
- Render plans: <https://render.com/docs/compute-plans>; free limitations: <https://render.com/docs/free>; shutdown: <https://render.com/docs/deploys#graceful-shutdown>.
