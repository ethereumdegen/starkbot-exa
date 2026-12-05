#!/bin/sh
# Container entrypoint. Runs the given command (the image default is the server,
# /usr/local/bin/web). When LITESTREAM_REPLICA_URL is set, the server runs under
# Litestream instead:
#   1. INTEGRATION_ENCRYPTION_KEY and SECRET_STORE_ENCRYPTION_KEY must be set in the
#      environment (Litestream replicates only the database; see docs/hosting.md);
#   2. when ${DATA_DIR}/starkbot.db is missing, it is restored from the replica (a
#      replica that does not exist yet is not an error: first boot);
#   3. `litestream replicate -exec` starts the server and replicates continuously.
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
if [ -z "${LITESTREAM_REPLICA_URL:-}" ] || [ "$serving" != true ]; then
    exec "$@"
fi

data_dir="${DATA_DIR:-/data}"
db="$data_dir/starkbot.db"

fail() {
    echo "starkbot-entrypoint: $*" >&2
    exit 1
}

# The value of KEY in keys.json ("KEY": "value", as written by the server), or nothing.
stored_key() {
    [ -f "$data_dir/keys.json" ] || return 0
    sed -n "s/.*\"$1\"[[:space:]]*:[[:space:]]*\"\([^\"]*\)\".*/\1/p" "$data_dir/keys.json"
}

for name in INTEGRATION_ENCRYPTION_KEY SECRET_STORE_ENCRYPTION_KEY; do
    value=$(printenv "$name" || true)
    if [ -z "$value" ]; then
        fail "$name must be set when LITESTREAM_REPLICA_URL is set. Litestream replicates only the database; a database restored without its keys cannot decrypt connection secrets or Secrets Store values. Copy the value from $data_dir/keys.json when it exists (an instance that ran before), otherwise generate one with: openssl rand -base64 32"
    fi
    stored=$(stored_key "$name")
    if [ -n "$stored" ] && [ "$stored" != "$value" ]; then
        fail "$name differs from the value in $data_dir/keys.json, which encrypted this instance's existing secrets. Set $name to the value in $data_dir/keys.json."
    fi
done

# YAML single-quoted scalar.
quote() {
    printf "'%s'" "$(printf '%s' "$1" | sed "s/'/''/g")"
}

config="${TMPDIR:-/tmp}/litestream.yml"
(
    umask 077
    {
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
    echo "starkbot-entrypoint: $db is missing; restoring it from the Litestream replica if one exists" >&2
    # WAL sidecars without their database are orphans; they must not meet a restored file.
    rm -f "$db-wal" "$db-shm"
    litestream restore -config "$config" -no-expand-env -if-db-not-exists -if-replica-exists "$db" \
        || fail "restoring $db from $LITESTREAM_REPLICA_URL failed"
fi

exec litestream replicate -config "$config" -no-expand-env -exec "$*"
