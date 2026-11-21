# Changelog

## Unreleased

- Require Buildr's durable execution contract before paid build/test dispatch; expose effective account limits through the read-only `buildr_limits` tool.
- Add optional per-run build/test deadlines and deadline-aware observation beyond the former fixed half-hour window.
- Require explicit process-exit evidence for completion, reconciliation and evaluation-workspace reuse; separately accept positive no-launch evidence without inventing an exit. Stopped trackers and legacy numeric exits remain uncertain.
- Extend opt-in live acceptance with a selected remote deadline and an independent observation budget. Live provider/capacity acceptance remains unverified.
- Provide the nonroot runtime user with a shell, home and private `.ssh` directory required by Render Shell; exercise the configured user shell and directory permissions in the small-instance image smoke.

Verification: [CI on `3dfa678`](https://github.com/ethereumdegen/starkbot-exa/actions/runs/44839421413) passed deterministic offline tests, real-Postgres consumer contracts, release builds and the nonroot Linux image smoke under 512 MiB / 0.5 CPU limits, including the configured user's shell and private SSH directory. The first Render deployment reached live; credential configuration, owner-key bootstrap and live provider/Buildr acceptance remain incomplete. See README's deployment record.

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
