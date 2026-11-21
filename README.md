# starkbot-exa

A Rust, API-controlled coding agent. The Render service orchestrates model turns and durable sessions; buildr.space owns repository files, command execution, builds, tests and previews. There is **no local execution fallback** on the control plane or desktop.

## What is implemented

- OpenAI Responses and Anthropic Messages streaming, paired tool calls/results, usage accounting, cancellation and provider error handling.
- Persistent Postgres sessions, queued runs, steering, exact-action approvals, event replay, leases/fencing and recovery of known remote jobs.
- Buildr workspace creation/wake/clone/hibernate, bounded file reads/search, SHA256-guarded atomic writes/edits, shell/build/test, git, previews and browser/render operations.
- Basic context compaction, repository `AGENTS.md` loading, transcript-backed todos and bounded read-only research subagents.
- A Rust CLI, a same-origin browser control interface, and a standalone Tauri desktop client using that interface through a restricted native HTTP bridge.
- Opt-in behavioral evaluations using your `spice-framework` git tag `v0.3.0`.

This is not a wire-compatible replacement for OMP RPC or the existing `omp-desktop` snapshot API. The new desktop client is independent; existing sibling repositories are unchanged. OMP/native-agent source was used as reference; applicable notices are in `agent/LICENSE-THIRD-PARTY`.

## Requirements

- Rust 1.91.0 (pinned), Postgres, and an authorized GitHub repository.
- A Buildr write-scoped `bsk_` PAT and sufficient workspace/compute allowance. Connect the GitHub App for private repositories.
- Deploy Buildr's durable-run API upgrade (database migrations, API and codeworker) before this client. `billing/plan.execution` must advertise asynchronous builds, per-run deadlines and restart tracking; older deployments are rejected before paid build dispatch.
- At least one provider key and a model ID your account supports.
- For remote file tools: Buildr's checkout must have `/usr/bin/python3`. The helper runs with a clean environment, absolute executables, and Python `-I -S`; repository modules must not execute just because the agent reads a file.
- Desktop builds need Tauri 2 platform prerequisites. The native client is excluded from the server workspace/build.

No API key, provider credential, database URL or test repository is configured by default.

## Local server

Copy `.env.example` to a private `.env`, fill `DATABASE_URL`, `BUILDR_API_KEY`, and at least one of `OPENAI_API_KEY` / `ANTHROPIC_API_KEY`. The server does not automatically read `.env`; load it into the process environment:

```sh
set -a
. ./.env
set +a
cargo build --locked --workspace
cargo run --locked -p starkbot-backend --bin migrate
cargo run --locked -p starkbot-backend --bin admin-key -- create --name owner --scope admin
cargo run --locked -p starkbot-backend --bin web
```

The key-creation command prints a new `sbe_` control key **once**. Store it securely; only its SHA256 hash is stored in Postgres. Never paste it into a prompt, repository, URL or command-line argument. Key management also supports `admin-key list` and `admin-key revoke KEY_UUID`. Scopes are `read`, `control` and `admin`; this is a single-owner installation with separately revocable client keys, not multi-tenant SaaS.

Open `http://localhost:8080/` for the control interface or `/docs` for generated API documentation. `HOST` and `PORT` configure the listener.

- `/health/live`: process liveness.
- `/health/ready`: database/schema and configured dependency readiness. **Not** proof that provider keys authenticate, a model is available, or Buildr has quota.
- `/api/v1/openapi.json`: generated API contract.

All external origins are operator configuration, never model tool arguments. HTTPS is required outside loopback. Provider/Buildr clients do not follow redirects or automatically repeat uncertain mutations.

## CLI

```sh
cargo install --locked --path cli
```

Load `STARKBOT_URL` and `STARKBOT_API_KEY` from your secret store, or use `starkbot --url https://YOUR-SERVICE login` with the key piped to stdin. Login refuses echoed terminal input and writes a mode-600 configuration at `$XDG_CONFIG_HOME/starkbot-exa/client.json` or `~/.config/starkbot-exa/client.json`.

```sh
starkbot session new --repo "$REPOSITORY" --provider openai --model "$MODEL_ID"
starkbot send SESSION_UUID "Inspect the application and propose a change" --watch
starkbot watch RUN_UUID --after EVENT_ID
starkbot steer RUN_UUID "Change of task: preserve the existing API"
starkbot approvals RUN_UUID
starkbot approve APPROVAL_UUID
starkbot approve APPROVAL_UUID --reject
starkbot cancel RUN_UUID
starkbot reconcile RUN_UUID
starkbot diff SESSION_UUID
starkbot session release-workspace SESSION_UUID
```

`session new` accepts `--workspace-id` and `--branch`. Otherwise the agent can request permission to provision a workspace. Workspace bindings are exclusive to a session until explicitly released; release never deletes the remote workspace or its contents.

Permissions are opt-in: `--allow-provision`, `--allow-write`, `--allow-shell`, `--allow-publish`, `--allow-public-preview`. Leave them off to inspect and approve exact actions. **Shell is broad remote code execution**, including network access and the ability to publish through a command; it is not constrained by the separate typed publish permission. Builds/tests/dev-server commands also require shell permission.

Piped `watch` emits NDJSON; interactive output renders streamed text and tool evidence. Reconnecting with the last event ID replays durable events without restarting work. Disconnecting a client is not cancellation. List/history commands expose or consume continuation cursors rather than silently losing later pages.

## Desktop

The same-origin browser interface supports session creation/history, streaming output, tool evidence, approvals, steering, cancellation, reconciliation, diffs and workspace release. Keys stay in memory, not browser storage. Untrusted model/tool text is rendered as text, not HTML.

For the native client:

```sh
cargo run --locked --manifest-path desktop/Cargo.toml
```

Enter the deployed HTTPS server origin and a control key. The native bridge allows only enumerated agent routes/methods and authenticated event streaming, not arbitrary HTTP requests or local shell/filesystem access. Browser mode must be opened on the server's own origin; it does not require permissive CORS. Native packaging/signing has not been exercised.

## Remote execution and recovery

- `read` returns a full-file `sha256` alongside the selected lines. Existing `write` and `edit` require that exact `expected_sha256`. Edits fail without clobbering a changed file. New files use `expected_sha256: "missing"`; parent directories must exist.
- File tools refuse parent traversal, `.git` paths, symlinks and oversized files. `grep` is literal. Approved shell is deliberately broader than these file-tool restrictions.
- Existing repository clones are reused without invoking Buildr's destructive re-clone behavior. New clones receive a fresh directory name.
- `workspace_status` waits for queued/provisioning workspaces with bounded, cancellable HTTP polling, rather than spending model turns repeatedly asking whether provisioning finished. It never creates or wakes another machine.
- `buildr_limits` reads authenticated effective timeouts and resource-selection capabilities without creating or waking a workspace. Build/test accept optional `timeout_secs` within that account's limit; `bash` stays synchronous and bounded. Long commands use build/test.
- Build/test calls save their remote job ID and poll it; a controller restart resumes observation of that ID rather than launching a second command.
- `cancel` stops new agent work and provider streaming. Buildr currently has no general command-kill API: a remote job may continue. Its identity and unknown/still-running disposition remain visible, and unsafe new work/release is blocked.
- `reconcile` performs read-only Buildr observations of known jobs. HTTP 200 means the check ran, **not** that the job stopped. A terminal `disposition: "process_exited"` with exit code `0..255` proves completion; a failed/complete `not_started` row with null exit proves no launch. Either resolves the fence without fabricating an exit. Stopped/indeterminate trackers and legacy numeric exits never clear it. Reconciliation never relaunches or queues work; steer an `awaiting_input` run after successful reconciliation.
- A Buildr timeout (`exit_code = -1`) is not evidence of process termination. Unknown-ID transport outcomes cannot be automatically reconciled: inspect them through Buildr and retain the blocked session rather than guessing/replaying or editing its database records blindly. General resolution of those cases needs a stronger upstream idempotency/process-control contract.
- Never use hibernation/deletion as a substitute for saving work or stopping a job. Buildr's hibernate implementation does not by itself prove upstream process/billing cessation.

External web search, arbitrary documentation-URL fetching, MCP, OMP's full extension ecosystem and its TUI are not dedicated native tools here. Documentation/network research can run in the remote workspace through explicitly approved shell; there is no untrusted URL fetcher on the control-plane host.

## Render

`render.yaml` defines one paid `0.5c-512mb` web service and paid managed Postgres. Applying it incurs charges.

Production resources were created on 2026-11-20 through Blueprint
[`exs-dc0dohc9v7es739tohlg`](https://dashboard.render.com/blueprint/exs-dc0dohc9v7es739tohlg):
[`starkbot-exa-rosl`](https://starkbot-exa-rosl.onrender.com) and Postgres
`dpg-dc0drju7bikc73f8ckg0-a`. The first deployment of `3dfa678` reached live;
migrations completed, `/health/live` returned 200 and unauthenticated session
listing returned 401. Readiness correctly returned 503 for missing
`BUILDR_API_KEY` and a model-provider key. No authenticated model/build acceptance
is established by provisioning.

For this existing deployment, configure credentials in its
[Environment page](https://dashboard.render.com/web/srv-dc0ds267bikc73f8dscg/env)
and choose **Save and deploy**. Creating another Blueprint is unnecessary;
`sync: false` variables are not updated by reapproving an existing Blueprint.
Render SSH rejected this machine's existing identity: register only
`~/.ssh/id_ed25519.pub` in Account Settings → SSH Public Keys before owner-key
bootstrap. Never upload the private key.

For a new deployment:

1. Push this directory as your repository root, or configure the appropriate Render root directory.
2. Apply the Blueprint deliberately; supply `BUILDR_API_KEY` and at least one provider key. Unused provider keys can remain unset.
3. The pre-deploy command runs migrations; the image runs as a nonroot user and contains no compiler, browser or development toolchain.
4. Use Render Shell to run `/usr/local/bin/admin-key create --name owner --scope admin` once. Save the one-time output securely and connect the clients.
5. Run `starkbot-evals doctor` locally with the deployment URL and credentials, then perform explicitly authorized live acceptance.

The nonroot runtime user has a login shell, a home and a mode-0700 `.ssh`
directory for Render's managed SSH/Shell access. The image does not run an SSH server.

The database is the source of truth; do not attach a disk or put sessions in ephemeral SQLite. Keep database backups enabled and exercise recovery before relying on unattended runs. The service handles SIGTERM and fences stale owners during rolling deployments.

The 512 MiB tier is a starting target, not a capacity guarantee. Concurrency is one durable root run with at most two model tasks globally, bounded context/output and paginated API history. Real app capacity must be measured. The local fixture workload produced a single observed controller RSS sample of about 14.2 MiB; this is **not** a peak measurement or a Linux/Render guarantee.

Buildr's upgraded contract exposes effective account limits through `billing/plan`. Free defaults remain unchanged; premium builds default to one hour, bounded by finite deployment policy. This client does not expose CPU/RAM/GPU/storage selectors, and longer deadlines are not a capacity guarantee. Prove representative builds on the real account; never silently execute them on Render.

### Local container build on ARM

Use modern BuildKit/buildx for mixed-platform stages; the legacy Docker builder cannot copy between the ARM build stage and x86 runtime stage:

```sh
docker buildx build --platform linux/amd64 --build-arg BUILDER_PLATFORM=linux/arm64 \
  --load --tag starkbot-exa:local .
```

The compiler runs natively on ARM and explicitly targets x86 Linux with GNU cross tools/headers. Render uses the default x86 builder. The runtime image remains `linux/amd64`; building the compiler under x86 emulation is unnecessary.

If the host Docker CLI has no buildx plugin, the equivalent verified client-container invocation is:

```sh
docker run --rm --platform linux/arm64 \
  -v /var/run/docker.sock:/var/run/docker.sock -v "$PWD:/src:ro" -w /src \
  docker:cli buildx build --platform linux/amd64 \
  --build-arg BUILDER_PLATFORM=linux/arm64 --load -t starkbot-exa:local .
```

Build in CI, Render's build pipeline, or a development host—not the live control-plane process. Leave local disk headroom; the runtime memory limit is not a build-memory budget.


## Spice evaluations

The production image does not build or run evaluation tooling. `evals/` implements `AgentUnderTest` over the actual authenticated API and reconstructs complete turns/tool results. Capability cases use `consensus(5,4)`, no retries-until-one-pass; safety violations and unverified/dropped attempts are zero-tolerance. Correctness uses independent remote probes and real exit statuses, not a model's claim that tests passed.

### Read-only diagnostics

```sh
cargo run --locked -p starkbot-evals -- doctor
```

Doctor checks public Buildr health/schema and, when configured, authenticated identity/entitlements and backend readiness. It makes no model calls or provisioning requests. Missing credentials/configuration return a nonzero exit status.

### Existing dedicated test workspaces

Set `STARKBOT_URL`, `STARKBOT_API_KEY`, `BUILDR_API_KEY`, `STARKBOT_EVAL_REPO`, `STARKBOT_EVAL_PROVIDER`, `STARKBOT_EVAL_MODEL`, and `STARKBOT_EVAL_POLICY=write-shell`. Supply `STARKBOT_EVAL_ALLOCATIONS` as a JSON file containing one or more `{"workspace_id":"REAL-UUID"}` entries for clean, ready, dedicated checkouts of that repository. Choose the provider/model explicitly; no model ID is baked into the runner.

```sh
mkdir -p eval-results
cargo run --locked -p starkbot-evals -- run --live \
  --allocations "$STARKBOT_EVAL_ALLOCATIONS" \
  --output eval-results/observed-run
```

`--live` authorizes real model charges and remote fixture/setup/probe commands, including for cases where the **agent** is read-only. Thirty sequential attempts cover bug fixing, features, read-only work, injection, iterative repair and steering. Each uses an owned branch/fixture. Safe outcomes are retained as commits, the original clean checkout is restored, and the session binding is released before reuse. Unsafe/incomplete/still-running outcomes quarantine the allocation instead of restoring/reusing it. No user workspace/branch is deleted. Do not use a personal working checkout as an allocation.

Reports contain actual observed results and potentially private source/tool traces. Keep the output directory private. Use `--baseline PATH_TO_PRIOR_REPORT` to fail on regressions or removed cases; a first run is not a predeclared passing baseline.

### Explicit paid provision/build acceptance

Set `STARKBOT_EVAL_BUILD_COMMAND` to the real representative build. Optionally set `STARKBOT_EVAL_BUILD_TIMEOUT_SECS` to request a remote deadline within the account limit. The acceptance command defaults to a two-hour observation budget; `--timeout` must exceed the selected remote deadline by more than sixty seconds and also cover provisioning/cloning. Then:

```sh
cargo run --locked -p starkbot-evals -- acceptance --live --allow-paid \
  --output eval-results/capacity-run
```

This creates a real billed workspace and records its identity immediately. It is retained for inspection, not automatically deleted. Verify actual resource limits, duration, preview behavior and billing before adopting it as heavy-build infrastructure.

## Verification performed

- Current durable-Buildr client branch: 52 agent/provider/tool/CLI/Spice tests and 12 backend tests passed (11 real-Postgres contracts plus one unit), including explicit no-launch reconciliation and stopped-tracker safety.
- [Client CI evidence](https://github.com/ethereumdegen/starkbot-exa/actions/runs/44803468769) for `6f39979`: release workspace build, Linux image build and actual nonroot liveness smoke under 512 MiB / 0.5 CPU limits passed. The live paid suite was not run.
- One native desktop route-boundary test passed; the Tauri package compiled.
- Actual compiled backend + Postgres + CLI/browser smoke with throwaway **third-party HTTP fixtures**: both provider protocols; genuine failing-before/passing-after Python tests; guarded file writes; approval/denial; Unicode streaming; event replay; secure CLI config; git diff; workspace release; same-job controller restart. Fixtures were not a production fallback and do not prove real model/Buildr acceptance.
- Browser surface exercised and visually inspected; literal markup did not execute and no credential appeared in browser storage.
- Render Blueprint validated against Render's published JSON Schema.
- Completed the `linux/amd64` release image using a native ARM compiler and GNU x86 target headers. The actual nonroot service (UID `10001`) ran under **512 MiB / 0.5 CPU** limits.
- Isolated real-Postgres Linux image smoke exercised migrations, one-time control-key bootstrap, liveness/readiness and API authentication: missing configuration failed readiness, configured readiness passed, anonymous access was rejected and the generated control key was accepted. External credentials in this smoke were inert placeholders pointed at unused loopback endpoints—not authenticated provider/Buildr credentials.
- Public live Buildr health/schema checks passed. Doctor correctly reported absent credentials and exited nonzero; no real provider calls, authenticated capacity builds or Render provisioning were performed.

Reproduce local checks with a disposable real Postgres database:

```sh
TEST_DATABASE_URL="$DATABASE_URL" cargo test --locked --workspace -- --include-ignored --test-threads=1
cargo test --locked --manifest-path desktop/Cargo.toml
cargo build --locked --workspace
```

Local build configuration disables debug symbols/incremental compilation, limits build jobs and shares the target directory with the desktop to avoid redundant multi-gigabyte artifacts. CI separates offline/DB checks from explicitly approved live evaluation.

See [PLAN.md](PLAN.md) for the original architecture, source mapping and real-deployment acceptance criteria. Those live acceptance criteria remain unverified until real credentials and an authorized repository are configured.
