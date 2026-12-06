# starkbot-exa

A self-hosted coding agent for a team. Each instance belongs to one team: everyone signs in to the same place and shares its **bots** (coding agents you talk to in Agent Chat), **chat channels** and **task boards**. Bots do their coding in remote [Buildr](https://buildr.space) workspaces: they clone your GitHub repositories, edit, build, test, commit, push and open pull requests, and they ask for your approval before anything risky.

The server is one Rust process with the web app built in. All its state lives in one SQLite database in a single data directory, so hosting it means running one container with one disk.

## How it fits together

```mermaid
flowchart LR
  Browser[Web app / desktop] --> Server
  CLI[starkbot CLI] --> Server
  subgraph Server[starkbot-exa: one container]
    API[API + realtime] --- Worker[Agent run worker]
    API --- DB[(SQLite in /data)]
    Worker --- DB
  end
  Server -->|sign-in codes| FA[future-auth.com]
  Worker -->|model calls| LLM[OpenAI / Anthropic]
  Worker -->|files, shell, git, PRs| Buildr[Buildr workspaces]
  Buildr --> GitHub
```

- **Sign-in** is by emailed code or magic link through [futureauth](https://github.com/ethereumdegen/futureauth-sdk). There are no passwords.
- **Admins** are the emails listed in `ADMIN_EMAILS`. Everyone else joins by invitation, or because their email domain is in `ALLOWED_EMAIL_DOMAINS`. Roles are admin, member and viewer.
- **Model and Buildr keys** are entered once by an admin in the web app and stored encrypted. They are shared by the whole team.
- **Nothing executes on the server.** Every file edit and command runs in Buildr.

## Run it locally

You need Rust 1.91 (pinned by `rust-toolchain.toml`), Node 20.19+ or 22.12+ (Vite 7's minimum; CI and the Dockerfile use Node 22), and a futureauth project secret key (`vx_sec_…`) to send sign-in codes.

```sh
npm --prefix web ci && npm --prefix web run build      # build the web app once

export DATA_DIR=./data \
       PUBLIC_URL=http://127.0.0.1:8080 \
       FUTUREAUTH_SECRET_KEY=vx_sec_... \
       ADMIN_EMAILS=you@example.com
cargo run -p starkbot-backend --bin web
```

Open <http://127.0.0.1:8080>, sign in with the admin email, and follow [First steps](#first-steps). The database and generated encryption keys appear in `./data`. To run the published image instead, use Docker Compose: `cp .env.example .env`, fill in the three required values, then `docker compose up -d`.

## Deploy

starkbot-exa runs as **exactly one container with a persistent disk mounted at `/data`**. The image is prebuilt for amd64 and arm64: `ghcr.io/ethereumdegen/starkbot-exa`. Pick a host:

| Host | How | Roughly |
| --- | --- | --- |
| **Render** | Blueprint (`render.yaml`): image + 1 GB disk | $7.25/month |
| **DigitalOcean** | `deploy/digitalocean/deploy.sh`: Droplet + volume + automatic HTTPS | $7/month |
| **Fly.io** | `fly.toml`: one Machine + volume | usage-based |
| **Any Linux server** | `docker-compose.yml` (optional Caddy for HTTPS) | your server |

DigitalOcean **App Platform** is not supported: it has no persistent disks, so the database would be lost on every deploy. Use a Droplet instead.

**Render**
1. In the Render Dashboard choose **New → Blueprint** and pick this repository.
2. Enter `FUTUREAUTH_SECRET_KEY` and `ADMIN_EMAILS` when asked. The encryption keys are generated for you.
3. Apply, then open `https://<service>.onrender.com`.

**DigitalOcean Droplet**
```sh
doctl auth init                                       # once
cp .env.example starkbot.env && chmod 600 starkbot.env
# set FUTUREAUTH_SECRET_KEY and ADMIN_EMAILS in starkbot.env
deploy/digitalocean/deploy.sh --env-file starkbot.env --region nyc3 --domain bot.example.com
```
The script creates the Droplet and volume, installs Docker and Caddy, starts the app, and prints the URL. Without `--domain` you get an `https://<ip>.sslip.io` address. Re-run it to upgrade.

In the futureauth dashboard, set your project's magic-link callback to `<your URL>/sign-in/verify`.

[docs/hosting.md](docs/hosting.md) has every step for each host, plus custom domains, upgrades, and backups.

## First steps

1. **Sign in** at `/sign-in` with an email from `ADMIN_EMAILS`.
2. **Connect services** in **Admin → Connections**:
   - **Continue with ChatGPT** to run bots on your ChatGPT plan (after approving, paste the `http://127.0.0.1:1455/…` address your browser can't open back into the page), or an OpenAI or Anthropic API key, so bots can think. Teammates' runs on the ChatGPT plan use your plan; see [docs/agent.md](docs/agent.md#chatgpt-plan);
   - a Buildr API key, so bots can work on code. Install the Buildr GitHub App on the repositories they should reach.
3. **Create a bot** in **Bots → New bot**, open its Agent Chat and ask for something, e.g. *"clone my-app, fix the failing test and open a PR"*.
4. **Invite your team** in **Admin → Members & invitations**. Invitations are tied to an email address; the person accepts by signing in with it.

## Configuration

Only three settings are required. `.env.example` lists all of them.

| Variable | Required | Purpose |
| --- | --- | --- |
| `PUBLIC_URL` | yes (Render fills it in) | The exact address people open, e.g. `https://bot.example.com` |
| `FUTUREAUTH_SECRET_KEY` | yes | futureauth project secret that delivers sign-in codes |
| `ADMIN_EMAILS` | yes | Comma-separated admin emails |
| `ALLOWED_EMAIL_DOMAINS` | no | Domains whose users may join as members without an invitation |
| `CLIENT_IP_HEADER` | no | Header a trusted edge sets to the client IP (Render: `cf-connecting-ip`); takes precedence over `TRUST_PROXY_HEADERS`. See [security](docs/security.md#rate-limits) |
| `TRUST_PROXY_HEADERS` | no | Number of trusted proxies appending `X-Forwarded-For` (Fly and Caddy `1`): rate limits take the client IP that many entries from the right. Unset: the peer address |
| `DATA_DIR` | no | Where the database, keys and backups live (`/data` in the image) |
| `INTEGRATION_ENCRYPTION_KEY`, `SECRET_STORE_ENCRYPTION_KEY` | no | Generated into `DATA_DIR/keys.json` on first start unless set. Required when using Litestream |
| `LITESTREAM_REPLICA_URL` and `LITESTREAM_*` | no | Continuous backup of the database to S3, DigitalOcean Spaces or R2 |
| `STARKBOT_MAX_TURNS`, `STARKBOT_CONTEXT_BYTES`, `STARKBOT_MAX_RUN_SECS` | no | Limits per agent run |

`/health/ready` returns 200 when the required settings are present and the database answers. Otherwise it returns 503 and names what is missing.

## Backups

- **Download** one from **Admin → Backup**, or run `web backup --include-keys` inside the container. Either gives you a consistent copy of the database, taken while the server keeps running.
- **Continuous** copies: set the `LITESTREAM_*` variables to stream every change to object storage. A new instance with an empty disk restores from it automatically.
- **Disk snapshots**: Render and Fly.io take daily ones; on DigitalOcean, snapshot the volume.

Keep the encryption keys with your backups. Without them, the saved connection keys and secrets can't be decrypted; everything else survives. See [docs/hosting.md](docs/hosting.md#backups-and-restore) for restoring.

## Command line

```sh
cargo install --locked --path cli
starkbot --url https://bot.example.com login --device     # approve in the browser
starkbot bot list
starkbot --bot BOT_ID session new --title "Fix the build"
starkbot --bot BOT_ID send SESSION_ID "Run the tests and fix what fails" --watch
```

See [docs/cli.md](docs/cli.md).

## Development

```sh
cargo test --workspace            # all Rust tests; no database server or other services needed
npm --prefix web run build        # type-check and build the web app
```

| Path | What |
| --- | --- |
| `backend/` | The server: API (`/api/v3`), auth, SQLite schema (`migrations/`), agent run worker, realtime |
| `agent/` | The model loop: providers, context compaction, todo list, subagents |
| `buildr/` | Buildr client and the agent's remote tools |
| `core/` | Shared types |
| `web/` | React web app (also used by the desktop shell) |
| `cli/` | The `starkbot` command-line client |
| `desktop/` | Tauri desktop shell |
| `evals/` | Live evaluation harness for bots ([docs/evals.md](docs/evals.md)) |
| `deploy/`, `render.yaml`, `fly.toml`, `docker-compose.yml`, `Dockerfile` | Hosting |

The API is documented at `/docs` on any running instance (OpenAPI at `/api/v3/openapi.json`).

## More documentation

- [docs/hosting.md](docs/hosting.md): every host, upgrades, backups and restore, Litestream
- [docs/agent.md](docs/agent.md): how bots work: Agent Chat, approvals, plan and auto mode, skills, repositories, pull requests
- [docs/security.md](docs/security.md): sign-in, roles, API keys, encryption
- [docs/api.md](docs/api.md): API overview and realtime
- [docs/cli.md](docs/cli.md): the command-line client
- [docs/evals.md](docs/evals.md): measuring bots with live evals
- [CHANGELOG.md](CHANGELOG.md)
