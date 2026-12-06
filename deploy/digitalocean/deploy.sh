#!/usr/bin/env bash
# Creates or updates starkbot-exa on a DigitalOcean Droplet with doctl.
#
#   deploy/digitalocean/deploy.sh --env-file ./starkbot.env [--domain bot.example.com] [--region nyc3]
#
# First run: imports your SSH public key (when DigitalOcean does not have it yet), creates
# a block storage volume ("<name>-data", ext4) and an Ubuntu LTS Droplet with the volume
# attached. cloud-init installs Docker, mounts the volume at /data and installs the
# `starkbot` systemd unit, which runs docker-compose.yml from this repository: the GHCR
# image plus Caddy (automatic HTTPS for --domain, or <ip>.sslip.io without one), both with
# `restart: unless-stopped`. Then the environment file is copied over SSH into a
# root-only file (/opt/starkbot/.env, mode 0600), never into cloud-init user data (which
# any process on the Droplet can read from the metadata service), and the unit starts.
#
# Re-running is safe: existing resources are reused, Docker is installed over SSH when
# missing (which also recovers a Droplet whose first cloud-init run failed), the compose
# file, unit and environment are rewritten, and the unit restarts, pulling the image
# (that is how you upgrade). Nothing is ever deleted.
#
# The env file is .env.example filled in (FUTUREAUTH_SECRET_KEY and ADMIN_EMAILS
# required). PUBLIC_URL, DATA_DIR and the STARKBOT_*/COMPOSE_PROFILES compose settings
# are set by this script.
set -euo pipefail

usage() {
    cat <<'EOF'
Usage: deploy/digitalocean/deploy.sh --env-file FILE [options]

  --env-file FILE     server environment (from .env.example); required
  --name NAME         Droplet name (default: starkbot-exa)
  --volume NAME       block storage volume for /data (default: NAME-data); naming
                      another volume (e.g. one created from a snapshot) moves /data to it
  --region SLUG       DigitalOcean region (default: nyc3)
  --size SLUG         Droplet size (default: s-1vcpu-1gb)
  --volume-size GB    volume size on creation (default: 10)
  --domain DOMAIN     public hostname with an A record pointing at the Droplet
                      (default: <ip>.sslip.io)
  --image REF         container image (default: ghcr.io/ethereumdegen/starkbot-exa:single-tenant)
  --ssh-key FILE      SSH public key (default: ~/.ssh/id_ed25519.pub, else ~/.ssh/id_rsa.pub)
  -h, --help          this help
EOF
}

name=starkbot-exa
region=nyc3
size=s-1vcpu-1gb
volume_size=10
domain=
image=ghcr.io/ethereumdegen/starkbot-exa:single-tenant
env_file=
ssh_key=
volume_name=
droplet_image=ubuntu-24-04-x64

die() {
    echo "error: $*" >&2
    exit 1
}
log() {
    echo "==> $*" >&2
}

while [ "$#" -gt 0 ]; do
    case "$1" in
        --env-file) env_file=${2:?--env-file needs a value}; shift 2 ;;
        --name) name=${2:?--name needs a value}; shift 2 ;;
        --volume) volume_name=${2:?--volume needs a value}; shift 2 ;;
        --region) region=${2:?--region needs a value}; shift 2 ;;
        --size) size=${2:?--size needs a value}; shift 2 ;;
        --volume-size) volume_size=${2:?--volume-size needs a value}; shift 2 ;;
        --domain) domain=${2:?--domain needs a value}; shift 2 ;;
        --image) image=${2:?--image needs a value}; shift 2 ;;
        --ssh-key) ssh_key=${2:?--ssh-key needs a value}; shift 2 ;;
        -h | --help) usage; exit 0 ;;
        *) usage >&2; die "unknown argument: $1" ;;
    esac
done

[ -n "$env_file" ] || { usage >&2; die "--env-file is required"; }
[ -f "$env_file" ] || die "$env_file does not exist"
[[ "$name" =~ ^[a-z][a-z0-9-]{0,56}$ ]] || die "--name must be lowercase letters, digits and hyphens, starting with a letter"
volume_name=${volume_name:-$name-data}
[[ "$volume_name" =~ ^[a-z][a-z0-9-]{0,63}$ ]] || die "--volume must be lowercase letters, digits and hyphens, starting with a letter"
[[ "$volume_size" =~ ^[1-9][0-9]*$ ]] || die "--volume-size must be a whole number of GB"
if [ -n "$domain" ]; then
    [[ "$domain" =~ ^[A-Za-z0-9.-]+$ ]] || die "--domain must be a bare hostname"
fi

for tool in doctl ssh ssh-keygen base64; do
    command -v "$tool" >/dev/null || die "$tool is required"
done
doctl account get >/dev/null || die "doctl is not authenticated (run: doctl auth init)"

script_dir=$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)
compose_file="$script_dir/../../docker-compose.yml"
[ -f "$compose_file" ] || die "$compose_file not found"

# The last value of KEY in the env file, without surrounding quotes.
env_value() {
    sed -n -E "s/^(export[[:space:]]+)?$1=//p" "$env_file" | tail -n 1 | sed -E "s/^['\"](.*)['\"]$/\1/"
}
for required in FUTUREAUTH_SECRET_KEY ADMIN_EMAILS; do
    [ -n "$(env_value "$required")" ] || die "$required must be set in $env_file"
done
if [ -n "$(env_value LITESTREAM_REPLICA_URL)" ]; then
    for required in INTEGRATION_ENCRYPTION_KEY SECRET_STORE_ENCRYPTION_KEY; do
        [ -n "$(env_value "$required")" ] || die "$required must be set in $env_file when LITESTREAM_REPLICA_URL is set (docs/hosting.md, Litestream)"
    done
fi

# ── SSH key ──────────────────────────────────────────────────────────────────
if [ -z "$ssh_key" ]; then
    for candidate in "$HOME/.ssh/id_ed25519.pub" "$HOME/.ssh/id_rsa.pub"; do
        if [ -f "$candidate" ]; then
            ssh_key=$candidate
            break
        fi
    done
fi
if [ -z "$ssh_key" ] || [ ! -f "$ssh_key" ]; then
    die "no SSH public key found; pass --ssh-key"
fi
fingerprint=$(ssh-keygen -E md5 -lf "$ssh_key" | awk '{print $2}' | sed 's/^MD5://')
if grep -qx "$fingerprint" <<<"$(doctl compute ssh-key list --format FingerPrint --no-header)"; then
    log "SSH key $fingerprint is already in DigitalOcean"
else
    log "importing SSH key $ssh_key"
    doctl compute ssh-key import "$name-$(hostname -s)" --public-key-file "$ssh_key" >/dev/null
fi
ssh_opts=(-o StrictHostKeyChecking=accept-new -o ConnectTimeout=10 -o BatchMode=yes)
if [ -f "${ssh_key%.pub}" ]; then
    ssh_opts+=(-i "${ssh_key%.pub}")
fi

# ── Files installed on the Droplet ───────────────────────────────────────────
mount_script() {
    cat <<'EOF'
#!/bin/sh
# Mounts the DigitalOcean volume named $1 at /data (idempotent), owned by the image's uid.
set -eu
dev="/dev/disk/by-id/scsi-0DO_Volume_$1"
tries=0
while [ ! -e "$dev" ]; do
    tries=$((tries + 1))
    [ "$tries" -le 60 ] || { echo "volume $1 is not attached" >&2; exit 1; }
    sleep 2
done
# Format only a volume without any filesystem signature.
blkid "$dev" >/dev/null 2>&1 || mkfs.ext4 -q "$dev"
real=$(readlink -f "$dev")
# DigitalOcean may also auto-mount the volume at /mnt/<name>; it belongs at /data only.
findmnt -rn -S "$real" -o TARGET | while read -r target; do
    [ "$target" = /data ] || umount "$target"
done
# Another volume on /data (moving to a restored volume): stop the app and unmount it.
current=$(findmnt -rn -o SOURCE /data || true)
if [ -n "$current" ] && [ "$(readlink -f "$current")" != "$real" ]; then
    systemctl stop starkbot.service || true
    umount /data
fi
sed -i -e "\#^${dev}[[:space:]]#d" -e "\#[[:space:]]/data[[:space:]]#d" /etc/fstab
echo "$dev /data ext4 defaults,nofail,discard,noatime 0 2" >>/etc/fstab
systemctl daemon-reload
mkdir -p /data
mountpoint -q /data || mount /data
chown 10001:10001 /data
chmod 0700 /data
EOF
}

unit_file() {
    cat <<'EOF'
[Unit]
Description=starkbot-exa (Docker Compose: app and Caddy)
Requires=docker.service
After=docker.service network-online.target
Wants=network-online.target
RequiresMountsFor=/data
ConditionPathExists=/opt/starkbot/.env

[Service]
Type=oneshot
RemainAfterExit=yes
WorkingDirectory=/opt/starkbot
ExecStartPre=-/usr/bin/docker compose pull --quiet
ExecStart=/usr/bin/docker compose up -d --remove-orphans
ExecStop=/usr/bin/docker compose stop
TimeoutStartSec=900
TimeoutStopSec=120

[Install]
WantedBy=multi-user.target
EOF
}

b64() {
    base64 | tr -d '\n'
}

cloud_init() {
    cat <<EOF
#cloud-config
package_update: true
packages:
  - docker.io
  - docker-compose-v2
write_files:
  - path: /opt/starkbot/docker-compose.yml
    permissions: "0644"
    encoding: b64
    content: $(b64 <"$compose_file")
  - path: /opt/starkbot/mount-data.sh
    permissions: "0755"
    encoding: b64
    content: $(mount_script | b64)
  - path: /etc/systemd/system/starkbot.service
    permissions: "0644"
    encoding: b64
    content: $(unit_file | b64)
runcmd:
  - [chmod, "0700", /opt/starkbot]
  - [/opt/starkbot/mount-data.sh, "$volume_name"]
  - [systemctl, daemon-reload]
  - [systemctl, enable, --now, docker.service]
  - [systemctl, enable, starkbot.service]
EOF
}

# ── Volume ───────────────────────────────────────────────────────────────────
volume=$(doctl compute volume list --format ID,Name,Region --no-header | awk -v n="$volume_name" '$2 == n {print $1, $3}')
if [ -z "$volume" ]; then
    log "creating volume $volume_name (${volume_size} GiB, $region)"
    volume_id=$(doctl compute volume create "$volume_name" --region "$region" --size "${volume_size}GiB" \
        --fs-type ext4 --desc "starkbot-exa /data" --format ID --no-header)
else
    read -r volume_id volume_region <<<"$volume"
    [ "$volume_region" = "$region" ] || die "volume $volume_name exists in $volume_region, not $region (pass --region $volume_region)"
    log "reusing volume $volume_name ($volume_id)"
fi

# ── Droplet ──────────────────────────────────────────────────────────────────
droplet=$(doctl compute droplet list --format ID,Name,PublicIPv4,Region --no-header | awk -v n="$name" '$2 == n {print $1, $3, $4}')
if [ -z "$droplet" ]; then
    log "creating Droplet $name ($size, $droplet_image, $region)"
    user_data=$(mktemp)
    trap 'rm -f "$user_data"' EXIT
    cloud_init >"$user_data"
    read -r droplet_id ip <<<"$(doctl compute droplet create "$name" --region "$region" --size "$size" \
        --image "$droplet_image" --ssh-keys "$fingerprint" --volumes "$volume_id" \
        --user-data-file "$user_data" --enable-monitoring --tag-names starkbot-exa \
        --wait --format ID,PublicIPv4 --no-header)"
    rm -f "$user_data"
    trap - EXIT
else
    read -r droplet_id ip droplet_region <<<"$droplet"
    [ "$droplet_region" = "$region" ] || die "Droplet $name exists in $droplet_region, not $region (pass --region $droplet_region)"
    log "reusing Droplet $name ($droplet_id, $ip)"
    attached=$(doctl compute volume get "$volume_id" --format DropletIDs --no-header)
    if ! grep -qw "$droplet_id" <<<"$attached"; then
        log "attaching volume $volume_name to $name"
        doctl compute volume-action attach "$volume_id" "$droplet_id" --wait >/dev/null
    fi
fi
[ -n "$ip" ] || die "the Droplet has no public IPv4 address yet; re-run in a minute"

site=${domain:-${ip//./-}.sslip.io}
public_url="https://$site"
if [ -n "$domain" ] && command -v dig >/dev/null; then
    resolved=$(dig +short A "$domain" | tail -n 1)
    if [ "$resolved" != "$ip" ]; then
        echo "warning: $domain resolves to '${resolved:-nothing}', not $ip. Caddy obtains the certificate once the A record points at the Droplet." >&2
    fi
fi

# ── Configure and (re)start over SSH ─────────────────────────────────────────
# Runs a command line on the Droplet; arguments are joined and expanded by the remote shell.
remote() {
    # shellcheck disable=SC2029 # client-side expansion of the command line is intended
    ssh "${ssh_opts[@]}" "root@$ip" "$@"
}
log "waiting for SSH on $ip"
tries=0
until remote true 2>/dev/null; do
    tries=$((tries + 1))
    [ "$tries" -le 60 ] || die "SSH to root@$ip did not come up"
    sleep 5
done
log "waiting for cloud-init to finish"
# shellcheck disable=SC2016 # $? is evaluated by the remote shell
if ! remote 'cloud-init status --wait >/dev/null; rc=$?; [ "$rc" -eq 0 ] || [ "$rc" -eq 2 ]'; then
    # cloud-init runs once per Droplet, so a failed first boot (an apt outage, say) is
    # never retried by it: the steps below install everything it would have, idempotently.
    echo "warning: cloud-init failed on the Droplet (ssh root@$ip cloud-init status --long); installing over SSH instead" >&2
fi
log "installing Docker (skipped when present)"
remote 'command -v docker >/dev/null && docker compose version >/dev/null 2>&1 || {
    export DEBIAN_FRONTEND=noninteractive
    apt-get -o DPkg::Lock::Timeout=600 update -q &&
    apt-get -o DPkg::Lock::Timeout=600 install -y -q docker.io docker-compose-v2
}' || die "installing Docker on the Droplet failed; fix the cause (ssh root@$ip) and re-run"
remote 'systemctl enable --now docker.service >/dev/null 2>&1' || die "docker.service did not start on the Droplet"

env_tmp=$(mktemp)
trap 'rm -f "$env_tmp"' EXIT
chmod 600 "$env_tmp"
{
    grep -v -E '^(export[[:space:]]+)?(PUBLIC_URL|DATA_DIR|STARKBOT_IMAGE|STARKBOT_DATA|STARKBOT_DOMAIN|STARKBOT_PORT|COMPOSE_PROFILES|TRUST_PROXY_HEADERS)=' "$env_file" || true
    echo
    echo "# Set by deploy/digitalocean/deploy.sh"
    echo "PUBLIC_URL=$public_url"
    echo "STARKBOT_IMAGE=$image"
    echo "STARKBOT_DATA=/data"
    echo "STARKBOT_PORT=127.0.0.1:8080"
    echo "STARKBOT_DOMAIN=$site"
    echo "COMPOSE_PROFILES=https"
    # Caddy appends X-Forwarded-For; the app port is bound to 127.0.0.1 only.
    echo "TRUST_PROXY_HEADERS=1"
} >"$env_tmp"

log "installing configuration"
remote 'install -d -m 0700 /opt/starkbot'
remote 'cat >/opt/starkbot/docker-compose.yml' <"$compose_file"
mount_script | remote 'cat >/opt/starkbot/mount-data.sh && chmod 0755 /opt/starkbot/mount-data.sh'
unit_file | remote 'cat >/etc/systemd/system/starkbot.service'
remote 'umask 077 && cat >/opt/starkbot/.env.new && mv /opt/starkbot/.env.new /opt/starkbot/.env' <"$env_tmp"
rm -f "$env_tmp"
trap - EXIT
remote "/opt/starkbot/mount-data.sh '$volume_name' && systemctl daemon-reload && systemctl enable starkbot.service >/dev/null 2>&1"
log "starting starkbot-exa ($image)"
remote 'systemctl restart starkbot.service'

cat <<EOF

starkbot-exa is running on $name ($ip): $public_url
(Caddy obtains the TLS certificate on the first request; give it a minute.)

Next steps:
  1. Check readiness:   curl $public_url/health/ready
  2. In the futureauth dashboard, set the magic-link callback to $public_url/sign-in/verify.
     Then open $public_url/sign-in and sign in with an ADMIN_EMAILS address.
  3. Back up:           ssh root@$ip 'cd /opt/starkbot && docker compose exec starkbot web backup --include-keys'
     and snapshot the volume regularly:
                        doctl compute volume snapshot $volume_id --snapshot-name $volume_name-\$(date +%Y%m%d)
  4. Upgrade:           re-run this script (optionally with --image <tag>).
  Logs:                 ssh root@$ip 'cd /opt/starkbot && docker compose logs -f starkbot'
EOF
