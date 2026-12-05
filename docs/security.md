# Security

One starkbot instance is one team. Everyone admitted to the instance shares its bots, Agent Chat sessions, chat channels and task boards; what each person may do is decided by an instance-wide role. Authorization lives in the server's Rust code and is re-checked inside the database transaction that acts on it.

## Sign-in

starkbot uses [futureauth](https://github.com/ethereumdegen/futureauth-sdk) to verify email addresses. There are no passwords.

1. On `/sign-in` you enter your email. futureauth sends a one-time **code** (`POST /api/v3/auth/code`) or a **magic link** (`POST /api/v3/auth/magic-link`).
2. You enter the code, or open the link (it lands on `/sign-in/verify` and posts the token to `/api/v3/auth/magic-link/verify`). Too many wrong codes get 429.
3. Once futureauth has verified the email, starkbot discards futureauth's own session, applies the admission policy below, and issues its own browser session.

### Who may join

Admission is decided at every sign-in, in this order:

| Case | Result |
| --- | --- |
| Email listed in `ADMIN_EMAILS` | Admitted as an enabled admin (restored if demoted or disabled). These users cannot be changed from the members page. |
| Existing enabled user | Keeps their role |
| Valid, unexpired invitation for the email | Gets the invitation's role (re-enables a disabled user) |
| New user whose email domain is in `ALLOWED_EMAIL_DOMAINS` | Joins as member |
| Anyone else (including disabled users without an invitation) | 403 `not_admitted`; no session is created |

Invitations are made by admins on **Admin → Members & invitations** (`/admin/members`). They are bound to one email (case-insensitive), single-use and expire after 7 days; issuing a new one for the same email revokes the previous. Every admission settles that email's outstanding invitations (the used one accepted, the rest revoked), so an old invitation cannot later restore access an admin removed.

Sign-in routes require `Origin` to match `PUBLIC_URL` exactly when the header is present.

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
- Unsafe requests (POST, PUT, PATCH, DELETE) with the cookie must send `x-csrf-token` (returned by sign-in, `GET /api/v3/me` and `GET /api/v3/auth/csrf`; derived from the session secret) **and**, when an `Origin` header is present, exactly the `PUBLIC_URL` origin.
- **Account** (`/account`) lists your signed-in browsers; revoke one, or sign out everywhere (`POST /api/v3/auth/sessions/revoke-all`).
- Some actions are **browser-only**: an API key gets 403 even with enough scope. These are minting keys, approving devices, managing members and invitations, revoking keys, managing secrets and grants, creating and renaming bots, and managing skills.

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
2. You open the URL in a browser signed in to the instance and approve the code, choosing the key's scope (default `control`, capped by your role). Approval needs a browser session; API keys cannot approve devices.
3. The CLI polls `POST /api/v3/device/poll` (at most every 5 seconds; faster gets 429) and receives a 90-day key once. If your authority changed between approval and polling, no key is minted.

Device codes expire after 10 minutes. Neither the URL nor the polling output carries a bearer credential.

## Connections and the Secrets Store

### Connections

Buildr, OpenAI and Anthropic connections are instance-level, one live per kind, managed by admins (**Admin → Connections**). Each secret is verified upstream, then encrypted with AES-256-GCM under `INTEGRATION_ENCRYPTION_KEY`, with the connection's id, kind and version bound as associated data. It is never returned by any API. A run pins the live connections when queued and decrypts exactly those; revoking bumps the version, so pinned runs stop instead of switching funding.

### Secrets Store

Each user has a personal vault (`/secrets`) of named values, encrypted with AES-256-GCM under `SECRET_STORE_ENCRYPTION_KEY` (the vault, entry id and name bound as associated data). Values are write-only: the API returns metadata only. A vault reaches a bot only through an explicit grant (scope `metadata` or `use`, optional expiry, one per vault and bot), made by someone who manages that bot; a grant stops counting when it expires or is revoked, or while its owner is disabled or a viewer. All secret and grant routes are browser-only.

How a bot uses a granted secret ([agent.md](agent.md#secrets-in-commands)):

- **Names only to the model.** `secrets_list` returns names, descriptions and whether each entry is usable (`use` scope and a valid, unreserved environment variable name). No tool returns a value.
- **Exact approval, every time.** A `bash`, `build`, `test` or `serve` call naming `secrets` always pauses for a human's exact-action approval, which shows the names and binds each entry's id and version into the digest. Instance policy and auto mode never grant secret use; plan mode refuses it.
- **Decrypted only at dispatch.** Inside the dispatch checkpoint the server re-resolves the grant, decrypts the entries and records one `secret_access_audit` row per entry (secret, bot, run, tool call, approval, approver, time). The values travel to Buildr only in the request body's `env`; Buildr exports them in the script it sends on stdin, never in a URL, the recorded command or its run tables, and refuses reserved names (`PATH`, `HOME`, `LD_*`, …) and values outside 8–16384 bytes.
- **Redacted twice.** Buildr replaces each value with `[redacted:NAME]` in command output, run rows and logs. Independently, the values join the run's redaction set: tool results, events, messages, stored context, checkpoints and the final text are scrubbed, and a resumed run reloads the set from its audit rows. Redaction only matches the value as written; a command can still transform and print it (for example base64), so approve only commands you trust with the secret. An approved command has the secret in its environment and can send it anywhere its network reaches.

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
| Connection secrets | `starkbot.db` | AES-256-GCM under `INTEGRATION_ENCRYPTION_KEY` |
| Secrets Store values | `starkbot.db` | AES-256-GCM under `SECRET_STORE_ENCRYPTION_KEY` |
| Transcripts, tool calls and results, run events | `starkbot.db` | Plain, with known secrets and `sbe_`/`bsk_`/`sk-` tokens redacted, and fields named like `authorization`, `api_key`, `password`, `secret` blanked |
| Chat, task boards, eval results, audit log | `starkbot.db` | Plain |
| Encryption keys (when generated) | `keys.json` | Plain, mode 0600 |
| Todo lists, presence, typing | Server memory | Lost on restart |
| Code, files, builds, previews | Buildr workspaces | Not on the starkbot server |

### What backups contain

`web backup` and the admin download (`GET /api/v3/admin/backup`) produce a consistent snapshot of `starkbot.db`: everything in the table above except memory and Buildr. By default no encryption key is included and a `BACKUP_NOTICE.txt` says so. With `--include-keys` / `?include_keys=true` the backup also carries `keys.json`; keys set in the environment are never included. A backup with keys decrypts every connection and vault secret: store it like a password. Litestream replicas carry the database only. Details: [hosting.md](hosting.md#backups-and-restore).

## Remote execution boundaries

- **No local execution.** The server never runs agent tools, shell commands, builds or previews on its own host, and neither does the CLI or desktop shell. Without a Buildr connection, coding tools are unavailable and the run says so.
- **Buildr runs everything.** File tools, shell, git, builds, tests, previews and publication run in the bot's Buildr workspace, funded by the instance's Buildr connection. Shell there is arbitrary code with network access; treat the workspace as reachable by anyone who can approve shell.
- **Untrusted content.** Repository files, `AGENTS.md`, repository skills and model output are untrusted. The CLI strips terminal control sequences from model text. File tools reject path traversal, `.git`, symlinks and oversized files.
- **Approvals.** Effects not allowed by both the session's request and the instance policy need an exact-action approval; publishing a new repository, plan review and adopting someone else's changes always do. See [agent.md](agent.md#approvals-and-permissions).
- **The desktop shell** forwards only an allowlist of v3 routes and query parameters, to one HTTPS (or loopback HTTP) origin, and keeps the key in Rust, not in JavaScript storage.
