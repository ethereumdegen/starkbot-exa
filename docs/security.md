# Security

One starkbot instance is one team. Everyone admitted to the instance shares its bots, Agent Chat sessions, chat channels and task boards; what each person may do is decided by an instance-wide role. Authorization lives in the server's Rust code and is re-checked inside the database transaction that acts on it.

## Sign-in

starkbot uses [futureauth](https://github.com/ethereumdegen/futureauth-sdk) to verify email addresses. There are no passwords.

1. On `/sign-in` you enter your email. futureauth sends a one-time **code** (`POST /api/v3/auth/code`) or a **magic link** (`POST /api/v3/auth/magic-link`).
2. You enter the code, or open the link. The link lands on `/sign-in/verify`, which does nothing on load: it shows "Sign in as <email>?" (from the preview below) and posts the token to `/api/v3/auth/magic-link/verify` only when you click. A link that was already used, opened while you are signed in, just says you're already signed in. Too many wrong codes get 429.
3. If this browser is already signed in as a **different** user, verifying returns 409 `session_exists` naming both addresses and changes nothing (the link stays usable); the page asks you, and only an explicit `replace_session: true` switches accounts. `POST /api/v3/auth/magic-link/preview {token}` returns the link's address and the current session's without using the link up. This stops a link sent by someone else from silently signing you in to their account.

### Who may join

Admission is decided at every sign-in, in this order:

| Case | Result |
| --- | --- |
| Email listed in `ADMIN_EMAILS` | Admitted as an enabled admin (restored if demoted or disabled). These users cannot be changed from the members page. |
| Existing enabled user | Keeps their role |
| Valid, unexpired invitation for the email | Gets the invitation's role (re-enables a disabled user) |
| New user whose email domain is in `ALLOWED_EMAIL_DOMAINS` | Joins as member, unless the address matches a disabled user once both are lowercased and any `+tag` is removed from the local part (`bob+x@example.com` is `bob@example.com`) |
| Anyone else (including disabled users without an invitation) | 403 `not_admitted`; no session is created |

Invitations are made by admins on **Admin → Members & invitations** (`/admin/members`). They are bound to one email (case-insensitive), single-use and expire after 7 days; issuing a new one for the same email revokes the previous. Every admission settles that email's outstanding invitations (the used one accepted, the rest revoked), so an old invitation cannot later restore access an admin removed.

Sign-in routes require `Origin` to match `PUBLIC_URL` exactly when the header is present.

### Removing an admin

Removing an email from `ADMIN_EMAILS` does **not** demote that user: they stay an enabled admin, because an existing user keeps their role. To remove an admin, first take them out of `ADMIN_EMAILS` (otherwise their next sign-in restores them), then demote or disable them on **Admin → Members & invitations**. If the admin to remove is compromised and is the last enabled admin (the members page refuses to demote the last one), add a new trusted email to `ADMIN_EMAILS` and redeploy, sign in with it, then demote or disable the compromised admin.

### Rate limits

Unauthenticated endpoints are rate-limited in server memory (a restart resets the counters); over the limit they return 429 `rate_limited` with `Retry-After`:

| Endpoint | Limits |
| --- | --- |
| `POST /api/v3/auth/code`, `POST /api/v3/auth/magic-link` (shared) | Per email (canonical: lowercased, `+tag` stripped): 1 per 30 s and 10 per hour. Per email and client IP: 5 per hour. Per client IP: 20 per hour. Overall: 200 per hour. |
| `POST /api/v3/device/start` | Per client IP: 10 per hour. At most 500 pending device authorizations in total. |

IPv6 clients are counted by their /64 prefix. A refused request creates no counter, and the counters are capped at 20,000 entries (the oldest are evicted). The 30-second email limit also means a resend can replace a still-valid code at most once per 30 s (a resend invalidates the previous code). Residual risk: an attacker with two or more IPs can still use up a victim's 10 codes per hour, and the overall 200 per hour, delaying their sign-in for up to an hour; they never learn a code. `device/poll` checks the device code with a read before taking the write lock.

The client IP is the TCP peer address, unless one of these is set:

- `CLIENT_IP_HEADER`: the name of a header (case-insensitive) that a trusted edge sets to the client's IP. It takes precedence over `TRUST_PROXY_HEADERS`; a missing or unparsable value falls back to the peer address. **Render: `cf-connecting-ip`** (set by `render.yaml`). Render's public edge is Cloudflare, which sets `CF-Connecting-IP` to the address that connected to it and rejects requests where the client sends its own `CF-Connecting-IP` (verified 2026-12-06), so the value cannot be forged. `X-Forwarded-For` on Render carries extra hops (`<client>, <cloudflare>, <10.x internal>`), so counting hops from the right is fragile there.
- `TRUST_PROXY_HEADERS`: the number of trusted proxies that append to `X-Forwarded-For`; the client IP is then that many entries from the right (the address the outermost trusted proxy saw; anything further left is client-supplied). Use `1` on Fly and behind the bundled Caddy (`true` means `1`). Set it too low and every client shares a proxy's IP.

Leave both unset when clients reach the app directly, or clients could choose their own IP with that header. Never set `CLIENT_IP_HEADER` to a header that clients can send through your proxy unchanged.

## Roles and capabilities

| Capability | Viewer | Member | Admin |
| --- | --- | --- | --- |
| Read bots, Agent Chat sessions, runs, traces, approvals, evals | Yes | Yes | Yes |
| Read chat, task boards, the member list, connection metadata, budget, policy, usage | Yes | Yes | Yes |
| Chat, create and edit tasks and boards | No | Yes | Yes |
| Create bots; create sessions, send, steer, queue, cancel, reconcile; approve and deny | No | Yes | Yes |
| Toggle plan and auto mode, edit todo lists, release workspaces | No | Yes | Yes |
| Upload eval runs (update: the creating credential or an admin) | No | Yes | Yes |
| Rename, recolor and grant secrets to a bot | No | Its creator | Yes |
| Enable own skills on a bot | No | Yes | Yes |
| Disable another user's skill on a bot | No | No | Yes |
| Edit or delete other people's chat messages | No | No | Yes |
| Manage members and invitations | No | No | Yes |
| Add and revoke connections (Buildr, OpenAI, Anthropic) | No | No | Yes |
| Set the token budget and the instance effect policy | No | No | Yes |
| Download backups | No | No | Yes |
| Own API keys, browser sessions, personal Secrets Store, skill library | Yes | Yes | Yes |

Effective authority is the role **intersected with** the credential's scope (see [API keys](#api-keys)), the instance policy, the budget and any required approval.

- Changing a role, disabling or re-enabling a user bumps the user's version and revokes all their API keys; disabling also revokes their browser sessions. Keys, queued runs, auto-mode grants and approvals are pinned to the user's version, so they stop working rather than carry old authority forward. Re-enabling does not revive them.
- The last enabled admin cannot be demoted or disabled.
- Open realtime sockets re-check their credential every 2 seconds and close (1008) on any revocation, expiry, disable or role change.

## Browser sessions and CSRF

- The browser session is the `starkbot_session` cookie: HttpOnly, `SameSite=Lax`, `Secure` on HTTPS, valid 30 days. Only a SHA-256 hash of the token is stored.
- Unsafe requests (POST, PUT, PATCH, DELETE) with the cookie must send `x-csrf-token` (returned by sign-in, `GET /api/v3/me` and `GET /api/v3/auth/csrf`; derived from the session secret) **and**, when an `Origin` header is present, exactly the `PUBLIC_URL` origin. A missing or stale token gets 403 `csrf_mismatch`. The web app then refetches it from `/me` and retries once, but only if `/me` still names the same user; if another account signed in from another tab, the tab reloads as that account and the write is not replayed.
- When a session ends (sign-out elsewhere, expiry, revocation, a disabled user), any 401, or a realtime close with 1008 followed by a 401 from `/me`, clears the tab and routes to `/sign-in?next=<page>`; the socket stops reconnecting.
- **Account** (`/account`) lists your signed-in browsers; revoke one, or sign out everywhere (`POST /api/v3/auth/sessions/revoke-all`).
- Some actions are **browser-only**: an API key gets 403 even with enough scope. These are minting keys, approving devices, managing members and invitations, revoking keys, managing secrets and grants, creating, replacing and deleting connections (including connecting and disconnecting the ChatGPT plan), creating and renaming bots, and managing skills.

## API keys

Keys let the CLI, the eval harness and scripts act as you. Create them on **Account** (`/account`) or a bot's **API keys** page (`/bots/{bot}/keys`), or through [device login](#device-login).

- A key is `sbe_…`, shown once, sent as `Authorization: Bearer sbe_…`. Only its hash is stored.
- A key belongs to you, not to a bot: it works for every bot.
- **Scope** is `read`, `control` or `admin`, capped by your role when the key is made: viewers can only make `read` keys, members `read` or `control`, admins any. `control` is needed to contribute (member actions), `admin` for admin actions.
- **Expiry**: 1–365 days, default 90.
- **Revocation**: you revoke your own keys; admins see and revoke every key. Changing your role or disabling your account revokes all your keys at once.
- Keys cannot mint further credentials or do anything browser-only.

## Device login

`starkbot login --device` lets the CLI get a key without pasting one:

1. The CLI calls `POST /api/v3/device/start` and prints a verification URL (`${PUBLIC_URL}/device`) and a 12-character code. The CLI refuses a verification URL on another origin.
2. You open the URL in a browser signed in to the instance and **type** the code shown in your terminal (the page never prefills it from the URL, so a link someone sends you cannot pre-arm an approval), choosing the key's scope (default `control`, capped by your role). Only approve a code you just saw in your own terminal. Approval needs a browser session; API keys cannot approve devices.
3. The CLI polls `POST /api/v3/device/poll` (at most every 5 seconds; faster gets 429) and receives a 90-day key once. If your authority changed between approval and polling, no key is minted.

Device codes expire after 10 minutes. Neither the URL nor the polling output carries a bearer credential.

## Connections and the Secrets Store

### Connections

Buildr, OpenAI and Anthropic connections are instance-level, one live per kind, managed by admins (**Admin → Connections**). Each secret is verified upstream, then encrypted with AES-256-GCM under `INTEGRATION_ENCRYPTION_KEY`, with the connection's id, kind and version bound as associated data. It is never returned by any API. A run pins the live connections when queued and decrypts exactly those; revoking bumps the version, so pinned runs stop instead of switching funding.

### ChatGPT plan connection

The ChatGPT plan connection follows OpenAI's [Sign in with ChatGPT](https://developers.openai.com/siwc/token-sharing-open-source) flow for open-source apps on a self-hosted VM: this instance is the agent host, and it is a public OAuth client (no client secret).

- **Who.** Only an admin, from a signed-in browser (API keys get 403), can start or finish a sign-in, or disconnect. Members and viewers see the account's name, email and status, never tokens.
- **Host ID.** The instance generates one `ext_agent_host_id` on first use, `urn:uuid:` plus a random UUIDv4, stored in `instance_meta` (`chatgpt.ext_agent_host_id`) and sent with every sign-in. It is an opaque identifier, not derived from any user data, and not a credential. A restored backup keeps it; a fresh instance gets a new one.
- **Sign-in attempt.** `POST /api/v3/integrations/chatgpt/start` stores a single-use attempt for 10 minutes, bound to the admin and the exact browser session: SHA-256 hashes of the `state` and OIDC `nonce`, the PKCE verifier (S256) encrypted under `INTEGRATION_ENCRYPTION_KEY`, and the exact redirect URI. The redirect is `http://127.0.0.1:1455/auth/callback` (the loopback form OpenAI requires); nothing listens there, the admin pastes the address back. Another admin, another browser session, an unknown or reused `state` or an expired attempt is refused before any code is used.
- **Before the exchange.** A new registration's issued `client_id` (never `dynamic_agent_client`) is saved before the code is exchanged, so a failed exchange does not register another app; later sign-ins reuse it. A callback with a different `client_id` than the saved one is refused.
- **Verification.** The code is exchanged with the PKCE verifier, the same redirect URI and `resource=https://api.openai.com/v1`. The ID token's RS256 signature is checked against the issuer's JWKS (from OpenID discovery; never a key URL in the token), with `iss`, `aud`/`azp` = the issued client id, `exp`/`iat` (5 s skew) and the attempt's nonce. A connection is stored only when the token response grants `chatgpt.tokens.use.direct`; otherwise nothing is stored and the received tokens are revoked. A sign-in to a saved registration must be the same account (`sub`).
- **Stored.** One `integrations` row of kind `chatgpt`: the access and refresh tokens AES-256-GCM-encrypted like any connection secret (id, kind and version as associated data); in plain metadata the account's email, name and subject, the issued client id, granted scopes, expiry, status and the last model list. The sign-in ID token is not kept (a renewed one is kept, encrypted, only until it verifies). A new sign-in revokes the previous row (its tokens cleared, its refresh token revoked at OpenAI) and adds a new one. Signing in again without "Use a different ChatGPT account" uses the live (or needs-re-connection) connection's registration and account hint, whatever other registrations exist.
- **Tokens.** Renewed before expiry, one renewal at a time per server, `resource` kept, `scope` omitted; the rotated tokens are re-encrypted at the same connection version, so pinned runs continue. A renewal runs detached from the request or run that needed it: once started it finishes and stores the rotated tokens (retrying a busy database) even if that run is stopped, since OpenAI has already spent the old refresh token. Tokens renewed for a connection that was replaced or disconnected meanwhile are revoked, never used. A refused renewal (`invalid_grant`, `invalid_refresh_token`, `refresh_token_expired`, `refresh_token_reused`, …, `invalid_client`), a renewed identity for another account, or a renewal without plan usage marks the connection **needs re-connection**: its tokens are cleared (a still-valid refresh token is revoked at OpenAI first), the row and registration stay, admins see the status, runs stop. Network errors and 5xx keep the tokens. Encrypted reasoning returned on the plan is replayed only to the connection that produced it.
- **Disconnect** posts the refresh token to the discovered `revocation_endpoint` (`token_type_hint=refresh_token`, the issued client id; retried once on network errors or 5xx), then revokes the row and clears its tokens. When OpenAI does not confirm, the local sign-out still happens and the admin is told to disconnect starkbot in ChatGPT settings. The registration and host ID are kept for a later sign-in.
- **Never exposed.** Tokens go only to OpenAI, in the `Authorization` header (never in URLs or the authorize URL; no `id_token_hint` is sent). They never reach the model, API responses or logs; the tokens in use when a run starts join its exact-value redaction set, and tokens renewed during the run never leave the `Authorization` header. Error messages carry OpenAI's error code, HTTP status and request id, never OpenAI's free text.
- **Funding.** Every run on provider `chatgpt` is paid from the connected account's ChatGPT plan, including teammates' runs. OpenAI applies the plan's limits and any per-app limit the owner sets for starkbot in [ChatGPT settings → Usage](https://chatgpt.com/settings/usage); for Plus, the five-hour limit is shared with every other app using the plan. A usage-limit error stops the run; nothing falls back to an API key.
- **Endpoints.** Production uses `https://auth.openai.com` and `https://api.openai.com/v1`, fixed. `OPENAI_AUTH_BASE_URL` (and `OPENAI_BASE_URL` for the plan's API calls) are accepted only as `http` loopback origins, for local stubs in tests; any other value is refused at startup (`OPENAI_BASE_URL` keeps its existing meaning elsewhere).

### Secrets Store

Each user has a personal vault (`/secrets`) of named values, encrypted with AES-256-GCM under `SECRET_STORE_ENCRYPTION_KEY` (the vault, entry id and name bound as associated data). Values are write-only: the API returns metadata only. A vault reaches a bot only through an explicit grant (scope `metadata` or `use`, optional expiry, one per vault and bot), made by someone who manages that bot; a grant stops counting when it expires or is revoked, or while its owner is disabled or a viewer. All secret and grant routes are browser-only.

How a bot uses a granted secret ([agent.md](agent.md#secrets-in-commands)):

- **Names only to the model.** `secrets_list` returns names, descriptions and whether each entry is usable (`use` scope and a valid, unreserved environment variable name). No tool returns a value.
- **Exact approval by the owner, every time.** A `bash`, `build`, `test` or `serve` call naming `secrets` always pauses for an exact-action approval, which shows the names and binds each entry's id and version into the digest. Only the owner of **every** named secret's vault may resolve it, from a signed-in browser: other members, other admins and API keys get 403 ("only the owner of secret X can approve its use"), and dispatch re-checks that the approver still owns each vault. Granting lets the bot *ask* to use your secrets; only you can approve each use. Instance policy and auto mode never grant secret use; plan mode refuses it.
- **Decrypted only at dispatch.** Inside the dispatch checkpoint the server re-resolves the grant, decrypts the entries and records one `secret_access_audit` row per entry (secret, bot, run, tool call, approval, approver, time). The values travel to Buildr only in the request body's `env`; Buildr exports them in the script it sends on stdin, never in a URL, the recorded command or its run tables, and refuses reserved names (`PATH`, `HOME`, `LD_*`, …) and values outside 8–16384 bytes.
- **Redacted twice.** Buildr replaces each value with `[redacted:NAME]` in command output, run rows and logs. Independently, the server redacts as `[redacted:NAME]` the current value (8 bytes or longer) of every secret granted to the bot, or ever used by one of its runs (`secret_access_audit`), from every run of that bot (tool results, events, messages, stored context, checkpoints, the final text) and from that bot's API output (messages, traces and event streams, session diffs). Event streams recompute the bot's redaction set for every batch, so a secret granted after a viewer connected is still masked. So a value a command wrote into a file is still scrubbed when a later run `read`s it or `git show`s it. A tool call whose arguments contain a value is refused only for values that run itself injected (and for server keys and `sbe_`/`bsk_`/`sk-` tokens); values merely granted to the bot are redacted, not refused. Limits: redaction only matches the value as written; a command can still transform and print it (for example base64), so approve only commands you trust with the secret. Only values the server can still decrypt are known: after a secret's value is replaced, its old value is no longer redacted, and after its row is deleted, neither is its value. An approved command has the secret in its environment and can send it anywhere its network reaches; a `serve` process keeps it until stopped.

### Encryption keys

Both keys are base64 of 32 random bytes.

- Set them in the environment, or let the server generate them once into `${DATA_DIR}/keys.json` (mode 0600). Environment values win and are never written to the file.
- With Litestream replication both keys must be in the environment; the container refuses to start otherwise, or when they differ from an existing `keys.json`.
- Keys are never stored in the database, so a database copy alone does not expose connection or vault secrets.
- Losing or changing a key makes the secrets it encrypted unreadable. Everything else survives; connections and vault values must be entered again.

See [hosting.md](hosting.md#encryption-keys) for operating them.

## What is stored where

Everything durable is under `DATA_DIR` (`/data` in the image).

| Data | Where | Form |
| --- | --- | --- |
| Users, roles, invitations | `starkbot.db` | Plain |
| futureauth users, sessions, verification codes | `starkbot.db` (futureauth's own tables) | As the SDK stores them |
| Browser sessions, API keys, device codes | `starkbot.db` | SHA-256 hashes only |
| Connection secrets (API keys, ChatGPT plan access and refresh tokens) | `starkbot.db` | AES-256-GCM under `INTEGRATION_ENCRYPTION_KEY` |
| ChatGPT plan sign-in attempts | `starkbot.db` (`chatgpt_attempts`) | `state` and `nonce` as SHA-256, PKCE verifier AES-256-GCM; 10 minutes, single use |
| ChatGPT registrations, host ID | `starkbot.db` (`chatgpt_registrations`, `instance_meta`) | Plain: issued client id, account subject and email; `urn:uuid:` host ID |
| Secrets Store values | `starkbot.db` | AES-256-GCM under `SECRET_STORE_ENCRYPTION_KEY` |
| Transcripts, tool calls and results, run events | `starkbot.db` | Plain, with known secrets and `sbe_`/`bsk_`/`sk-` tokens redacted, and fields named like `authorization`, `api_key`, `password`, `secret` blanked |
| Chat, task boards, eval results, audit log | `starkbot.db` | Plain |
| Encryption keys (when generated) | `keys.json` | Plain, mode 0600 |
| Todo lists, presence, typing | Server memory | Lost on restart |
| Code, files, builds, previews | Buildr workspaces | Not on the starkbot server |

### What backups contain

`web backup` and the admin download (`GET /api/v3/admin/backup`) produce a consistent snapshot of `starkbot.db`: everything in the table above except memory and Buildr. By default no encryption key is included: `web backup` says so with a warning on stderr (it writes no notice file), the admin download's tar carries a `BACKUP_NOTICE.txt`. With `web backup --include-keys` the backup also carries `keys-<time>.json`, with `?include_keys=true` the tar carries `keys.json`; keys set in the environment are never included, so save those separately ([hosting.md](hosting.md#keep-a-copy-off-the-disk)). A backup with keys decrypts every connection and vault secret: store it like a password. Litestream replicas carry the database only. Details: [hosting.md](hosting.md#backups-and-restore).

## Remote execution boundaries

- **No local execution.** The server never runs agent tools, shell commands, builds or previews on its own host, and neither does the CLI or desktop shell. Without a Buildr connection, coding tools are unavailable and the run says so.
- **Buildr runs everything.** File tools, shell, git, builds, tests, previews and publication run in the bot's Buildr workspace, funded by the instance's Buildr connection. Shell there is arbitrary code with network access; treat the workspace as reachable by anyone who can approve shell.
- **Untrusted content.** Repository files, `AGENTS.md`, repository skills and model output are untrusted. The CLI strips terminal control sequences from model text. File tools reject path traversal, `.git`, symlinks and oversized files.
- **Approvals.** Effects not allowed by both the session's request and the instance policy need an exact-action approval; publishing a new repository, plan review and adopting someone else's changes always do. See [agent.md](agent.md#approvals-and-permissions).
- **The desktop shell** forwards only an allowlist of v3 routes and query parameters, to one HTTPS (or loopback HTTP) origin, and keeps the key in Rust, not in JavaScript storage.
