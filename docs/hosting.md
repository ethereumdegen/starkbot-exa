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
| `single-tenant-<sha10>` | each push to `single-tenant-sqlite` (first 10 hex digits of the commit) | no; pin this for controlled upgrades |
| `single-tenant` | the latest push to `single-tenant-sqlite` | yes |
| `latest`, `sha-<sha10>` | pushes to `main`, once this branch is merged | `latest` moves |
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
| `ADMIN_EMAILS` | Comma-separated emails that become admins on first sign-in. Everyone else needs an invitation or an `ALLOWED_EMAIL_DOMAINS` domain. |

`GET /health/ready` answers 200 once these are set and the database answers, 503 naming what is missing otherwise; `GET /health/live` only reports that the process runs.

### futureauth

Create a project in the futureauth dashboard and copy its secret key into `FUTUREAUTH_SECRET_KEY`. Set the project's magic-link callback to `${PUBLIC_URL}/sign-in/verify` (the web app receives `?token=…` there and posts it to `/api/v3/auth/magic-link/verify`). Users sign in at `${PUBLIC_URL}/sign-in` (where invitations point); the CLI's device login is approved at `${PUBLIC_URL}/device`. The former Google redirect URI (`/auth/google/callback`) is gone.

### Encryption keys

Connection secrets (Buildr, OpenAI, Anthropic) and Secrets Store values are encrypted with `INTEGRATION_ENCRYPTION_KEY` and `SECRET_STORE_ENCRYPTION_KEY` (base64 of 32 bytes). When they are not set in the environment, the server generates them once into `/data/keys.json`; environment values win. **Losing the keys makes those secrets unreadable** (everything else survives; connections and secrets would have to be entered again). Never change them once set.

- With a persistent disk only (Compose, Droplet, Fly volume, Render disk), `keys.json` on the disk is enough; include it in backups (`web backup --include-keys`).
- **With Litestream, the keys must be set in the environment.** Litestream replicates only the database, so after a disk loss the restored database would come back without `keys.json`. The entrypoint refuses to start replication when either key is missing from the environment, or differs from an existing `/data/keys.json` (whose values encrypted the existing secrets). For an instance that already ran, copy both values out of `/data/keys.json`; for a new one, `openssl rand -base64 32` twice. Render's blueprint generates both keys in the environment for you.
- The keys are deliberately not stored in the database: a replica or backup would then hold the ciphertext together with its key, so anyone with read access to the bucket would also have every connection secret. Keeping them in the platform's secret store means the bucket alone does not expose them.

## Render

`render.yaml` is a Blueprint for one web service from the prebuilt image with a persistent disk at `/data`.

1. In the Render Dashboard: **New → Blueprint**, select this repository (and the branch carrying `render.yaml`).
2. Fill in the prompted variables: `FUTUREAUTH_SECRET_KEY`, `ADMIN_EMAILS`, optionally `ALLOWED_EMAIL_DOMAINS` and the `LITESTREAM_*` variables (leave them empty to skip replication). `INTEGRATION_ENCRYPTION_KEY` and `SECRET_STORE_ENCRYPTION_KEY` are generated by Render.
3. Apply. The service listens on `https://<name>.onrender.com`; `PUBLIC_URL` falls back to that (`RENDER_EXTERNAL_URL`). With a custom domain, add `PUBLIC_URL=https://<domain>` in the service's Environment.
4. The health check is `/health/ready`.

Cost: a disk needs a paid instance. The blueprint uses `0.5c-512mb` ($7/month) and a 1 GB disk ($0.25/GB/month), about $7.25/month plus any workspace plan fee (render.com/pricing, December 2026). Disks can grow but never shrink.

Notes:

- `numInstances: 1`. A service with a disk cannot scale out, and deploys stop the old instance before starting the new one (a short downtime on each deploy).
- An image-backed service does not redeploy when a new tag is pushed. Deploy from the dashboard (**Manual Deploy**, which pulls the tag again), from a deploy hook, or pin `image.url` to `single-tenant-<sha10>` and change it to upgrade.
- If the GHCR package is private, add registry credentials in Render and reference them under `image.creds`.

## DigitalOcean Droplet

`deploy/digitalocean/deploy.sh` provisions a Droplet with `doctl`. It needs `doctl` (authenticated with `doctl auth init`), `ssh` and an SSH key pair.

1. Copy `.env.example` to a private file (say `starkbot.env`, mode 0600) and set `FUTUREAUTH_SECRET_KEY`, `ADMIN_EMAILS` and any optional settings. `PUBLIC_URL`, `DATA_DIR` and the compose settings are set by the script.
2. Run:

   ```sh
   deploy/digitalocean/deploy.sh --env-file starkbot.env --region nyc3 [--domain bot.example.com]
   ```

   Options: `--name` (default `starkbot-exa`), `--volume` (default `<name>-data`), `--size` (default `s-1vcpu-1gb`, the smallest sensible size: the agent's tools run remotely on Buildr), `--volume-size` in GB (default 10, only on creation), `--image` (default `…:single-tenant`), `--ssh-key` (default `~/.ssh/id_ed25519.pub`, else `id_rsa.pub`).
3. With `--domain`, create an A record for it pointing at the Droplet's IP (the script prints it and warns while DNS does not match). Without one, the site is `https://<ip-with-dashes>.sslip.io`.

What it does, reusing whatever already exists by name:

- imports the SSH public key into DigitalOcean when its fingerprint is not there yet;
- creates the volume `<name>-data` (ext4) in the region;
- creates the Droplet (Ubuntu 24.04 LTS, monitoring enabled) with the volume attached and cloud-init user data that installs Docker (`docker.io`, `docker-compose-v2`), mounts the volume at `/data` (fstab, owned by uid 10001), installs this repository's `docker-compose.yml` to `/opt/starkbot/` and enables the `starkbot` systemd unit (`docker compose pull` then `up -d`; both containers have `restart: unless-stopped`);
- waits for SSH and cloud-init, then copies the environment over SSH to `/opt/starkbot/.env` (root-only, 0600) with `PUBLIC_URL`, `STARKBOT_IMAGE`, `STARKBOT_DATA=/data`, `STARKBOT_DOMAIN` and `COMPOSE_PROFILES=https` (Caddy) added, and restarts the unit. Secrets never go into the user data, which any process on the Droplet can read from the metadata service.

Only Caddy publishes ports (80 and 443); the app listens on 127.0.0.1:8080. Re-running the script is the upgrade path: it rewrites the compose file, unit and environment and restarts, which pulls the image again (pass `--image …:single-tenant-<sha10>` to pin). It never deletes anything.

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

### `web backup`

`web backup` writes a consistent snapshot of the live database while the server keeps running: SQLite `VACUUM INTO` over a read-only connection, i.e. one read transaction in WAL mode. The copy is exactly the last committed state when it started, compacted into a single file (no `-wal` needed). It never creates, migrates or locks the database for writers.

```text
web backup [--output DIR] [--include-keys]
```

It writes `starkbot-<UTC time>.db` (0600) into `DIR` (default `${DATA_DIR}/backups`, created 0700), with `--include-keys` also `keys-<UTC time>.json` (a copy of `keys.json`), and prints the written paths. It warns on stderr when the files do not carry both encryption keys (`--include-keys` not given, or keys set in the environment, which it never writes out).

It is a subcommand of the server binary rather than a separate binary: the image ships one executable instead of two that would each statically link SQLite, sqlx and tokio, every install of the server has the backup command, and it reuses the server's `DATA_DIR` default and key handling. `web` with no subcommand (or `web serve`) runs the server.

Run it inside the container (the image sets `DATA_DIR=/data`), then copy the files off the host:

| Target | Command |
| --- | --- |
| Compose | `docker compose exec starkbot web backup --include-keys`, then `docker compose cp starkbot:/data/backups ./backups` |
| Droplet | `ssh root@<ip> 'cd /opt/starkbot && docker compose exec starkbot web backup --include-keys'`, then `scp -r root@<ip>:/data/backups ./` |
| Fly.io | `fly ssh console -C "env DATA_DIR=/data web backup --include-keys"`, then `fly ssh sftp get /data/backups/<file>` |
| Render | use the admin download below (or the dashboard Shell) |

Backups in `/data/backups` sit on the same disk as the database: they protect against mistakes and failed upgrades, not against losing the disk. Copy them elsewhere, and delete old ones.

### Admin download

`GET /api/v3/admin/backup` streams the same snapshot as a tar (`starkbot-backup-<time>.tar`). Admins only (an admin browser session, or an admin-scoped API key); everyone else gets 403.

- Default: `starkbot.db` plus `BACKUP_NOTICE.txt`, which says the encryption keys are not included.
- `?include_keys=true`: `starkbot.db` plus `keys.json`; a `BACKUP_NOTICE.txt` remains only when a key is set in the environment (those are never included: keep them with the backup yourself).

```sh
curl -fsS -H "Authorization: Bearer $STARKBOT_API_KEY" -o starkbot-backup.tar \
  "https://bot.example.com/api/v3/admin/backup?include_keys=true"
```

The snapshot is staged in `${DATA_DIR}/backups` while it streams (it needs free space about the size of the database) and removed when the download ends or is aborted. A tar with `keys.json` decrypts every connection secret: store it like a password.

### Restoring a snapshot

A backup file goes back where the database lives, with the server stopped. The files must end up owned by uid 10001 with mode 0600, and the old database's `starkbot.db-wal` and `starkbot.db-shm` **must be deleted** (they belong to the database being replaced).

Docker Compose (backups in `./backups` on the host):

```sh
docker compose stop starkbot
docker compose run --rm --no-deps --user 0 --entrypoint sh -v "$PWD/backups:/restore:ro" starkbot -c '
  cp /restore/starkbot-<time>.db /data/starkbot.db &&
  cp /restore/keys-<time>.json /data/keys.json &&
  rm -f /data/starkbot.db-wal /data/starkbot.db-shm &&
  chown 10001:10001 /data/starkbot.db /data/keys.json && chmod 600 /data/starkbot.db /data/keys.json'
docker compose start starkbot
```

Droplet (as root on the host, where the volume is `/data`): `systemctl stop starkbot`, copy the files the same way into `/data`, `rm -f /data/starkbot.db-wal /data/starkbot.db-shm`, `chown 10001:10001` and `chmod 600` them, `systemctl start starkbot`.

Render and Fly.io give no file access to a stopped service's disk: restore there from a [platform snapshot](#platform-snapshots) or [Litestream](#litestream).

- Without `keys.json` in the backup, set `INTEGRATION_ENCRYPTION_KEY` and `SECRET_STORE_ENCRYPTION_KEY` to the values that were in use.
- The server applies any newer migrations when it starts.
- With Litestream enabled, also point `LITESTREAM_REPLICA_URL` at a new path (e.g. append `-restored-20261205`), so the restored database starts a fresh replica instead of mixing with the history it was cut from.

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

Disaster recovery: start a new instance with the same environment on an **empty** `/data` (new disk, new volume, new Machine). It restores the latest replicated state at boot; browser sessions and API keys keep working because they live in the database.

Point-in-time restore, from any machine with the `litestream` CLI and the bucket credentials:

```sh
export LITESTREAM_ACCESS_KEY_ID=... LITESTREAM_SECRET_ACCESS_KEY=...
litestream restore -o restored.db -timestamp 2026-12-05T09:30:00Z \
  "s3://my-bucket/starkbot?endpoint=https://nyc3.digitaloceanspaces.com&region=nyc3"
```

Then restore `restored.db` as a [snapshot](#restoring-a-snapshot).

### Platform snapshots

- **Render**: persistent disks are snapshotted automatically (daily); restore one from the service's **Disks** page. A disk snapshot taken while the server runs is crash-consistent, which SQLite in WAL mode recovers from.
- **DigitalOcean**: volumes are not covered by Droplet backups. Snapshot the volume (`doctl compute volume snapshot <volume-id> --snapshot-name starkbot-$(date +%Y%m%d)`, e.g. from cron) or use Litestream to Spaces. To restore, create a volume from the snapshot (`doctl compute volume create starkbot-restored --snapshot <snapshot-id> --size <GB>GiB`) and re-run the deploy script with `--volume starkbot-restored`: it attaches the volume, stops the app, moves `/data` onto it and starts again. Keep passing `--volume` on later runs; detach the old volume once satisfied (`doctl compute volume-action detach <old-volume-id> <droplet-id>`).
- **Fly.io**: volumes are snapshotted daily (`snapshot_retention = 14` days in `fly.toml`); `fly volumes snapshots list <volume-id>`. To restore, `fly volumes create starkbot_data --snapshot-id <snapshot-id> --region <region>`, stop the Machine (`fly machine stop <machine-id>`), start a copy on the new volume (`fly machine clone <machine-id> --attach-volume <new-volume-id>:/data`), check it, then `fly machine destroy <machine-id>`. Never run both Machines at once.

## Upgrades

Migrations run at boot and only move forward: take a backup (`web backup --include-keys`) before upgrading, and to go back, restore it with the older image.

| Target | Upgrade |
| --- | --- |
| Compose | `docker compose pull && docker compose up -d` (or change `STARKBOT_IMAGE` first) |
| Droplet | re-run `deploy/digitalocean/deploy.sh` with the same arguments (optionally `--image`) |
| Fly.io | `fly deploy --ha=false` (or `fly deploy --ha=false --image ghcr.io/ethereumdegen/starkbot-exa:single-tenant-<sha10>`) |
| Render | **Manual Deploy** (pulls the tag again), or change `image.url` |

Each upgrade restarts the single instance: expect a few seconds of downtime. The server stops gracefully on SIGTERM (the run worker releases its lease and running work stays recoverable); the Compose file and `fly.toml` allow 60 seconds for it.

## Why not DigitalOcean App Platform

App Platform has no persistent volumes: a container's filesystem is discarded on every deploy, restart and scale event, so `/data` (the database and `keys.json`) would be lost. During a deploy it also starts the new container before stopping the old one, so two processes would write to the instance's state at once. Litestream alone does not fix this: it could restore at each boot, but the overlapping old and new containers would both replicate into the same replica. Use a Droplet with a volume instead (`deploy/digitalocean/`).
