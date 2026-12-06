#!/usr/bin/env bash
# Smoke test of a built image (CI runs it on the linux/amd64 build; needs docker, curl,
# jq, python3 and host networking, i.e. a Linux Docker host):
#   deploy/docker/smoke.sh starkbot-exa:ci
# 1. The image boots non-root with small-instance limits, migrates at boot, keeps its
#    state in the /data volume (uid 10001), has no migrate binary, and `web backup` writes
#    a snapshot while the server runs.
# 2. Litestream: an instance replicates to a replica (a file:// replica stands in for
#    S3), a second instance on an empty /data restores from it at boot, and the data
#    written through the API (a bot) and the browser session survive; /health/ready
#    reports a recent replica sync (replication_stale false).
# 3. Restore drop: a `web backup` snapshot placed at /data/restore/starkbot.db replaces
#    the database at the next boot, and the replaced one is kept under /data/backups.
# A local stand-in for the futureauth delivery API records the sign-in codes.
set -euo pipefail

image=${1:?usage: smoke.sh IMAGE}
port=18080
auth_port=18099
url="http://127.0.0.1:$port"
run_id="starkbot-smoke-$$"
work=$(mktemp -d)

cleanup() {
    docker rm --force "$run_id-a" "$run_id-b" "$run_id-c" "$run_id-d" >/dev/null 2>&1 || true
    docker volume rm "$run_id-data" "$run_id-data2" "$run_id-data3" "$run_id-replica" >/dev/null 2>&1 || true
    if [ -n "${auth_pid:-}" ]; then
        kill "$auth_pid" 2>/dev/null || true
    fi
    rm -rf "$work"
}
trap cleanup EXIT

fail() {
    echo "smoke: $*" >&2
    for container in "$run_id-a" "$run_id-b" "$run_id-c" "$run_id-d"; do
        docker logs "$container" 2>&1 | tail -n 40 >&2 || true
    done
    exit 1
}

wait_ready() {
    curl --fail --silent --show-error --retry 30 --retry-connrefused --retry-all-errors --retry-delay 1 \
        "$url/health/ready" | jq --exit-status '.ready == true' >/dev/null || fail "$url/health/ready never became ready"
}

# Litestream's last replica sync, as /health/ready reports it, is recent.
replication_fresh() {
    for _ in $(seq 30); do
        if curl --fail --silent "$url/health/ready" \
            | jq --exit-status '.replication.enabled == true and .replication_stale == false and .replication.lag_seconds < 60' >/dev/null; then
            return 0
        fi
        sleep 1
    done
    fail "/health/ready does not report a fresh Litestream sync: $(curl --silent "$url/health/ready")"
}

# The futureauth stand-in: records each send request as one JSON line.
python3 - "$auth_port" "$work/codes.jsonl" <<'EOF' &
import http.server, json, sys
port, log = int(sys.argv[1]), sys.argv[2]
class Handler(http.server.BaseHTTPRequestHandler):
    def do_POST(self):
        body = self.rfile.read(int(self.headers.get("content-length", 0)))
        with open(log, "a") as f:
            f.write(json.dumps(json.loads(body)) + "\n")
        self.send_response(200)
        self.send_header("content-type", "application/json")
        self.end_headers()
        self.wfile.write(b'{"ok":true}')
    def log_message(self, *args):
        pass
http.server.HTTPServer(("127.0.0.1", port), Handler).serve_forever()
EOF
auth_pid=$!

common_env=(
    -e "PORT=$port"
    -e "PUBLIC_URL=$url"
    -e "FUTUREAUTH_SECRET_KEY=vx_sec_smoke"
    -e "FUTUREAUTH_API_URL=http://127.0.0.1:$auth_port"
    -e "ADMIN_EMAILS=admin@example.com"
)

# ── 1. plain volume ──────────────────────────────────────────────────────────
docker run --detach --name "$run_id-a" --network host --memory 512m --cpus 0.5 \
    "${common_env[@]}" -v "$run_id-data:/data" "$image" >/dev/null
curl --fail --silent --show-error --retry 30 --retry-connrefused --retry-delay 1 \
    "$url/health/live" | jq --exit-status '.status == "ok"' >/dev/null || fail "/health/live"
wait_ready
[ "$(docker exec "$run_id-a" id -u)" = 10001 ] || fail "the server does not run as uid 10001"
docker exec "$run_id-a" sh -c '
    set -e
    test "$DATA_DIR" = /data
    test "$(stat -c %u:%a /data)" = 10001:700
    test -s /data/starkbot.db
    test "$(stat -c %a /data/keys.json)" = 600
    test ! -e /usr/local/bin/migrate && ! command -v migrate
    litestream version
    test -w "$HOME/.ssh" && test "$(stat -c %a "$HOME/.ssh")" = 700
' || fail "image layout"
written=$(docker exec "$run_id-a" web backup --include-keys)
[ "$(printf '%s\n' "$written" | wc -l)" -eq 2 ] || fail "web backup printed: $written"
for path in $written; do
    docker exec "$run_id-a" sh -c "test -s '$path' && test \"\$(stat -c %a '$path')\" = 600" || fail "backup file $path"
done
docker stop --time 60 "$run_id-a" >/dev/null
docker rm "$run_id-a" >/dev/null
echo "smoke: plain volume ok"

# ── 2. Litestream replicate and restore ─────────────────────────────────────
keys=(
    -e "INTEGRATION_ENCRYPTION_KEY=$(openssl rand -base64 32)"
    -e "SECRET_STORE_ENCRYPTION_KEY=$(openssl rand -base64 32)"
)
replica=(-e "LITESTREAM_REPLICA_URL=file:///replica/starkbot" -v "$run_id-replica:/replica")
docker run --rm --user 0 --entrypoint chown -v "$run_id-replica:/replica" "$image" 10001:10001 /replica

# Without the keys in the environment the entrypoint refuses to start.
if docker run --rm --network host "${common_env[@]}" "${replica[@]}" -v "$run_id-data3:/data" "$image" 2>"$work/refused"; then
    fail "Litestream without INTEGRATION_ENCRYPTION_KEY/SECRET_STORE_ENCRYPTION_KEY started"
fi
grep -q 'INTEGRATION_ENCRYPTION_KEY must be set' "$work/refused" || fail "unexpected refusal: $(cat "$work/refused")"

docker run --detach --name "$run_id-b" --network host "${common_env[@]}" "${keys[@]}" "${replica[@]}" \
    -v "$run_id-data2:/data" "$image" >/dev/null
wait_ready
jar="$work/cookies"
curl --fail --silent --show-error -H "Origin: $url" -H 'content-type: application/json' \
    -d '{"email":"admin@example.com"}' "$url/api/v3/auth/code" >/dev/null || fail "send code"
code=$(tail -n 1 "$work/codes.jsonl" | jq --raw-output '.code')
csrf=$(curl --fail --silent --show-error -c "$jar" -H "Origin: $url" -H 'content-type: application/json' \
    -d "{\"email\":\"admin@example.com\",\"code\":\"$code\"}" "$url/api/v3/auth/code/verify" | jq --raw-output '.csrf_token')
[ -n "$csrf" ] && [ "$csrf" != null ] || fail "sign-in"
curl --fail --silent --show-error -b "$jar" -H "Origin: $url" -H "x-csrf-token: $csrf" -H 'content-type: application/json' \
    -d '{"name":"Replicated","color":"#336699"}' "$url/api/v3/bots" >/dev/null || fail "create bot"
sleep 5
docker stop --time 60 "$run_id-b" >/dev/null

# A new instance on an empty volume restores the database from the replica.
docker run --detach --name "$run_id-c" --network host "${common_env[@]}" "${keys[@]}" "${replica[@]}" \
    -v "$run_id-data3:/data" "$image" >/dev/null
wait_ready
grep -q 'restoring it from the Litestream replica' <<<"$(docker logs "$run_id-c" 2>&1)" || fail "no restore at boot"
curl --fail --silent --show-error -b "$jar" "$url/api/v3/bots" \
    | jq --exit-status '[.bots[].name] == ["Replicated"]' >/dev/null || fail "the restored instance lacks the bot or the session"
replication_fresh
snapshot=$(docker exec "$run_id-c" web backup)
docker stop --time 60 "$run_id-c" >/dev/null
echo "smoke: Litestream replicate and restore ok"

# ── 3. restore drop ──────────────────────────────────────────────────────────
# The snapshot of the Litestream instance, dropped into /data/restore of the first
# volume, replaces that volume's database at the next boot. The snapshot carries no
# keys.json (its keys came from the environment), so the restored instance must run
# with the same keys: the server refuses keys that don't match the database's key check.
docker run --rm --entrypoint sh -v "$run_id-data3:/src" -v "$run_id-data:/data" "$image" \
    -c "mkdir -p /data/restore && cp '/src/${snapshot#/data/}' /data/restore/starkbot.db" || fail "dropping $snapshot"
docker run --detach --name "$run_id-d" --network host "${common_env[@]}" "${keys[@]}" -v "$run_id-data:/data" "$image" >/dev/null
wait_ready
grep -q 'installed /data/restore/starkbot.db as /data/starkbot.db' <<<"$(docker logs "$run_id-d" 2>&1)" || fail "no restore drop at boot"
curl --fail --silent --show-error -b "$jar" "$url/api/v3/bots" \
    | jq --exit-status '[.bots[].name] == ["Replicated"]' >/dev/null || fail "the restore drop lacks the bot or the session"
docker exec "$run_id-d" sh -c '
    set -e
    test ! -e /data/restore/starkbot.db
    test -s /data/backups/replaced-*/starkbot.db
    test "$(stat -c %u:%a /data/starkbot.db)" = 10001:600
' || fail "restore drop layout"
echo "smoke: restore drop ok"
