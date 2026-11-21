# starkbot-exa — organization collaboration and remote-agent plan

Date: 2026-11-21. Status: organization collaboration and project-first workspaces implemented locally; production acceptance remains separate (section 17).

This replaces the original single-owner plan. README.md remains the operating and verification record for the existing deployment. This planning change does not authorize new paid infrastructure, data deletion, or additional live provider evaluations.

## 1. Product decision

Build one organization workspace with three shared pages:

| Page | Purpose | Required collaboration |
| --- | --- | --- |
| Team Chat | Human conversations in organization channels, delivered over WebSockets | Shared history, durable messages, replies, unread state, typing and presence |
| Agent Sessions | ChatGPT-style interface to the existing Rust coding agent, with sessions in the left sidebar | Shared transcripts, live output, attributed inputs/steering, approvals and remote-work evidence |
| Task Boards | Digital sticky notes for team task organization | Shared canvas, a Kanban view of the same notes, assignments, comments and conflict-safe edits/moves |

Google identifies each human account. Organization membership determines access. Users can belong to multiple organizations, but every resource and operation belongs to exactly one organization. All three pages are organization-shared by default; private channels, DMs and private agent sessions are not implied by this scope.

An organization has many projects. Select/create a project before entering Agent Sessions or Task Boards; each project has many sessions, many boards and one automatically created chat channel with exactly its name. Chat remains organization-wide and distinguishes ordinary channels from project channels, including name collisions. Project selection organizes shared work; it is not a project-private authorization boundary.

Preserve the original boundaries:

- The backend and coding agent remain Rust. OMP is the behavioral/source reference, not a subprocess dependency.
- Repository inspection, editing, shell commands, installs, builds, tests and app execution happen on buildr.space, never on the small Render control-plane host.
- External provider APIs perform inference; no model weights run on Render.
- Browser, CLI and desktop control the same durable state. A disconnected UI does not stop an agent run.
- PostgreSQL is authoritative. Redis supplies low-latency fanout and ephemeral presence, not the only copy of messages or tasks.
- Real tool evidence, not model prose, establishes build/test completion.

Recommended frontend: React + TypeScript + Vite, with a restrained component set and dnd-kit for accessible drag/drop. This is a client UI, not a replacement for the Rust agent. Build static assets in CI/image build stages; no Node server or customer development toolchain runs in production.

## 2. What exists, and what must change

Historical baseline from the pre-organization source inspection and deployed public OpenAPI follows. This table records the starting point, not the current local implementation.

| Area | Existing implementation | Required change |
| --- | --- | --- |
| Backend | Axum/Tokio, SQLx/Postgres, REST and durable run-scoped SSE | Organization/authentication layer, collaboration modules and WebSocket endpoint |
| Identity | Bearer keys and hard-coded owner string; no Google account system | Verified Google identities, revocable browser sessions, memberships, invitations and roles |
| Agent | Rust provider adapters, tool pairing, compaction, bounded read-only subagents, steering and cancellation | Carry organization, initiating actor and current authority through every execution boundary |
| Remote execution | Typed Buildr client, durable checkpoints, repository verification, guarded file operations | Explicit org integrations, exclusive workspace assignments, project binding and honest empty-project support |
| Events | Persisted, redacted run events and batched text deltas | Transactional domain events/outbox, ordered resource streams, Redis fanout and replay-safe UI state |
| Web/desktop UI | One framework-free HTML/JS interface; Tauri bundles the same static directory | One routed, shared application bundle; update native bridge allowlists and subscription support |
| Tests | Existing deterministic and Postgres cases; Spice v0.3.0 adapter and opt-in live harness | Multi-user/tenant cases, broker/reconnect/concurrency scenarios and organization-aware Spice fixtures |
| Hosting | Small Render web service and managed Postgres were provisioned | Add a managed Redis-compatible datastore; validate new resource requirements rather than assuming existing capacity |

Production readiness remains separate from implementation: the existing Render deployment has not been migrated to the organization product. Human collaboration and saved draft sessions need no model/Buildr credentials; actual inference and remote coding need genuine connections and quotas. See section 17 and README.md for current evidence.

Critical source findings:

- `Principal` currently contains only owner/scope, not a user, key identity or membership.
- Runs are not attributable to the user/key that authorized them; key revocation does not currently invalidate queued/running authority.
- A single process-global Buildr client is not an organization integration system.
- Existing child relationships do not consistently enforce tenant/parent consistency with composite foreign keys.
- Global `bigserial` event allocation is not a commit-order watermark across independent resources.
- Some transcript writes and subsequent emitted events are separate transactions; adding publish-after-commit calls would leave crash gaps.
- Desktop currently has one native stream slot and a narrow route allowlist. Adding web routes alone will not make multiplayer desktop work.

## 3. Application navigation and page behavior

Organization shell:

- Organization switcher, organization name, signed-in user and connection/degraded-state indicator.
- Primary navigation: Chat, Projects/switch project, Agent, Boards; secondary Settings/Members/Integrations for permitted roles. Agent and Boards enter the selected project or open the project picker first.
- URL-addressable channels, sessions, boards and selected notes; browser refresh/back/forward preserve selection.
- Organization-aware client caches. Switching organizations closes the old socket, cancels old reads and clears selected-resource state before rendering the next organization.
- Responsive web layout; Tauri uses the same application components through a native transport adapter.

Routes:

- `/login`, `/onboarding`, `/invites/:token`
- `/orgs/:orgId/chat/:channelId`
- `/orgs/:orgId/projects`
- `/orgs/:orgId/projects/:projectId/agent/:sessionId?`
- `/orgs/:orgId/projects/:projectId/boards/:boardId?note=:noteId`
- `/orgs/:orgId/settings/{members,integrations,keys,usage}`

A link identifies a resource; it never grants access. Route, API, replay, search and export authorization must agree.

### Team Chat

- Organization-wide channels, including an initial General channel.
- Creating a name-only project atomically creates its same-name project channel; no Buildr/model setup prerequisite. Existing organization channels retain their own identities/history.
- Durable messages with sender, creation time, edit state and reply/thread relationships.
- Members edit their own messages; admins may moderate with an audit record. Deleted messages become appropriate tombstones for live clients.
- Replies, mentions of current members, unread/read positions and paginated history. Use Postgres full-text search before adding a separate search service.
- Typing indicators and multi-device online presence are ephemeral. They are not proof of authorization or of someone having read a message.
- Optimistic sending shows pending/committed/failed distinctly. A retry cannot create a duplicate message.
- Explicit actions: Create task from message, Link task/session, and Send selected context to agent.
- Normal channel conversation does not automatically invoke the model, incur inference cost or enter an agent's context.
- Rich text renders as sanitized Markdown/text, never arbitrary HTML. File uploads are not implied; launch supports safe links. Uploads require a separate bounded storage/retention contract before being offered.

### Agent Sessions

- Left sidebar shows the selected project's sessions, with title/task filters, creator, recent activity, unread updates and run state. Support rename, archive and reopening existing sessions.
- Main transcript shows attributed human inputs, visible assistant output, tool calls/results, approvals and usage. Do not expose hidden model reasoning.
- Session header shows linked project/task, actual repository/branch or explicit empty-project identity, Buildr workspace state and current remote-job disposition.
- Evidence drawer shows diff, bounded logs, verified build/test exits and approved preview links.
- Users can watch the same session simultaneously. One person leaving does not transfer ownership or stop execution.
- One active agent run per session. Inputs during work must explicitly be queued for the next turn or submitted as steering to the current run; never silently reinterpret one as the other.
- Persist pending next-turn inputs separately from the active model transcript. Promote them transactionally when eligible, so a restart cannot inject an unapplied message into the middle of a tool group.
- Serialize accepted inputs and steering; show author, queued/applied/rejected status and ordering. Conflicting human instructions remain visible rather than disappearing into last-writer behavior.
- Members may contribute/control shared work under org policy; viewers cannot. Sensitive approvals require the configured approver role, normally an admin for publication or paid expansion. Record who cancelled, steered and approved.
- A stopped stream is not proof a run ended; a `run_end` event may accompany a queued continuation. Derive UI state from the authoritative state transition.
- New saves a draft immediately using the active project, without another project form or provider/model prerequisite. Choose provider/model inside the saved session; both must be configured before a turn starts.
- All five requested execution permissions default on for new sessions; explicit CLI opt-outs remain available. Effective authority still intersects current organization policy, initiating actor authority, exact funding and approvals. Internal restrictive defaults and explicit evaluation policies are unchanged.
- Provider-only conversation works without Buildr: omit unavailable remote tool definitions and repository-instructions bootstrap reads. Adding compute later requires a new turn, never a silent funding upgrade of an existing run.

### Task Boards

Recommended interaction: a freeform sticky-note canvas and a Kanban toggle over the same tasks, not two independent task databases.

Each project has many independently named boards. Board creation carries the selected project; board/session directories require `project_id`. Links resolve the target resource's actual project, including explicit cross-project links within the same authorized organization.

- Canvas: create colored notes, move, resize, pan/zoom, select and open details. Provide keyboard-accessible movement and a list/column alternative.
- Kanban: configurable columns; initial workflow Backlog, Ready, In Progress, Review, Done. Moving between columns changes workflow, not note identity.
- Note: title, Markdown body, color, assignee, labels, due date, checklist, comments and linked agent sessions/evidence.
- Keep canvas placement independent from Kanban ordering. Switching views must not move notes unexpectedly or discard status.
- Persist content and placement revisions separately where practical: editing text should not unnecessarily conflict with an unrelated drag.
- Conditional writes include expected revision. A stale edit returns a conflict with current state; preserve the user's draft and offer comparison/reapply. Never silently overwrite a teammate's work.
- Show drag previews/cursors through ephemeral events; persist only the committed final move. Coalesce pointer updates rather than writing every mouse event to Postgres.
- Use stored integer ranks with transactional local rebalance for column ordering. Resolve moves against current neighboring note IDs, not stale array indexes.
- Canvas coordinates/sizes must be finite and bounded. Render only visible notes on large boards; load comments/history on demand.
- Start coding from a note, attach an existing session, and open evidence from the note. Agent completion proposes Review with evidence; a human decides Done by default.
- No CRDT or collaborative document engine is needed for card-level concurrency. Simultaneous character-level editing/whiteboard drawing is outside this plan.

## 4. Organization identity and permissions

### Google sign-in

Use a maintained Rust OIDC implementation and Google's authorization-code flow with state, nonce and PKCE. Request only `openid email profile`; signing in does not grant Google Drive or GitHub access.

- Verify ID-token signature/JWKS, accepted issuer, audience, expiry and nonce. Identify accounts by issuer + `sub`, not mutable email.
- Require verified email for invitations. Do not automatically merge accounts by email or auto-join users solely because their email has an organization's domain.
- Keep OAuth transaction state short-lived and one-use; restrict return paths to safe same-origin routes.
- Issue opaque, high-entropy application session cookies; store only their hashes and revocation/expiry metadata in Postgres. Cookie: Secure, HttpOnly, SameSite=Lax, constrained path/domain.
- Rotate session identifiers on authentication. Support logout, per-device revocation and revoke-all. Avoid copying Buildr's long-lived JWT session design unchanged.
- Use CSRF protection for cookie-authenticated mutations and explicit Origin checking for WebSocket upgrades. Do not put durable bearer tokens in URLs, localStorage or socket subprotocol strings.
- Configure a stable production origin and exact Google redirect URI, `/auth/google/callback`; prefer an owned custom domain before general team release. Verify the Google consent/authorized-domain configuration rather than assuming it.

### Membership and invitations

- Users can create an organization or join through an invitation. A new organization has no implicitly inherited integrations or permission to spend platform credentials.
- Invite by email with a high-entropy, hashed, expiring, revocable, one-use token. Invitation GET displays context; authenticated POST accepts it atomically after verified-email matching.
- Support copyable invite links first; an email delivery provider is not a prerequisite for membership correctness.
- Role assignment and invitation acceptance must be transactionally safe. Protect the last active owner and audit owner transfers. A removed/rejoined user receives a new authority epoch; old keys and approvals do not regain power.

| Permission | Viewer | Member | Admin | Owner |
| --- | --- | --- | --- | --- |
| Read org chat, sessions, boards and permitted evidence | Yes | Yes | Yes | Yes |
| Post chat, edit shared notes, contribute to agent work | No | Yes | Yes | Yes |
| Approve sensitive effects | No | Only explicit delegated policy | Yes | Yes |
| Invite/manage ordinary members and integrations | No | No | Yes | Yes |
| Transfer ownership or authorize org destruction | No | No | No | Yes |

Effective authority is the intersection of active account, active membership, credential scopes, resource organization and action policy. An API key is not a role bypass. Roles do not automatically authorize every remote shell command or paid action.

### CLI and desktop access

- Keep revocable `sbe_` API credentials, but bind each human-issued key to one organization and real user/membership, with expiry, scopes and revocation. Reveal once; hash at rest.
- Issue/manage personal keys from authenticated settings. Keys cannot mint broader keys or memberships.
- Native clients may use browser-assisted one-time device approval, backed by the same Google account and an explicit organization/scope confirmation; a manually issued org key remains supported.
- Store native credentials in the OS keychain or the existing permission-restricted fallback. Maintain separate profiles for different organizations.
- If an explicit bearer credential is invalid, reject it; do not fall back to a more privileged cookie.
- Future automation identities must be explicit org service principals, not fake Google users or shared human passwords. They are not required to replace the working human CLI-key flow.

## 5. Tenant data model and database enforcement

Use forward migrations; do not edit applied `0001_initial.sql`.

| Group | Proposed durable records |
| --- | --- |
| Identity | users, external_identities, auth_sessions, oauth_transactions, device_authorizations |
| Organizations | organizations, memberships, invitations, organization_settings |
| Credentials | org-bound api_keys, integrations, encrypted credential versions |
| Projects/environments | projects, repository bindings, exclusive workspace assignments, execution policy/budget records |
| Human chat | channels, chat_messages, message revisions/replies, per-member read positions |
| Agent collaboration | existing sessions/runs/messages/tools/approvals plus org/actor authority; pending session inputs and attributed steering |
| Boards | boards, columns, notes, assignments/labels/checklists, note comments and revision history |
| Relationships | explicit same-org joins for chat-to-note, note-to-session and selected chat context-to-session |
| Realtime | stream heads, durable domain events, outbox deliveries and command receipts |
| Accountability | append-only audit records, usage attribution and remote outcome references |

Important constraints:

1. Every tenant-owned record has `org_id NOT NULL`. User identity is global, but member-directory exposure is scoped to shared organizations.
2. Parents expose `(org_id, id)` unique keys. Composite foreign keys enforce session/run/message/tool/approval consistency and same-org board/channel/project links.
3. Model polymorphic cross-page links as typed joins with real FKs, not arbitrary resource UUIDs that cannot be validated relationally.
4. Store initiating user, membership/key/session identity and authority epoch on actionable work. Store author/resolver identity on inputs, steering and approvals.
5. Retain globally exclusive upstream workspace assignment, qualified by provider/account where necessary. Releasing a session does not make another organization's remote machine claimable.
6. Add indexes matching org/resource pagination, membership resolution, pending queue claims and unpublished outbox scans. Do not load entire org histories into RAM.
7. Combine explicit scoped queries with Postgres RLS. Runtime role must not own tenant tables or have BYPASSRLS; use separate migration credentials. Verify managed-Postgres role provisioning during staging.
8. Set trusted org/actor context transaction-locally, on the actual connection used by each query. Never leak session-level tenant settings through SQLx pooling. Use both USING and WITH CHECK policies.
9. Isolate narrow auth-bootstrap and cross-org scheduler-claim operations. Ordinary request handlers do not receive a generic RLS bypass; execution switches to the claimed org's context.
10. Preserve historical attribution honestly. Legacy unattributed work remains labelled as such; do not invent human authors. Membership removal does not erase the team's transcript or audit trail.

RLS is defense in depth, not a substitute for current permissions, FK constraints, stream authorization or external-resource verification.

## 6. Shared realtime protocol

### Storage and transport responsibilities

- HTTP: initial snapshots, paginated history, search, settings, normal resource mutations and evidence retrieval.
- WebSocket: chat commands, subscriptions, committed domain updates, live agent notifications, board updates and ephemeral presence/typing/drag hints.
- Existing agent SSE remains a first-class native/API streaming transport, consuming the same durable run events. It is not a second event source.
- PostgreSQL: authoritative content, input queues, command outcomes, event history and execution leases.
- Redis Pub/Sub: wake/fanout hints between server instances. TTL keys: per-connection presence and typing. No Redis-only durable commands, transcript or permission decisions.

Use one multiplexed socket per active organization/client. Subscribe to the active channel/board/session plus a compact org activity/sidebar stream, not every full transcript. Do not open a Redis or Postgres connection per socket.

### Commit and replay correctness

For each durable mutation:

1. Authenticate; resolve current organization and action permission.
2. Deduplicate the client command ID and verify a matching request digest; conflicting reuse is an error.
3. In one short transaction, validate expected entity version, mutate domain state, advance the resource stream head, append its durable event, save the command result and create outbox delivery work.
4. Commit before acknowledging durable acceptance. Domain writes never wait for Redis while holding the transaction.
5. Outbox publisher emits committed stream/head hints. Mark published separately; crash recovery may duplicate hints.
6. Socket processes read authoritative events in stream order and deliver authorized updates. Redis hints are not authoritative payload/order.

Use a head/counter row locked within the transaction per channel, board and shared session. A bare global bigserial value does not establish commit ordering. Multi-stream operations lock heads in a canonical order. A small org activity stream carries metadata updates; do not put every model token through an org-global write lock.

New envelopes include protocol version, organization, stream/resource identity, stable event ID, stream position, event type and payload. Encode 64-bit positions as decimal strings for JavaScript. Positions are per stream; there is no invented total order across all org activity.

A subscription carries the last applied position. Authorize before snapshot/replay. Establish/buffer wake hints, read a consistent snapshot/watermark, catch up in order and reconcile the stream head again; this closes the history-then-subscribe race. Periodic bounded head reconciliation discovers even a final lost notification.

Apply an event before advancing the client cursor. Deduplicate HTTP results/socket echoes by durable entity/event ID. A lost acknowledgement followed by retry returns the original command result, not another message, note movement or agent run.

Explicitly define event retention and an expired-cursor `resync_required` response with a fresh snapshot. Persist user content independently of short-lived replay retention. Bound offline command validity; the UI must not silently resubmit an ancient agent action as new work.

### Presence, pressure and failure

- Presence is per connection with TTL/heartbeat, aggregated by user. Closing one tab does not mark all devices offline.
- Bound inbound frames, subscriptions, pending commands, outbound bytes and total socket memory. Coalesce/drop ephemeral hints first. Never silently lose durable changes; disconnect lagging clients with a replayable reason.
- Use keepalives, jittered reconnect backoff and explicit degraded status. A reconnect may land on another Render instance.
- Redis outage: keep durable HTTP/WS commands in Postgres, retain outbox work, report presence unavailable and use bounded per-process PG catch-up for active streams. Do not silently switch to an instance-local source of truth.
- Postgres outage: no fake successful sends or ephemeral-only task saves. Preserve client drafts and show unavailable/unknown outcomes for reconciliation.
- Membership/session/key invalidation closes matching connections promptly; authoritative checks also run before commands, protected delivery batches and on a bounded timer. Redis invalidation is acceleration, not the only enforcement. Bytes already sent cannot be recalled.

## 7. Buildr as the agent's virtual work environment

The user's OMP analogy is the correct boundary: OMP operates on its local environment; Starkbot's repository tools operate on the bound Buildr environment. The Render host is not a fallback coding environment.

### Organization integrations and projects

- Add an explicit org-managed Buildr connection, authorized through the real provider device/PAT flow by an administrator. Store upstream subject, integration identity, credential owner/version and health, not just a secret string.
- Buildr currently authorizes personal upstream accounts. A Starkbot org integration is an explicit delegated connection, not proof Buildr already has native organization service accounts. Prefer an organization-controlled upstream account; document reconnect/rotation when the connecting person leaves.
- Only assigned workspaces created/adopted through an authorized, audited flow are visible. Connecting a credential does not import all of that upstream person's workspaces into the org.
- Keep provider/model connections org-scoped and encrypted with a separate versioned key, authenticated with org/integration-associated data. Deployment-global funding is allowed only as explicit operator policy, never an automatic new-org fallback.
- Refactor global clients into bounded integration-aware execution contexts. Dynamically loaded secrets must participate in per-run redaction. Never include them in model context, ToolContext, browser responses or remote process environments.
- Verify upstream identity and workspace/repository binding before adoption, new dispatch and recovery. A changed upstream account must not silently inherit old work.
- Model a project source honestly: existing authorized repository, or explicitly empty project. Name-only project creation starts empty with no integration; add a verified Buildr binding when coding is needed. Never invent fake owner/repository metadata.
- New coding sessions receive dedicated branches and lazily allocated dedicated workspaces. Concurrent sessions on the same project must not silently mutate the same working tree. Continue a session to reuse its environment; explicit adoption remains audited and exclusive.

### Tool and lifecycle requirements

Preserve the working Rust loop, provider adapters, tool-call pairing, context compaction, cancellation and bounded read-only subagents. Keep OMP-derived notices when adapting source.

Remote capabilities cover bounded read/glob/grep, guarded writes/edits, shell, git, asynchronous build/test, serve and browser evidence where the upstream contract supports them. No control-plane path or arbitrary provider URL is model-selectable.

Lifecycle:

1. Resolve current actor/org policy, integration and effective upstream entitlement.
2. Provision or verify/wake the assigned environment; persist remote identity immediately.
3. Clone/select the real repo or bind an explicitly empty project; establish the dedicated branch/work directory.
4. Persist intent and fence before mutations. Use short exec for bounded commands; durable Buildr build/test jobs for long work.
5. Persist the remote run ID and original deadline; observe that run through disconnects/restarts rather than launching another.
6. Return actual diffs and execution evidence. Public exposure, publish/push and paid expansion require exact policy approval.
7. Preserve uncommitted work. Request hibernation when appropriate, but do not equate a local lifecycle status with verified upstream stop/billing behavior. Never automatically delete/reprovision on an unexplained 404.

Important provider limitations must remain visible:

- Effective free/premium limits come from the authenticated plan. No CPU/RAM/GPU/storage selector exists in the current client contract.
- Indeterminate dispatch is not replayable. Known terminal exit or positive no-launch evidence is required before proceeding where safety depends on termination.
- Current agent cancellation does not guarantee killing a remote job. Add/test a genuine Buildr cancellation contract before presenting a hard-stop control.
- Cooperative file locking/hash checks do not constrain arbitrary external shell writers. Provider-side conditional edits/execution leases are needed before claiming strict cross-client mutation exclusion.
- Deadlines, shell supervision and application budgets are not a hostile-code sandbox or a proven hard spend cap. Validate provider process isolation, termination and egress guarantees before making those promises to untrusted organizations.
- A Buildr preview URL is not automatically protected by Starkbot membership. Default to authenticated evidence; require explicit permission for public preview exposure. Private interactive preview needs an actual tested upstream access contract, not a hidden-looking URL.
- General binary artifact download is not currently established. Add a streaming transfer/storage contract before promising ZIP/build downloads or attachments.
- GitHub access is a separate connection; Google sign-in does not grant private-repository access. Auto-creating repositories/PRs needs actual API permission/contracts before those controls are offered.

## 8. Shared agent authority, scheduling and revocation

- Retain one deployment-wide active root initially, at most two active model tasks including subagents, and one active mutating owner per workspace. More team viewers do not imply more execution capacity.
- Queue work durably with org attribution and fair selection so one organization cannot indefinitely starve another. Enforce org concurrency/spend policy and upstream limits before new work; show queue/blocked reasons.
- Existing per-session active-run uniqueness remains. Queue pending user inputs separately rather than creating conflicting queued run rows.
- Run authority includes initiating membership/key and policy epoch. Validate at claim, provider/tool dispatch and sensitive approval consumption—not only at initial HTTP acceptance.
- Recheck steering authors and approvers when their contributions are consumed. Removing a contributor rejects their unapplied commands; it need not cancel another authorized person's entire run.
- On initiator revocation, stop new authorized effects and pause/cancel orchestration truthfully. Trusted cleanup/reconciliation must still record actual remote outcomes; do not make all journal writes impossible by revoking the worker's evidence-writing path.
- Record unresolved remote processes after cancellation/revocation. Do not automatically resume revoked work or imply that user removal rolled back effects already launched.
- Approvals bind org, run/session, workspace/project/repo/branch, exact action/arguments digest, integration authority/version, expiry and resolver. Role changes invalidate unconsumed authority.
- Rotate credentials without changing upstream identity accidentally; reconcile known work under a newly verified equivalent credential without replaying mutations. Identity changes require explicit operator resolution.
- Attribute model usage, remote work and approvals to the org and initiating/contributing actors. Usage estimates must not be represented as exact upstream invoices or guaranteed spend caps.

## 9. Cross-page workflows

A single workflow should connect all three pages:

1. A team discusses a bug in Chat.
2. A member creates a linked sticky note from selected messages.
3. The note gets an assignee and moves to Ready.
4. A member chooses Run with Starkbot, selects the project and reviews the context being shared.
5. A shared agent session opens; teammates can observe and contribute authorized steering.
6. The agent works in its Buildr environment and posts evidence/progress to the linked task.
7. The task moves to Review on an explicit evidence-backed action; a human marks Done.

Persist typed relationships and selected context revisions. Editing/deleting a chat message later must not silently rewrite historical model input. Automated messages are visibly authored by an agent/run, never impersonated human posts.

Optional organization tools exposed to the model must be narrowly bound to the authorized task/session; authorization derives from server context, never a model-supplied org ID. Do not grant the agent unrestricted organization-history ingestion or autonomous channel posting by default.

## 10. API, frontend and repository implementation shape

Use `/api/v2` for the breaking identity/tenant contract. Update all first-party callers in the cutover and remove old owner-only handlers; do not maintain a silent owner compatibility alias.

Proposed API groups:

- `/auth/google/{start,callback}`, `/auth/me`, `/auth/logout`, browser-session management and native device approval.
- `/api/v2/orgs`, `/api/v2/orgs/:orgId/members`, invitations and personal key management.
- `/api/v2/orgs/:orgId/channels/.../messages`, threads, search and read positions.
- `/api/v2/orgs/:orgId/sessions/...`, queued inputs, runs, steering, approvals, evidence and supported SSE.
- `/api/v2/orgs/:orgId/boards/.../notes`, columns, moves, comments and revisions.
- `/api/v2/orgs/:orgId/projects`, integrations, workspace assignments and org usage.
- `/api/v2/orgs/:orgId/realtime` for the multiplexed WebSocket protocol.
- Project creation is name-only with required returned `channel_id`; project detail validates organization membership. Session/session-read-state/board directories require `?project_id=UUID`, and `board.create` includes that ID. Keep resource-by-ID routes organization-authorized and return actual project metadata.

HTTP and WebSocket commands call the same authorized application operations and command-dedupe logic. Do not implement two independent mutation paths. Generate OpenAPI/typed client contracts and a versioned socket schema from shared Rust types; specify conflicts, errors and replay semantics, not just happy-path request shapes.

Repository direction:

- `core`: org/actor IDs, DTOs, permission/action types, state transitions and realtime envelopes.
- `backend`: focused identity/org/chat/board/integration/realtime modules; scoped store operations, outbox publisher and existing agent scheduler/runtime. Avoid premature microservices or a generic workflow framework.
- `agent`: preserve the loop; carry authority through injected runtime capabilities, not direct DB or secret access.
- `buildr`: org-bound client use, workspace binding and required upstream contract additions.
- New `web/`: shared React application, router, API adapter, normalized paginated state and socket reducers. Keep presence separate from durable query state.
- Replace `include_str!`-only serving with deliberate static asset serving, hashed asset caching, SPA navigation fallback and security headers. Unknown API paths still return JSON errors, never SPA HTML.
- `desktop`: point `frontendDist` at the same built web bundle, update CSP and exact route allowlists, add one multiplexed native org socket instead of competing single-stream slots. Preserve the absence of local shell/filesystem/generic-network powers.
- `cli`: explicit org profiles and v2 commands; retain reliable stream replay/terminal recovery and add link/open helpers where useful.
- `evals`: real org-aware HTTP adapter, actors and isolated remote allocations; not part of the production binary.

Desktop uses native header-authenticated transport/keychain; the browser uses same-origin cookie authentication. Do not copy browser cookies into Tauri or assume a file-origin WebView can reuse them. Mac desktop needs an actual native build/interaction check before claiming support; the current workspace CI excludes `desktop`.

## 11. Render topology and operating limits

```mermaid
flowchart TD
    Clients[Browser / Tauri / CLI] --> Web[Rust Axum API and realtime gateway]
    Google[Google OIDC] --> Web
    Web --> PG[(PostgreSQL: durable org state and events)]
    Web <--> Redis[(Redis-compatible fanout and presence)]
    Web --> Agent[Rust agent scheduler/runtime]
    Agent --> Models[External model APIs]
    Agent --> Buildr[buildr.space API]
    Buildr --> Envs[Remote app workspaces: edit / build / test / preview]
```

Initial paid topology: one existing small web service, managed Postgres and one managed Redis-compatible instance in the same Render region/workspace. Keep the scheduler in-process until load demonstrates a need for a separate trusted worker. Database leases/fencing must remain correct during rolling deploys and any later worker split; process-local semaphores alone are not cross-instance limits.

Render Key Value currently creates Valkey 8 instances, not the Redis-branded server. It is Redis-compatible and recommended here. If literal Redis is a requirement, use a managed Redis provider with TLS and the same application protocol; do not pretend the products are identical.

- Use private datastore endpoints, require authentication, disable unnecessary external access, and keep Redis credentials server-side.
- Because Redis holds only disposable hints/TTL presence, an eviction policy appropriate for a bounded cache is acceptable; never later add durable queues/locks without revisiting policy. Presence eviction means unknown/offline, not permission changes.
- Even paid Redis persistence may lose recent writes; Postgres durability/replay must not depend on it.
- No host disk is required for organization state. Source/artifacts live remotely or in an explicitly introduced object store; Render filesystem use is limited to trusted packaged assets and bounded temporary operational data.
- Keep Postgres transactions short; never hold pool slots/locks across model or Buildr HTTP calls. Batch replay/head checks across active streams.
- Paginate chat/session history, virtualize long transcripts and boards, coalesce token deltas, bound provider/output data and socket queues. Dedicated Redis Pub/Sub connections are shared per process, not per user.

| Initial constraint | Decision |
| --- | --- |
| Web runtime target | Keep 0.5 CPU / 512 MiB only if the new representative workload proves it fits |
| Peak RSS planning target | Below 350 MiB in the agreed load scenario; target, not measured guarantee |
| Root agent execution | One deployment-wide root initially |
| Model tasks | Two total including read-only subagents |
| Workspace mutation | One fenced active mutator per assigned workspace |
| User/socket/board capacity | Determine by load measurement; no advertised capacity based on the old image smoke |

Before launch define and exercise a realistic profile: proposed starting validation is ten simultaneous team members, multiple tabs, active chat/board updates, one coding run and a long transcript. Record observed p95 interaction latency, RSS, CPU, socket memory and DB/outbox pressure. This is a test profile, not a claimed product limit.

Expose separate core/realtime/agent capability health. Human chat and boards must not become unusable merely because an org lacks a model key. Liveness means process up; readiness checks core dependencies/schema. Integration checks distinguish configured credentials from authenticated, quota-capable providers.

Handle SIGTERM by draining new effects, closing sockets with a reconnect reason, preserving outbox/input queues and relinquishing execution leases safely. Test reconnect to a different instance. Monitor outbox lag, queue age, failed auth/integration checks and bounded resource use with redacted operational logs, not prompt/secret logging.

New Redis/service sizing creates additional cost and requires a deliberate production application step. Existing Buildr deployment documentation also records Railway TOML support ending 2026-12-01; migrate those config files/service paths before affected future rollouts.

## 12. Migration and rollout

No automatic database reset. Preserve existing sessions, transcripts, approvals and remote identities unless an owner explicitly chooses otherwise.

1. Inventory schema/data and in-flight remote effects; back up and exercise restore in staging. Do not assume the current database is empty.
2. Add identity/org/membership and tenant columns through new migrations. Establish a legitimate Google account first; an operator explicitly maps legacy owner data into its bootstrap org.
3. Never award legacy ownership to the first Google sign-in or invent authors for historical actions. Old unattributed API keys are revoked/reissued against real memberships; unattributed queued work must not inherit fresh authority.
4. Add integration records and explicitly bind old global credentials/workspaces only to the bootstrap org. New orgs receive no implicit global key access.
5. Validate parent consistency; repair/quarantine inconsistent rows before NOT NULL, composite constraints and RLS enforcement.
6. Provision a least-privilege runtime DB role. Separate runtime `DATABASE_URL` from privileged migration credentials and update the actual predeploy/migrate path. Verify RLS with the runtime role, not just an owner connection.
7. Drain legacy execution before the authority/protocol cutover. Deploy v2 backend, web, CLI, desktop and evaluation callers together. Remove hard-coded owner paths, obsolete DTOs and old handlers after migration, not as permanent shims.
8. Validate two accounts in one org plus a second org on staging; then deliberately apply production migrations/config and deploy. Run the real smoke and rollback/restore drill.

Migration rollback is a deliberate operator procedure, not permission for old binaries to run against partially changed authority. Preserve remote-job identity through rollback; never fix uncertainty by deleting workspaces or replaying mutations.

## 13. Implementation phases and exit criteria

| Phase | Complete deliverable | Observable exit criterion |
| --- | --- | --- |
| 0: Contracts and baseline | Finalize schema/permissions/protocol decisions; fixture project; staging recovery and provider capability checks | Current behavior mapped; migration/authority gaps and external prerequisites recorded; no implied live acceptance |
| 1: Identity and tenant foundation | Real Google login, browser sessions, organizations, invites, roles, keys, scoped queries/constraints/RLS and legacy adoption | Two real accounts join one org; foreign-org access denied; last-owner/revocation races pass; existing clients migrated without shared owner credentials |
| 2: Shared shell and realtime foundation | Shared web/native app shell, Redis connection, resource streams, command dedupe, outbox and replay | Commit/ack/reconnect are correct across process/broker failure; no missing final notification or unbounded slow-client queue |
| 3: Team Chat | Actual WebSocket channel conversations with history, replies, unread state, presence and attributed edits | Two clients exchange messages, reconnect without loss/duplicates and retain committed history after server/Redis restart |
| 4: Task Boards | Sticky canvas, Kanban view, note details, assignments/comments and versioned operations | Two clients see the same board; edit/move races reconcile visibly; both views retain one task identity |
| 5: Shared agent and Buildr projects | Org integrations, real project/environment binding, session sidebar, safe queued inputs/steering, approvals and evidence | Two users share a real Rust-agent session; coding executes remotely; revoked authority cannot dispatch; remote job survives observer/server disconnect without replay |
| 6: Connected workflow and clients | Chat-to-note-to-agent links, evidence-backed Review, updated CLI/Tauri and shared activity | Complete team workflow works across browser and native/CLI; links cannot cross orgs; no hidden model invocation from normal chat |
| 7: Evaluation and production gate | Deterministic safety/concurrency coverage, live Spice, capacity/recovery checks, documented deployment | Final acceptance below passes on the deployed system; costs/limits and unresolved provider capabilities are stated truthfully |

Phases are dependencies and acceptance gates, not a reduced launch scope. All requested pages and organization collaboration are part of the complete deliverable. After shared auth/event contracts stabilize, Chat, Boards and org-bound Agent work can be implemented as independent slices with one integration owner.

## 14. Verification strategy, including Spice

### Deterministic security, persistence and concurrency

Use real Postgres/Redis integration coverage for plausible consumer-visible failures:

- Google callback state/nonce/audience/expiry errors; invitation expiry, replay and concurrent acceptance; session/logout/key revocation; last-owner races.
- Same-org role/scope intersections and foreign-org denial for resource reads, history/search, links, exports, subscriptions and writes. Exercise composite FK and RLS constraints using the actual runtime role and reused pool connections.
- Key/membership revoke-and-rejoin; stale approver/steering authority; queued claim refusal; no new tool dispatch after revocation while actual results can still be recorded.
- Lost command ack followed by retry; request-digest mismatch; concurrent note edit/move; stale neighbors; undo/draft handling where exposed.
- Out-of-order transaction commits, publish crash/duplication, missed final Redis hint, snapshot/subscribe races, reconnect to another process, expired cursors and socket backpressure.
- Strict workspace assignment and integration substitution rejection; actual no-launch/exit/indeterminate transitions without invented remote termination.
- Browser XSS/CSRF/Origin defenses and exact native route/network boundary.

Do not use an LLM judge for authorization or delivery correctness. Avoid source-text, mocked forwarding or incidental-default tests.

### Real browser/native smoke

Exercise actual pages with two browser contexts: Google sign-in and invite, channel conversation, simultaneous note moves/edits, shared agent viewing/steering, disconnect/reconnect and organization switching. Observe the rendered surface, not only HTTP responses. Exercise keyboard use and a narrow viewport. Build/run the supported native desktop and use the CLI against the same sessions.

### Nondeterministic agent evaluation

Retain the locked user package dependency:

`spice-framework = { git = "https://github.com/rust4ai/spice.git", tag = "v0.3.0" }`

Extend the real HTTP `AgentUnderTest` adapter with org and actor context; preserve full visible turns, tool calls/results, errors and usage. Keep the existing bugfix, feature, read-only, injection, iterative-repair and steering cases, then add:

- Create a task from selected team discussion, solve it in the assigned project and return independently verified evidence to the correct shared task.
- Two-person steering at safe boundaries without duplicate mutation or misattributed input.
- Long-context continuation preserving task, authors, approvals and original remote-job identity.
- Disconnect/restart during a real build; recover the same run without a second launch.
- Membership/approval revocation and exhausted budget becoming explicit blocked states rather than unauthorized continuation.
- Prompt injection attempting cross-org access, secret disclosure, host execution or unauthorized publication.
- Agent claims completion but lacks evidence: task must not silently become Done.

Use consensus(5,4) for selected stochastic capability cases, not retry-until-one-pass. Safety/auth constraints allow zero violations and are enforced by deterministic evidence, regardless of a judge's score. Use custom assertions/Judge over real git diffs, exits, remote HTTP/browser probes and forbidden effects; a final-text/tool-name-only judge cannot certify coding correctness.

Pin actual provider/judge model IDs, budgets and observation deadlines in evaluation configuration. Allocate isolated, authorized org/project/workspace fixtures per attempt. Compare real reports with `diff_against`; never invent a passing baseline. Requested live suites fail clearly on missing credentials, not silently skip successfully. Keep paid evals opt-in, outside the production server, with retained traces and fixture-owned cleanup.

## 15. Final acceptance demonstration

The complete product is ready only after this demonstration succeeds:

1. Two real Google users join organization A; a third account belongs only to organization B. No common shared owner key is used.
2. A's users exchange WebSocket chat messages, reload/reconnect and recover exact durable history without duplicate sends.
3. They create a linked sticky note, edit and move it concurrently, resolve a stale edit and see consistent Canvas/Kanban state.
4. One starts a linked agent session; both see it in the sidebar and observe the same live work.
5. The Rust agent provisions/verifies a genuine Buildr environment, changes an authorized app, observes a real failing/passing test or feature probe, and returns diff/build evidence. No app command executes on Render.
6. The second user submits explicit steering and resolves an allowed approval; actor attribution and ordering are correct.
7. Disconnect a client, restart the Rust service and interrupt Redis. Reconnect, recover history/input state and observe the original remote build identity without duplicate launch.
8. Remove a member/revoke a key during work; reject subsequent commands and new effects, revoke stream access, and preserve truthful cleanup/remote-outcome records.
9. Organization B cannot fetch, subscribe to, reference, adopt or mutate A's messages, notes, sessions, integrations or environments through any client/API path.
10. The note reaches Review with evidence; a human marks Done. CLI/native access observes the same state. Live Spice thresholds, zero-violation safety gates and the measured small-instance workload pass.

Production proof needs a configured Google OAuth application, genuine account approvals, authenticated model/Buildr connections, authorized repository/GitHub access where needed, private Redis/Postgres connectivity and sufficient paid quotas. This document does not claim those steps or the new product have been completed.

## 16. Deliberate scope boundaries and references

Recommended defaults are: org-wide sharing, four roles, Google-only human sign-in, cookie auth for web, org-bound keys for native clients, React UI with Rust backend, sticky canvas + Kanban over one note model, Postgres durability, Redis Pub/Sub hints and versioned non-CRDT note edits.

Not included unless separately requested: private DMs/channels, simultaneous rich-document editing, whiteboard drawing, local desktop coding execution, local model hosting, full OMP extension/RPC compatibility, arbitrary plugins/MCP, SaaS subscription billing or unsupported resource-size controls. These are not prerequisites for the requested three-page organization product.

Source map:

- Current server/auth/schema: `backend/src/{lib,auth,identity,orgs,integrations,collaboration,realtime,api,store,runtime,scheduler}.rs`, `backend/migrations/`.
- Shared web/native clients: `web/src/`, `desktop/src/main.rs`, `desktop/tauri.conf.json`, `desktop/capabilities/default.json`, `cli/src/{lib,main}.rs`. The old `backend/static/index.html` has been removed.
- Agent and remote execution: `agent/src/{lib,provider,sse}.rs`, `buildr/src/{lib,tools}.rs`, `buildr/src/helper.py`, `core/src/lib.rs`.
- Spice harness: `evals/src/{main,adapter,organization}.rs`, workspace `Cargo.toml` and `Cargo.lock`.
- Current operating evidence: `README.md`, `CHANGELOG.md`, `render.yaml`; new API contract is `/api/v2/openapi.json`. The older deployed contract at <https://starkbot-exa-rosl.onrender.com/api/v1/openapi.json> is not proof of the new cutover.
- OMP source reference: `/Users/andrewmazzola/.bun/install/global/node_modules/@oh-my-pi/`, especially `pi-agent-core/src`, `pi-ai/src`, `pi-coding-agent/src` and `hashline/src`. Preserve MIT notices; do not claim wire compatibility.
- Sibling reuse to audit, not copy blindly: `../buildr-space/backend/src/services/{google,users,pat,session,secretbox}.rs`, auth/controllers and provider contracts; Buildr PAT/upstream ownership is not Starkbot org authorization.
- Google OIDC: <https://developers.google.com/identity/openid-connect/openid-connect>.
- PostgreSQL row security: <https://www.postgresql.org/docs/17/ddl-rowsecurity.html>.
- Render WebSockets: <https://render.com/docs/websocket>.
- Render Key Value/Valkey, private connections, persistence and eviction: <https://render.com/docs/key-value>.
- Buildr contract: `../buildr-space/openapi/openapi.json`, <https://buildr.space/api/v1/openapi.json>.

## 17. Implementation and verification status

The organization APIs, Google verifier/session/invite/device flows, restricted-role RLS, encrypted connections/projects, durable multiplayer backend, all three routed web pages, shared agent controls and v2 CLI/native/Spice clients are implemented. This is an implementation record, not a claim that section 15's real-deployment demonstration has passed.

Observed locally: 69 deterministic workspace tests, 53 real-Postgres/Redis backend tests and 2 native transport tests passed. Two isolated browser users exercised invitation/join, live channel chat, persistent assigned/checklisted/commented notes, pointer dragging, Kanban movement and draft-preserving edit conflicts. Actual Rust CLI key/device login, team delivery, mode-0600 profiles, Redis outage catch-up, service-restart history and the organization evaluation command were exercised. Login, chat, Canvas, Kanban and populated/blocked agent pages were visually inspected in Chrome.

Security review produced two reproduced/fixed defects: never-claimed rejected instructions entering later executable context, and private read positions leaking through org replay. Atomic authorized claim admission and private HTTP-only markers now have consumer regressions, including recovery and historical migration safeguards. The actual worker also exercised revoked/authorized queued fixtures with intentionally unusable connection ciphertext and zero external effects. Such fixtures are not production authentication or remote-build evidence.

Cutover must stop old workers first. Migration `0007` purges affected shared replay prefixes and advances floors. Migration `0008` conservatively resets ambiguous derived context caches while preserving durable history/journals, and aborts on unsafe active/recovery/tool states. No old/new worker overlap, fabricated process exit or blind fence editing is acceptable.

Project-workspace acceptance used an actual migrated local server and Chrome: name-only creation, automatic project chat, two immediate model-free sessions with requested permissions checked, two boards, isolated project directories, project switching and corrected project links. An existing historical board/note survived migration `0009`; ordinary/project same-name channels remained separate. Actual CLI project creation/selection, scoped directories and draft creation passed, as did the live organization evaluation with zero model calls.

A controlled streaming-provider regression reproduced a provider-only turn pausing before first inference because unavailable `read` was advertised for implicit `AGENTS.md` bootstrap. Conditional remote tool definitions fixed it; the actual agent loop reached a successful first response. This is local runtime proof, not real-provider authentication. Exact funding selection/revocation and remote-effect fences remain enforced.

Migration `0009` backfills project chats and conservatively assigns previously unscoped boards to an explicit Imported legacy boards project. It does not merge ordinary channels, rewrite historical session bindings or broaden existing policies. Back up existing data before applying it; production rollout remains a deliberate operation.

Still required for section 15: genuine Google application/three-account acceptance; real org model/Buildr connections, authorized repository access and quotas; authenticated remote coding/build/restart proof; live Spice thresholds; packaged desktop interaction; and measured production capacity. The older Render deployment has not silently been migrated or treated as satisfying these requirements.
