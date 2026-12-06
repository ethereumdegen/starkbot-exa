#!/bin/sh
# Container entrypoint. Runs the given command (the image default is the server,
# /usr/local/bin/web). Before the server starts:
#   1. Restore drop: when ${DATA_DIR}/restore/starkbot.db exists, the current database
#      (with its -wal/-shm) moves to ${DATA_DIR}/backups/replaced-<UTC time>/ and the
#      restore file takes its place; ${DATA_DIR}/restore/keys.json, when present,
#      replaces keys.json the same way. This is the restore path on hosts without file
#      access to a stopped service (Render); see docs/hosting.md ("Restoring"). A drop
#      that is not a SQLite database (no "SQLite format 3\0" header, or a failed
#      PRAGMA integrity_check when sqlite3 is installed) is renamed
#      ${DATA_DIR}/starkbot.db.rejected-<UTC time> and nothing moves.
#   2. When LITESTREAM_REPLICA_URL is set, the server runs under Litestream:
#      a. INTEGRATION_ENCRYPTION_KEY and SECRET_STORE_ENCRYPTION_KEY must be set in the
#         environment (Litestream replicates only the database; see docs/hosting.md)
#         and match keys.json when it exists (compared without surrounding whitespace,
#         as the server does);
#      b. when ${DATA_DIR}/starkbot.db is missing, it is restored from the replica (a
#         replica that does not exist yet is not an error: first boot);
#      c. `litestream replicate -exec` starts the server and replicates continuously.
#         Its control socket listens on ${TMPDIR:-/tmp}/litestream.sock and the server
#         gets LITESTREAM_STATUS_URL=unix://<that path>, from which /health/ready and
#         the admin storage view report the last replica sync (replication_stale).
# Optional: LITESTREAM_ENDPOINT (S3-compatible endpoint URL: DigitalOcean Spaces,
# Cloudflare R2, MinIO), LITESTREAM_REGION. Credentials come from
# LITESTREAM_ACCESS_KEY_ID / LITESTREAM_SECRET_ACCESS_KEY (read by Litestream itself).
set -eu

if [ "$#" -eq 0 ]; then
    set -- /usr/local/bin/web
fi

# Only the server is wrapped: `web backup` and other commands run as given.
serving=false
case "$1" in
    web | /usr/local/bin/web)
        if [ "$#" -eq 1 ] || { [ "$#" -eq 2 ] && [ "$2" = serve ]; }; then
            serving=true
        fi
        ;;
esac
if [ "$serving" != true ]; then
    exec "$@"
fi

data_dir="${DATA_DIR:-/data}"
db="$data_dir/starkbot.db"

log() {
    echo "starkbot-entrypoint: $*" >&2
}

fail() {
    log "$*"
    exit 1
}

# ── Restore drop ─────────────────────────────────────────────────────────────
restore_dir="$data_dir/restore"

# Why the file $1 is not a SQLite database, or nothing when it is one: the 16-byte
# header "SQLite format 3\0", then (when sqlite3 is installed; the image has none)
# PRAGMA integrity_check.
not_sqlite() {
    # LC_ALL=C: tr treats the bytes as bytes; a literal "@" maps away so only NUL matches.
    header=$(head -c 16 "$1" | LC_ALL=C tr '\000@' '@#')
    if [ "$header" != "SQLite format 3@" ]; then
        echo "it does not start with the SQLite header (the admin download's tar not unpacked, a .gz, an HTML error page?)"
        return
    fi
    if command -v sqlite3 >/dev/null 2>&1; then
        check=$(sqlite3 -readonly "$1" 'PRAGMA integrity_check' 2>&1 || true)
        if [ "$check" != ok ]; then
            echo "PRAGMA integrity_check failed: $(printf '%s' "$check" | head -n 3 | tr '\n' ' ')"
        fi
    fi
}

if [ -f "$restore_dir/starkbot.db" ]; then
    reason=$(not_sqlite "$restore_dir/starkbot.db")
    if [ -n "$reason" ]; then
        rejected="$data_dir/starkbot.db.rejected-$(date -u +%Y%m%dT%H%M%SZ)"
        mv "$restore_dir/starkbot.db" "$rejected" || fail "cannot move the invalid restore drop to $rejected"
        log "rejected $restore_dir/starkbot.db: $reason; moved it to $rejected; nothing was restored and the existing database boots"
    fi
fi
if [ -f "$restore_dir/starkbot.db" ]; then
    # Checked before anything moves: the server must own (and so be able to chmod and
    # write) the files it will open.
    for file in "$restore_dir/starkbot.db" "$restore_dir/keys.json"; do
        if [ -e "$file" ] && [ -z "$(find "$file" -prune -user "$(id -u)")" ]; then
            fail "$file is not owned by uid $(id -u); nothing was restored. Run: chown $(id -u):$(id -g) $file"
        fi
    done
    replaced="$data_dir/backups/replaced-$(date -u +%Y%m%dT%H%M%SZ)"
    (umask 077 && mkdir -p "$replaced") || fail "cannot create $replaced"
    # Litestream's local state (.starkbot.db-litestream) describes the replaced database;
    # without it Litestream snapshots the restored one and the replica follows it.
    for file in "$db" "$db-wal" "$db-shm" "$data_dir/.starkbot.db-litestream"; do
        if [ -e "$file" ]; then
            mv "$file" "$replaced/" || fail "cannot move $file to $replaced"
        fi
    done
    # A restored database never meets the old WAL: the sidecars are gone before it lands.
    mv "$restore_dir/starkbot.db" "$db" || fail "cannot install $restore_dir/starkbot.db"
    chmod 600 "$db"
    log "installed $restore_dir/starkbot.db as $db; the replaced database is in $replaced"
    if [ -f "$restore_dir/keys.json" ]; then
        if [ -e "$data_dir/keys.json" ]; then
            mv "$data_dir/keys.json" "$replaced/" || fail "cannot move $data_dir/keys.json to $replaced"
        fi
        mv "$restore_dir/keys.json" "$data_dir/keys.json" || fail "cannot install $restore_dir/keys.json"
        chmod 600 "$data_dir/keys.json"
        log "installed $restore_dir/keys.json as $data_dir/keys.json; the replaced keys.json (if any) is in $replaced"
    fi
fi

if [ -z "${LITESTREAM_REPLICA_URL:-}" ]; then
    exec "$@"
fi

# ── Litestream ───────────────────────────────────────────────────────────────
trim() {
    printf '%s' "$1" | sed -e 's/^[[:space:]]*//' -e 's/[[:space:]]*$//'
}

# The value of KEY in keys.json ("KEY": "value", as written by the server), or nothing.
stored_key() {
    [ -f "$data_dir/keys.json" ] || return 0
    sed -n "s/.*\"$1\"[[:space:]]*:[[:space:]]*\"\([^\"]*\)\".*/\1/p" "$data_dir/keys.json"
}

for name in INTEGRATION_ENCRYPTION_KEY SECRET_STORE_ENCRYPTION_KEY; do
    value=$(trim "$(printenv "$name" || true)")
    if [ -z "$value" ]; then
        fail "$name must be set when LITESTREAM_REPLICA_URL is set. Litestream replicates only the database; a database restored without its keys cannot decrypt connection secrets or Secrets Store values. Copy the value from $data_dir/keys.json when it exists (an instance that ran before), otherwise generate one with: openssl rand -base64 32"
    fi
    stored=$(trim "$(stored_key "$name")")
    if [ -n "$stored" ] && [ "$stored" != "$value" ]; then
        fail "$name differs from the value in $data_dir/keys.json, which encrypted this instance's existing secrets. Set $name to the value in $data_dir/keys.json."
    fi
done

# YAML single-quoted scalar.
quote() {
    printf "'%s'" "$(printf '%s' "$1" | sed "s/'/''/g")"
}

tmp="${TMPDIR:-/tmp}"
config="$tmp/litestream.yml"
socket="$tmp/litestream.sock"
(
    umask 077
    {
        echo "socket:"
        echo "  enabled: true"
        echo "  path: $(quote "$socket")"
        echo "dbs:"
        echo "  - path: $(quote "$db")"
        echo "    replica:"
        echo "      url: $(quote "$LITESTREAM_REPLICA_URL")"
        if [ -n "${LITESTREAM_ENDPOINT:-}" ]; then
            echo "      endpoint: $(quote "$LITESTREAM_ENDPOINT")"
        fi
        if [ -n "${LITESTREAM_REGION:-}" ]; then
            echo "      region: $(quote "$LITESTREAM_REGION")"
        fi
    } >"$config"
)

if [ ! -f "$db" ]; then
    log "$db is missing; restoring it from the Litestream replica if one exists"
    # WAL sidecars without their database are orphans; they must not meet a restored file.
    rm -f "$db-wal" "$db-shm"
    litestream restore -config "$config" -no-expand-env -if-db-not-exists -if-replica-exists "$db" \
        || fail "restoring $db from $LITESTREAM_REPLICA_URL failed"
fi

export LITESTREAM_STATUS_URL="unix://$socket"
exec litestream replicate -config "$config" -no-expand-env -exec "$*"
