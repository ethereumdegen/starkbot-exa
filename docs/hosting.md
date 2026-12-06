# Hosting starkbot-exa

One instance is one team. It runs as **one container** from a prebuilt, stateless image, and **everything durable lives in `/data`**:

| Path | What |
| --- | --- |
| `/data/starkbot.db` (+ `-wal`, `-shm`) | The SQLite database (WAL mode). Migrations run at boot. |
| `/data/keys.json` | The generated at-rest encryption keys (mode 0600), unless set in the environment. |
| `/data/backups/` | Snapshots written by `web backup`. |

Run **exactly one instance**: SQLite has a single writer, and two containers on copies of the data would diverge. Every target below is configured for one instance; never scale it out.

Supported targets: [Render](#render), [DigitalOcean Droplet](#digitalocean-droplet), [Fly.io](#flyio), [Docker Compose](#docker-compose) on any Linux host. [DigitalOcean App Platform is not supported](#why-not-digitalocean-app-platform).

## Image

`ghcr.io/ethereumdegen/starkbot-exa`, for `linux/amd64` and `linux/arm64`:

| Tag | Built from | Moves? |
| --- | --- | --- |
| `sha-<sha10>` | each push to `main` (first 10 hex digits of the commit) | no; pin this for controlled upgrades |
| `latest` | the latest push to `main` | yes |
| `<version>`, `<major>.<minor>` | `v*` git tags (`v1.4.0` → `1.4.0`, `1.4`) | `<major>.<minor>` moves |

The image runs `/usr/local/bin/web` as uid 10001 with `DATA_DIR=/data` (a declared volume, owned by 10001), `PORT=8080`, `HOST=0.0.0.0`. It contains the server, the web assets, the optional `litestream` binary and the entrypoint; there is no `migrate` binary.

The package must be **public** for hosts to pull it without credentials: after the first publish, open the package on GitHub (Packages → `starkbot-exa` → Package settings) and set its visibility to public. Otherwise give each host a GHCR token with `read:packages`.

### Building the image

CI (`.github/workflows/ci.yml`, job `image`) builds, smoke-tests and publishes the image with `docker/build-push-action`. The Dockerfile cross-compiles: the web and Rust stages run on the build machine's platform (`FROM --platform=$BUILDPLATFORM`), install the target's C cross toolchain when the architectures differ (bundled SQLite and `ring` compile C) and build `--target aarch64-unknown-linux-gnu` or `x86_64-unknown-linux-gnu`. Only the final stage's single `RUN` (a package install) executes as the target architecture, under QEMU on an amd64 runner. Running `rustc` itself under QEMU would take hours, and native arm64 runners would need a per-architecture matrix plus a manifest merge (`docker buildx imagetools create`); cross-compiling keeps one `build-push-action` step on a standard runner.

Locally, with Docker Buildx:

```sh
docker buildx build --platform linux/amd64 --load -t starkbot-exa:local .
docker buildx build --platform linux/amd64,linux/arm64 -t <registry>/starkbot-exa:<tag> --push .
```

`--build-arg BUILD_JOBS=2` bounds the compiler's parallelism (and memory) on small builders. `deploy/docker/smoke.sh <image>` is the CI smoke test (Linux Docker host with host networking).

## Configuration

`.env.example` lists every setting. Required:

| Variable | Purpose |
| --- | --- |
| `PUBLIC_URL` | The exact external origin, e.g. `https://bot.example.com`. On Render it falls back to `RENDER_EXTERNAL_URL`. |
| `FUTUREAUTH_SECRET_KEY` | The futureauth project secret (`vx_sec_…`) that delivers sign-in codes and magic links. |
| `ADMIN_EMAILS` | Comma-separated emails that are made admins on every sign-in. Everyone else needs an invitation or an `ALLOWED_EMAIL_DOMAINS` domain. |

`GET /health/ready` answers 200 once these are set and the database answers reads and a write (`BEGIN IMMEDIATE; ROLLBACK` on the single writer within 3 s, reported as `writer`), 503 naming what is missing otherwise; `GET /health/live` only reports that the process runs. It also reports `database_bytes`, `wal_bytes`, `disk_free_bytes`, `disk_total_bytes` and `disk_low` (under 10 % free; still 200), the same figures as the admin `GET /api/v3/admin/storage`. Every hour the server deletes expired sign-in sessions and codes, command receipts older than 30 days and finished runs' streamed text deltas older than 7 days (messages keep the text; audit logs are kept), then checkpoints and truncates the WAL while no run executes.

| Optional | Purpose |
| --- | --- |
| `CLIENT_IP_HEADER` | A header that a trusted edge sets to the client's IP; it takes precedence over `TRUST_PROXY_HEADERS` (a missing or unparsable value falls back to the peer address). **Render: `cf-connecting-ip`** (`render.yaml` sets it): Render's edge is Cloudflare, which sets `CF-Connecting-IP` itself and rejects requests that send their own (verified 2026-12-06), so it cannot be forged. Never name a header that clients can send through to the app. Details: [security.md](security.md#rate-limits). |
| `TRUST_PROXY_HEADERS` | The number of trusted proxies that append `X-Forwarded-For` in front of the app: Fly.io `1`, Caddy `1`. Sign-in and device rate limits then take the client IP that many entries from the right instead of the proxy's address (`1`/`true` = the rightmost; unset or `0` = the TCP peer; at most 8). `fly.toml` and the Droplet script set it; with Compose set `1` in `.env` when Caddy (or your own appending proxy) fronts the app. Not used on Render (its `X-Forwarded-For` carries a variable number of internal hops; use `CLIENT_IP_HEADER`). Never set it when clients reach the app directly: they could choose their own IP. |

### futureauth

Create a project in the futureauth dashboard and copy its secret key into `FUTUREAUTH_SECRET_KEY`. Set the project's magic-link callback to `${PUBLIC_URL}/sign-in/verify` (the web app receives `?token=…` there and posts it to `/api/v3/auth/magic-link/verify`). Users sign in at `${PUBLIC_URL}/sign-in` (where invitations point); the CLI's device login is approved at `${PUBLIC_URL}/device`. The former Google redirect URI (`/auth/google/callback`) is gone.

### Encryption keys

Connection secrets (Buildr, OpenAI, Anthropic) and Secrets Store values are encrypted with `INTEGRATION_ENCRYPTION_KEY` and `SECRET_STORE_ENCRYPTION_KEY` (base64 of 32 bytes). When they are not set in the environment, the server generates them once into `/data/keys.json`; environment values win. **Losing the keys makes those secrets unreadable** (everything else survives; connections and secrets would have to be entered again). Never change them once set. The database records a check value of each key on first boot (an HMAC, not the key); a later boot whose key differs (a new environment value, a regenerated or missing `keys.json`) refuses to start and names the key: restore its previous value. Before the check value is first stored, a database that already holds encrypted connections or Secrets Store entries (for example one restored without its keys) must be decryptable with the active key, otherwise the boot refuses with the same "does not match" message.

- With a persistent disk only (Compose, Droplet, Fly volume, Render disk), `keys.json` on the disk is enough; include it in backups (`web backup --include-keys`).
- **With Litestream, the keys must be set in the environment.** Litestream replicates only the database, so after a disk loss the restored database would come back without `keys.json`. The entrypoint refuses to start replication when either key is missing from the environment, or differs from an existing `/data/keys.json` (whose values encrypted the existing secrets). For an instance that already ran, copy both values out of `/data/keys.json`; for a new one, `openssl rand -base64 32` twice. Render's blueprint generates both keys in the environment for you.
- The keys are deliberately not stored in the database: a replica or backup would then hold the ciphertext together with its key, so anyone with read access to the bucket would also have every connection secret. Keeping them in the platform's secret store means the bucket alone does not expose them.

## Render

Two service shapes are supported; both have one instance, a persistent disk mounted at **`/data`** and the health check path `/health/ready`:

| Shape | How it is created | Deploys |
| --- | --- | --- |
| **Image** (`render.yaml` as is) | Blueprint: **New → Blueprint** | the prebuilt GHCR image; no automatic deploy on push (see below) |
| **Dockerfile** (the live `starkbot-exa` service, created through the API) | **New → Web Service** from this repository with runtime Docker, or the commented `runtime: docker` variant in `render.yaml` | Render builds the Dockerfile on each deploy |

For the Dockerfile shape set **Settings → Build & Deploy → Auto-Deploy: After CI Checks Pass** (`autoDeployTrigger: checksPass` in a Blueprint). The default deploys every push to the branch even when CI fails, and every deploy migrates the production database. Check also, in the dashboard, that the disk's mount path is `/data` (Render may suggest another path; the database is then on the container's throwaway filesystem and lost on each deploy: `df -h /data` in the Shell must show the disk), and that the health check path is `/health/ready` rather than the default TCP probe.

The live `starkbot-exa` service is the Dockerfile shape, with Auto-Deploy set to **After CI Checks Pass**. Its upgrade path: push (or merge) to `main` → CI runs → once every check passes, Render builds the Dockerfile from that commit and deploys it (pre-migrate snapshot, migrations, then the server). A push whose CI fails is never deployed. Render builds its own image from source; the GHCR image CI smoke-tests is built from the same commit but is not the one that runs.

**A dashboard Rollback turns auto-deploy off** (Render disables it so the next push does not undo the rollback). Later pushes then silently stop deploying until you re-enable it under **Settings → Build & Deploy → Auto-Deploy** (choose After CI Checks Pass again).

Moving an existing service from one shape to the other keeps the disk, but **not generated keys**: the Blueprint's `generateValue` keys would differ from the `/data/keys.json` the service has been using, and stored connection secrets would become unreadable. Before applying the Blueprint to an existing service, set `INTEGRATION_ENCRYPTION_KEY` and `SECRET_STORE_ENCRYPTION_KEY` to the values in `/data/keys.json` (read them in the Shell).

A deploy that brings new migrations first writes a [pre-migrate snapshot](#upgrades-and-rollback) to `/data/backups`; Render's **Rollback** cannot cross a migration. Restores go through the [restore drop](#restore-drop-render-flyio-any-host).

Image shape, step by step:

1. In the Render Dashboard: **New → Blueprint**, select this repository (and the branch carrying `render.yaml`).
2. Fill in the prompted variables: `FUTUREAUTH_SECRET_KEY`, `ADMIN_EMAILS`, optionally `ALLOWED_EMAIL_DOMAINS` and the `LITESTREAM_*` variables (leave them empty to skip replication). `INTEGRATION_ENCRYPTION_KEY` and `SECRET_STORE_ENCRYPTION_KEY` are generated by Render.
3. Apply. The service listens on `https://<name>.onrender.com`; `PUBLIC_URL` falls back to that (`RENDER_EXTERNAL_URL`). With a custom domain, add `PUBLIC_URL=https://<domain>` in the service's Environment.
4. The health check is `/health/ready`.

Cost: a disk needs a paid instance. The blueprint uses `0.5c-512mb` ($7/month) and a 1 GB disk ($0.25/GB/month), about $7.25/month plus any workspace plan fee (render.com/pricing, December 2026). Disks can grow but never shrink.

Notes:

- `numInstances: 1`. A service with a disk cannot scale out, and deploys stop the old instance before starting the new one: **expect 15–25 s of downtime per deploy** (measured on the live service, December 2026: 14–22 s across four deploys). Every deploy costs this, docs-only pushes included.
- An image-backed service does not redeploy when a new tag is pushed. Deploy from the dashboard (**Manual Deploy**, which pulls the tag again), from a deploy hook, or pin `image.url` to `sha-<sha10>` and change it to upgrade.
- If the GHCR package is private, add registry credentials in Render and reference them under `image.creds`.

## DigitalOcean Droplet

`deploy/digitalocean/deploy.sh` provisions a Droplet with `doctl`. It needs `doctl` (authenticated with `doctl auth init`), `ssh` and an SSH key pair.

1. Copy `.env.example` to a private file (say `starkbot.env`, mode 0600) and set `FUTUREAUTH_SECRET_KEY`, `ADMIN_EMAILS` and any optional settings. `PUBLIC_URL`, `DATA_DIR` and the compose settings are set by the script.
2. Run:

   ```sh
   deploy/digitalocean/deploy.sh --env-file starkbot.env --region nyc3 [--domain bot.example.com]
   ```

   Options: `--name` (default `starkbot-exa`), `--volume` (default `<name>-data`), `--size` (default `s-1vcpu-1gb`, the smallest sensible size: the agent's tools run remotely on Buildr), `--volume-size` in GB (default 10, only on creation), `--image` (default `…:latest`), `--ssh-key` (default `~/.ssh/id_ed25519.pub`, else `id_rsa.pub`).
3. With `--domain`, create an A record for it pointing at the Droplet's IP (the script prints it and warns while DNS does not match). Without one, the site is `https://<ip-with-dashes>.sslip.io`.

What it does, reusing whatever already exists by name:

- imports the SSH public key into DigitalOcean when its fingerprint is not there yet;
- creates the volume `<name>-data` (ext4) in the region;
- creates the Droplet (Ubuntu 24.04 LTS, monitoring enabled) with the volume attached and cloud-init user data that installs Docker (`docker.io`, `docker-compose-v2`), mounts the volume at `/data` (fstab, owned by uid 10001), installs this repository's `docker-compose.yml` to `/opt/starkbot/` and enables the `starkbot` systemd unit (`docker compose pull` then `up -d`; both containers have `restart: unless-stopped`);
- waits for SSH and cloud-init, installs Docker over SSH when it is missing (cloud-init runs only on the first boot, so a failed first run, e.g. an apt outage, is recovered by re-running the script), then copies the environment over SSH to `/opt/starkbot/.env` (root-only, 0600) with `PUBLIC_URL`, `STARKBOT_IMAGE`, `STARKBOT_DATA=/data`, `STARKBOT_DOMAIN` and `COMPOSE_PROFILES=https` (Caddy) added, and restarts the unit. Secrets never go into the user data, which any process on the Droplet can read from the metadata service.

Only Caddy publishes ports (80 and 443); the app listens on 127.0.0.1:8080. Re-running the script is the upgrade path: it rewrites the compose file, unit and environment and restarts, which pulls the image again (pass `--image …:sha-<sha10>` to pin). It never deletes anything.

Cost (DigitalOcean list prices): `s-1vcpu-1gb` $6/month, a 10 GB volume $1/month, volume snapshots $0.06/GB/month.

## Fly.io

`fly.toml` runs the image on one Machine with a volume at `/data` and a `/health/ready` check.

```sh
fly launch --no-deploy --copy-config --name <app>     # then set `app` and PUBLIC_URL in fly.toml
fly volumes create starkbot_data --size 1 --region <primary_region>
fly secrets set FUTUREAUTH_SECRET_KEY=vx_sec_... ADMIN_EMAILS=you@example.com \
  INTEGRATION_ENCRYPTION_KEY="$(openssl rand -base64 32)" \
  SECRET_STORE_ENCRYPTION_KEY="$(openssl rand -base64 32)"
fly deploy --ha=false
```

**Always deploy with `--ha=false`** and never `fly scale count` above 1: by default the first deploy creates two Machines, each with its own empty volume, which would be two separate instances. `auto_stop_machines = "off"` keeps the Machine running (the run worker and realtime publisher work in the background). Setting the keys as secrets keeps them outside the volume, so Litestream works without further steps.

## Docker Compose

`docker-compose.yml` runs the image with a named volume at `/data` (or a host directory) and optional Caddy for automatic HTTPS. Any Linux host with Docker Compose v2.

```sh
cp .env.example .env           # set PUBLIC_URL, FUTUREAUTH_SECRET_KEY, ADMIN_EMAILS
docker compose up -d
```

- The app is published on `127.0.0.1:8080` (`STARKBOT_PORT`). Put your own proxy in front, or enable Caddy: set `COMPOSE_PROFILES=https`, `STARKBOT_DOMAIN=bot.example.com` and `PUBLIC_URL=https://bot.example.com` in `.env` (DNS pointing at the host, ports 80 and 443 reachable).
- `STARKBOT_DATA=/srv/starkbot` uses a host directory instead of the named volume; it must be owned by uid 10001 (`install -d -o 10001 -g 10001 -m 0700 /srv/starkbot`).
- `STARKBOT_IMAGE` selects the tag.

## Backups and restore

### Keep a copy off the disk

Everything under `/data` (the database, `keys.json`, `web backup` files, pre-migrate snapshots, `replaced-*` directories) lives on **one disk**. Losing the disk, deleting the service (on Render that deletes its disk and its snapshots too) or corrupting the database loses all of it; platform disk snapshots are a [last resort](#platform-snapshots). A production instance needs at least one of:

- **[Litestream](#litestream)** to S3-compatible storage (DigitalOcean Spaces, Cloudflare R2, AWS S3): continuous, restored automatically onto an empty disk. Recommended.
- **Regular [admin downloads](#admin-download)** (or `web backup` files copied off the host), e.g. daily from a machine you control with an admin-scoped API key, kept somewhere else.

**Keys set in the environment must be saved separately.** Backups never contain `INTEGRATION_ENCRYPTION_KEY` / `SECRET_STORE_ENCRYPTION_KEY` when they come from the environment (as on Render, where the Blueprint generates them): `?include_keys=true` and `--include-keys` only copy `keys.json`. If the platform's environment is the only copy, deleting the service or editing a variable by mistake makes every stored connection secret unreadable. Copy both values into your password manager (Render: **Environment**, reveal and copy) when the service is created.

### `web backup`

`web backup` writes a consistent snapshot of the live database while the server keeps running: SQLite `VACUUM INTO` over a read-only connection, i.e. one read transaction in WAL mode. The copy is exactly the last committed state when it started, compacted into a single file (no `-wal` needed). It never creates, migrates or locks the database for writers.

```text
web backup [--output DIR] [--include-keys]
```

It writes `starkbot-<UTC time>.db` (0600) into `DIR` (default `${DATA_DIR}/backups`, created 0700), with `--include-keys` also `keys-<UTC time>.json` (a copy of `keys.json`), and prints the written paths. It warns on stderr when the files do not carry both encryption keys (`--include-keys` not given, or keys set in the environment, which it never writes out); it writes no notice file.

It is a subcommand of the server binary rather than a separate binary: the image ships one executable instead of two that would each statically link SQLite, sqlx and tokio, every install of the server has the backup command, and it reuses the server's `DATA_DIR` default and key handling. `web` with no subcommand (or `web serve`) runs the server.

Run it inside the container (the image sets `DATA_DIR=/data`), then copy the files off the host:

| Target | Command |
| --- | --- |
| Compose | `docker compose exec starkbot web backup --include-keys`, then `docker compose cp starkbot:/data/backups ./backups` |
| Droplet | `ssh root@<ip> 'cd /opt/starkbot && docker compose exec starkbot web backup --include-keys'`, then `scp -r root@<ip>:/data/backups ./` |
| Fly.io | `fly ssh console -u starkbot -C "env DATA_DIR=/data web backup --include-keys"`, then `fly ssh sftp get /data/backups/<file>` |
| Render | the admin download below, or `web backup --include-keys` in the dashboard Shell / over SSH (`render ssh srv-<id>`) |

Run it as the server's user (uid 10001, `starkbot`), as all the commands above do. `fly ssh console` connects as root unless given `-u`; a root-run backup creates `/data/backups` owned by root, after which the server can no longer stage admin downloads there (they fail with 503). To repair that: `fly ssh console -C "chown -R 10001:10001 /data/backups"`.

Backups in `/data/backups` sit on the same disk as the database: they protect against mistakes and failed upgrades, not against losing the disk. Copy them elsewhere, and delete old ones.

### Admin download

`GET /api/v3/admin/backup` streams the same snapshot as a tar (`starkbot-backup-<time>.tar`). Admins only (an admin browser session, or an admin-scoped API key); everyone else gets 403.

- Default: `starkbot.db` plus `BACKUP_NOTICE.txt`, which says the encryption keys are not included.
- `?include_keys=true`: `starkbot.db` plus `keys.json`; a `BACKUP_NOTICE.txt` remains only when a key is set in the environment (those are never included: keep them with the backup yourself).

```sh
curl -fsS -H "Authorization: Bearer $STARKBOT_API_KEY" -o starkbot-backup.tar \
  "https://bot.example.com/api/v3/admin/backup?include_keys=true"
```

The snapshot is staged in `${DATA_DIR}/backups` while it streams and removed when the download ends or is aborted. It needs free space of the database size plus 10 %, otherwise the download is refused with 507 `insufficient_storage`; one download runs at a time (409 while another is in progress). A tar with `keys.json` decrypts every connection secret: store it like a password.

### Restoring a snapshot

A backup file goes back where the database lives, with the server stopped. Always in this order:

1. Stop the server.
2. **Delete `starkbot.db-wal` and `starkbot.db-shm` first, as a step of its own.** They belong to the database being replaced; left next to the restored file they are replayed into it (old data comes back silently, or the database is reported malformed). A clean stop checkpoints and removes the WAL, but a crash or kill does not, so never skip this step.
3. Copy the database to `starkbot.db`.
4. Copy `keys.json` only if the backup has one. Otherwise set `INTEGRATION_ENCRYPTION_KEY` and `SECRET_STORE_ENCRYPTION_KEY` in the environment to the values that were in use (an existing `keys.json` on the disk stays).
5. Make the files owned by uid 10001 with mode 0600.
6. Start the server. It applies any newer migrations when it starts.

Docker Compose (backups in `./backups` on the host):

```sh
docker compose stop starkbot
docker compose run --rm --no-deps --user 0 --entrypoint sh -v "$PWD/backups:/restore:ro" starkbot -c '
  set -e
  rm -f /data/starkbot.db-wal /data/starkbot.db-shm
  cp /restore/starkbot-<time>.db /data/starkbot.db
  if [ -f /restore/keys-<time>.json ]; then cp /restore/keys-<time>.json /data/keys.json; fi
  chown 10001:10001 /data/starkbot.db && chmod 600 /data/starkbot.db
  if [ -f /data/keys.json ]; then chown 10001:10001 /data/keys.json && chmod 600 /data/keys.json; fi'
docker compose start starkbot
```

Droplet (as root on the host, where the volume is `/data`):

```sh
systemctl stop starkbot
rm -f /data/starkbot.db-wal /data/starkbot.db-shm
cp starkbot-<time>.db /data/starkbot.db
if [ -f keys-<time>.json ]; then cp keys-<time>.json /data/keys.json; fi
chown 10001:10001 /data/starkbot.db && chmod 600 /data/starkbot.db
if [ -f /data/keys.json ]; then chown 10001:10001 /data/keys.json && chmod 600 /data/keys.json; fi
systemctl start starkbot
```

With Litestream enabled, also point `LITESTREAM_REPLICA_URL` at a new path (e.g. append `-restored-20261205`), so the restored database starts a fresh replica instead of mixing with the history it was cut from.

### Restore drop (Render, Fly.io, any host)

Render and Fly.io give no file access to a stopped service's disk. Instead, place the backup at `/data/restore/starkbot.db` while the server runs; the image's entrypoint installs it at the **next start**, before the server opens the database:

- the current `starkbot.db`, its `-wal`/`-shm` and Litestream's local state (`.starkbot.db-litestream`) move to `/data/backups/replaced-<UTC time>/` (the server keeps the newest 2 such directories, deleting older ones at its next start);
- `/data/restore/starkbot.db` becomes `/data/starkbot.db` (mode 0600); `/data/restore/keys.json`, when present, replaces `keys.json` the same way (the old one goes to the same `replaced-*` directory);
- the log says `starkbot-entrypoint: installed /data/restore/starkbot.db as /data/starkbot.db; the replaced database is in …`.

Only the server start consumes a drop (`web backup` and other commands ignore it). The files must be owned by uid 10001 (the server's user); the entrypoint refuses to start otherwise and moves nothing. Upload to a temporary name and rename it, keys before the database, so a broken or half-finished upload is never installed.

The drop must be a SQLite database: the entrypoint checks its 16-byte header (`SQLite format 3\0`, plus `PRAGMA integrity_check` when `sqlite3` is installed; the image has none) **before anything moves**. Anything else (an admin download's tar that was not unpacked, a `.gz`, an HTML error page saved by `curl -o`) is renamed `/data/starkbot.db.rejected-<UTC time>`, the log says `starkbot-entrypoint: rejected /data/restore/starkbot.db: <why>; …`, and the existing database boots unchanged (a `restore/keys.json` stays where it is; remove it or retry with a correct database). Delete the rejected file once you have looked at it.

On Render, over [SSH](https://render.com/docs/ssh) (`render ssh srv-…`, or the dashboard's **Connect → SSH** command):

```sh
# keys first, only if the backup has them:
ssh srv-<id>@ssh.<region>.render.com 'mkdir -p /data/restore && cat >/data/restore/.keys && mv /data/restore/.keys /data/restore/keys.json' <keys-<time>.json
ssh srv-<id>@ssh.<region>.render.com 'mkdir -p /data/restore && cat >/data/restore/.upload && mv /data/restore/.upload /data/restore/starkbot.db' <starkbot-<time>.db
ssh srv-<id>@ssh.<region>.render.com 'id -u; ls -ln /data/restore'   # expect 10001 as the owner
render restart srv-<id>          # or Manual Deploy; the drop is installed at boot
```

From an admin download (`GET /api/v3/admin/backup`), unpack the tar first: it holds `starkbot.db` and, with `?include_keys=true`, `keys.json`.

A snapshot already on the disk (a `web backup` file or a [pre-migrate snapshot](#upgrades-and-rollback) under `/data/backups`) needs no upload: `cp /data/backups/<file>.db /data/restore/.upload && mv /data/restore/.upload /data/restore/starkbot.db` in the Render Shell or over SSH, then restart.

On Fly.io, `fly ssh sftp shell` (`put backup.db /tmp/backup.db`) uploads as root, so install it as the `starkbot` user: `fly ssh console -u starkbot -C "sh -c 'mkdir -p /data/restore && cp /tmp/backup.db /data/restore/.upload && mv /data/restore/.upload /data/restore/starkbot.db'"`, then `fly machine restart <machine-id>`.

The restore drop needs an image that has it (this repository from December 2026 on); an older image ignores `/data/restore`.

### Litestream

Optional continuous replication of the database to S3-compatible storage, built into the image. Set:

| Variable | |
| --- | --- |
| `LITESTREAM_REPLICA_URL` | Enables it, e.g. `s3://my-bucket/starkbot` |
| `LITESTREAM_ACCESS_KEY_ID`, `LITESTREAM_SECRET_ACCESS_KEY` | Bucket credentials |
| `LITESTREAM_ENDPOINT` | S3-compatible endpoint (not for AWS S3) |
| `LITESTREAM_REGION` | Bucket region (AWS S3; R2 uses `auto`) |
| `INTEGRATION_ENCRYPTION_KEY`, `SECRET_STORE_ENCRYPTION_KEY` | Required with Litestream ([why](#encryption-keys)) |

| Provider | `LITESTREAM_REPLICA_URL` | `LITESTREAM_ENDPOINT` | `LITESTREAM_REGION` |
| --- | --- | --- | --- |
| DigitalOcean Spaces | `s3://<space>/starkbot` | `https://<region>.digitaloceanspaces.com` | `<region>` (e.g. `nyc3`) |
| Cloudflare R2 | `s3://<bucket>/starkbot` | `https://<account_id>.r2.cloudflarestorage.com` | `auto` |
| AWS S3 | `s3://<bucket>/starkbot` | (empty) | `<region>` |

Use a dedicated bucket (or prefix) and credentials scoped to it.

At start, when `LITESTREAM_REPLICA_URL` is set, the entrypoint (`deploy/docker/entrypoint.sh`) checks the keys, writes the Litestream configuration, restores `/data/starkbot.db` from the replica **if the file is missing** (`litestream restore -if-db-not-exists -if-replica-exists`: no replica yet is not an error), then runs `litestream replicate -exec /usr/local/bin/web`, which starts the server and replicates continuously. Other commands (`web backup`) run without it. Litestream `0.5.19` is pinned and checksum-verified in the Dockerfile; its defaults apply (1 s sync interval, daily snapshots kept 24 hours).

Monitoring: a failing replica (bad credentials, unreachable endpoint, full bucket) does not stop the server, so watch it. The entrypoint enables Litestream's control socket (`/tmp/litestream.sock`) and passes `LITESTREAM_STATUS_URL=unix:///tmp/litestream.sock` to the server, which reads the last successful replica sync from it (Litestream refreshes it about every second, also when idle). `/health/ready` and `GET /api/v3/admin/storage` report `replication: {enabled, last_sync_at, lag_seconds}` and `replication_stale`, true when the last sync is more than 5 minutes old (or unknown 5 minutes after start). Readiness stays 200 either way; point an uptime monitor's keyword check at `"replication_stale":false`. By hand: `litestream list -socket /tmp/litestream.sock` in the container, and the `level=ERROR` lines in the logs.

Disaster recovery: start a new instance with the same environment on an **empty** `/data` (new disk, new volume, new Machine). It restores the latest replicated state at boot; browser sessions and API keys keep working because they live in the database.

Point-in-time restore, from any machine with the `litestream` CLI and the bucket credentials:

```sh
export LITESTREAM_ACCESS_KEY_ID=... LITESTREAM_SECRET_ACCESS_KEY=...
litestream restore -o restored.db -timestamp 2026-12-05T09:30:00Z \
  "s3://my-bucket/starkbot?endpoint=https://nyc3.digitaloceanspaces.com&region=nyc3"
```

Then restore `restored.db` as a [snapshot](#restoring-a-snapshot).

### Platform snapshots

- **Render**: persistent disks are snapshotted automatically (daily, kept 7 days) and restored from the service's **Disks** page. Render's [disk documentation](https://render.com/docs/disks) warns against restoring a snapshot of a disk holding a live database (it may come back corrupted), so treat disk snapshots as a last resort: restore from a `web backup`, pre-migrate snapshot, admin download or Litestream through the [restore drop](#restore-drop-render-flyio-any-host) instead.
- **DigitalOcean**: volumes are not covered by Droplet backups. Snapshot the volume (`doctl compute volume snapshot <volume-id> --snapshot-name starkbot-$(date +%Y%m%d)`, e.g. from cron) or use Litestream to Spaces. To restore, create a volume from the snapshot (`doctl compute volume create starkbot-restored --snapshot <snapshot-id> --size <GB>GiB`) and re-run the deploy script with `--volume starkbot-restored`: it attaches the volume, stops the app, moves `/data` onto it and starts again. Keep passing `--volume` on later runs; detach the old volume once satisfied (`doctl compute volume-action detach <old-volume-id> <droplet-id>`).
- **Fly.io**: volumes are snapshotted daily (`snapshot_retention = 14` days in `fly.toml`); `fly volumes snapshots list <volume-id>`. To restore, `fly volumes create starkbot_data --snapshot-id <snapshot-id> --region <region>`, stop the Machine (`fly machine stop <machine-id>`), start a copy on the new volume (`fly machine clone <machine-id> --attach-volume <new-volume-id>:/data`), check it, then `fly machine destroy <machine-id>`. Never run both Machines at once.

## Upgrades and rollback

Migrations run at boot and only move forward. Before applying new migrations to a database that already has some, the server writes a pre-migrate snapshot, `/data/backups/pre-migrate-<from>-to-<to>-<UTC time>.db` (0600, the database only, no keys). It first prunes older pre-migrate snapshots to the newest 1, so at most 2 remain with the new one, then requires free space of at least 1.2× the database plus its WAL; otherwise the snapshot is skipped with a warning. Still take your own backup (`web backup --include-keys`) and copy it off the disk before upgrading.

**A rollback cannot cross a migration.** An older image fails at boot on a database migrated by a newer one (images from December 2026 on say "this database was upgraded by a newer starkbot-exa (migration N); restore the pre-migrate snapshot or run a newer image"; older ones fail with "migration N was previously applied but is missing"). So Render's **Rollback** button (or redeploying an older tag anywhere) works only when the deploy being undone added no migration; on a service with a disk the old instance has already stopped, so a failed rollback is downtime. To go back across one:

1. While the newer version still runs, stage the pre-migrate snapshot as a [restore drop](#restore-drop-render-flyio-any-host): `cp /data/backups/pre-migrate-<…>.db /data/restore/.upload && mv /data/restore/.upload /data/restore/starkbot.db` (Render Shell or SSH; Fly `fly ssh console -u starkbot`; Compose `docker compose exec starkbot sh -c '…'`).
2. Roll back (Render **Rollback**, or deploy the older tag). The older image's entrypoint installs the snapshot before its server starts. Everything written after the upgrade is lost; the newer database is kept under `/data/backups/replaced-<time>/`. A Render Rollback turns auto-deploy off: re-enable it once `main` is fixed ([Render](#render)).

The older image must have the restore drop itself (images built from this repository since December 2026). For anything older, stop the service and restore by hand where the host allows it ([Restoring a snapshot](#restoring-a-snapshot)).

| Target | Upgrade |
| --- | --- |
| Compose | `docker compose pull && docker compose up -d` (or change `STARKBOT_IMAGE` first) |
| Droplet | re-run `deploy/digitalocean/deploy.sh` with the same arguments (optionally `--image`) |
| Fly.io | `fly deploy --ha=false` (or `fly deploy --ha=false --image ghcr.io/ethereumdegen/starkbot-exa:sha-<sha10>`) |
| Render (live service, Dockerfile shape) | push to `main`; Render deploys it once CI passes (Auto-Deploy: After CI Checks Pass) |
| Render (image shape) | **Manual Deploy** (pulls the tag again), or change `image.url` |

Each upgrade restarts the single instance: expect 15–25 s of downtime on Render (measured), a few seconds on Compose, the Droplet and Fly.io. The server stops gracefully on SIGTERM (the run worker releases its lease and running work stays recoverable); the Compose file and `fly.toml` allow 60 seconds for it, Render a fixed 30 seconds.

## Why not DigitalOcean App Platform

App Platform has no persistent volumes: a container's filesystem is discarded on every deploy, restart and scale event, so `/data` (the database and `keys.json`) would be lost. During a deploy it also starts the new container before stopping the old one, so two processes would write to the instance's state at once. Litestream alone does not fix this: it could restore at each boot, but the overlapping old and new containers would both replicate into the same replica. Use a Droplet with a volume instead (`deploy/digitalocean/`).
