# Changelog

## 0.1.0

- Added a Rust hosted coding agent with OpenAI Responses and Anthropic streaming, paired tools, context compaction, repository instructions, todos and bounded read-only subagents.
- Added Buildr-only repository execution, guarded atomic edits, recoverable builds/tests, git and preview/browser tools. Isolated Python imports; prevented destructive re-clones and false process-termination claims.
- Added authenticated Axum/Postgres sessions, durable events, exact-action approvals, scoped revocable keys, steering, cancellation, fenced recovery and evidence-based remote-job reconciliation.
- Added the Rust CLI, safe browser control surface and independent Tauri desktop client, including paginated history, reconnect and workspace-release controls.
- Added opt-in Spice consensus evaluations with isolated fixtures, independent probes, zero-tolerance safety/unverified gates and baseline regression checks.
- Added Render/Docker/CI configuration, private configuration examples and operational documentation. Disabled bulky local debug/incremental artifacts and shared build output with the desktop.

Verification: 47 agent/tool/CLI/eval tests, 11 real-Postgres/backend tests and one native desktop transport test passed. Actual local service/CLI/browser smoke exercised the coding loop, approvals, Unicode streaming/replay, same-job restart recovery, cancellation and reconciliation using controlled third-party HTTP fixtures. Public Buildr health/schema checks passed.

The `linux/amd64` release image built successfully using a pinned native ARM compiler and GNU x86 cross tools/headers. Actual nonroot runtime smoke passed under 512 MiB / 0.5 CPU limits, including isolated Postgres migrations, control-key creation, configured readiness and authenticated API access. External credential values were inert placeholders with unused loopback endpoints; this did not authenticate either external service.

Real provider/Buildr capacity, Render deployment and native packaging/signing remain unverified; no paid infrastructure was provisioned.
