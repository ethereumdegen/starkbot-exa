# Changelog

## Unreleased

### Project-first workspaces

- Add organization project selection before Agent/Task boards, remembered per organization. Each project owns many sessions and boards; directories and native/CLI/evaluation callers require an explicit project.
- Create projects with a name only and atomically create their same-name chat channel. Backfill project channels without merging ordinary same-name channels; retain historical boards/notes in an explicit Imported legacy boards project.
- Save draft sessions immediately and select provider/model inside the session. Keep model funding independent of optional Buildr funding; pin exact credentials and preserve revocation, approvals and unknown-outcome fences.
- Default all five requested execution permissions to on, with CLI opt-outs. Organization policy and current actor authority remain enforced; restrictive internal policy defaults and explicit Spice policies are unchanged.
- Do not advertise unavailable remote tools on provider-only turns; prevent the implicit repository-instructions read from blocking conversation before its first model response.

Verification: 69 workspace tests, 53 real-Postgres/Redis backend tests and 2 desktop transport tests passed. Actual Chrome/CLI smoke exercised name-only projects, immediate drafts, two sessions/two boards, project isolation, default requests, automatic channels, migration-preserved notes and corrected project links. The live organization evaluation passed with zero model calls. A controlled streaming-provider regression failed before and passed after the provider-only bootstrap fix; real provider/Buildr acceptance remains separate.

### Organization collaboration

- Replace the single-owner v1 control surface with organization-scoped v2 APIs, Google OIDC accounts, roles, email-bound invitations, revocable browser sessions and membership-version-bound API keys/device approval.
- Add durable Postgres commands/events/outbox and Redis-assisted WebSockets, replay/resnapshot, bounded subscriptions and temporary multiplayer presence.
- Add shared channels/replies/search and one sticky-note task model with Canvas/Kanban, assignments, checklists, comments, links and draft-preserving concurrent edits.
- Add the shared React web/Tauri interface, organization settings, session sidebar and attributed agent controls; migrate CLI, native bridge and Spice clients without v1 aliases.
- Scope execution to encrypted organization integrations and explicit projects, including empty apps; preserve workspace/branch checks, approval authority, effect journals and unknown-outcome fences.
- Admit initial instructions only at authorized first claim, retaining rejected submissions as audit rather than executable context. Keep read cursors private; forward migrations safely invalidate old leaked replay prefixes and guard/reset ambiguous derived context caches.

Verification: 65 deterministic workspace tests, 44 real-Postgres/Redis backend tests and 2 native transport tests passed. Actual two-user Chrome/CLI smoke exercised invitation, live chat, canvas drag, Kanban movement, conflict-draft preservation, issued/device keys, Redis-loss catch-up, restart durability and blocked-credential claim isolation. The real organization-evaluation command passed with zero model calls. Local identities/connections were explicit disposable fixtures, not genuine Google/model/Buildr acceptance.

Deployment: private feature cutover, not silently applied to production. Requires genuine Google credentials/callback access, restricted runtime role, private Redis and valid encryption key; live remote coding/Spice capacity and packaged desktop acceptance remain unverified.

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
