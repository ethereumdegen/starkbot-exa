#!/bin/sh
# Tests of deploy/docker/entrypoint.sh with stub `web` and `litestream` commands (no
# Docker needed; CI runs it in the image job):
#   deploy/docker/entrypoint_test.sh
set -eu

entrypoint="$(cd "$(dirname "$0")" && pwd)/entrypoint.sh"
work=$(mktemp -d)
trap 'rm -rf "$work"' EXIT

# Stubs record how they were run.
mkdir "$work/bin"
cat >"$work/bin/web" <<'EOF'
#!/bin/sh
echo "web $*" >"$STUB_LOG"
echo "status_url=${LITESTREAM_STATUS_URL:-}" >>"$STUB_LOG"
EOF
cat >"$work/bin/litestream" <<'EOF'
#!/bin/sh
echo "litestream $*" >"$STUB_LOG"
echo "status_url=${LITESTREAM_STATUS_URL:-}" >>"$STUB_LOG"
EOF
# sqlite3 stub (called as `sqlite3 -readonly FILE SQL`): integrity_check fails for files
# containing "corrupt". The image has no sqlite3; the stub also keeps a host sqlite3
# from judging the test's fake databases.
cat >"$work/bin/sqlite3" <<'EOF'
#!/bin/sh
if grep -aq corrupt "$2"; then echo "*** in database main ***"; exit 1; fi
echo ok
EOF
chmod +x "$work/bin/web" "$work/bin/litestream" "$work/bin/sqlite3"

# Writes a fake database: the SQLite header followed by $2.
fake_db() {
    printf 'SQLite format 3\000%s' "$2" >"$1"
}

# The fake database's payload (after the 16-byte header).
payload() {
    tail -c +17 "$1"
}

failures=0
check() {
    description=$1
    shift
    if "$@"; then
        echo "ok - $description"
    else
        echo "not ok - $description" >&2
        failures=$((failures + 1))
    fi
}

# Runs the entrypoint on a fresh data dir; $1 names the case.
run() {
    name=$1
    shift
    data="$work/$name/data"
    export STUB_LOG="$work/$name/stub.log"
    status=0
    env -u LITESTREAM_REPLICA_URL -u INTEGRATION_ENCRYPTION_KEY -u SECRET_STORE_ENCRYPTION_KEY \
        PATH="$work/bin:$PATH" DATA_DIR="$data" TMPDIR="$work/$name" "$@" \
        sh "$entrypoint" web >"$work/$name/out" 2>&1 || status=$?
}

setup() {
    mkdir -p "$work/$1/data/restore" "$work/$1/data/.starkbot.db-litestream"
    echo old-db >"$work/$1/data/starkbot.db"
    echo old-wal >"$work/$1/data/starkbot.db-wal"
    echo old-shm >"$work/$1/data/starkbot.db-shm"
    echo '{"INTEGRATION_ENCRYPTION_KEY": "old-i", "SECRET_STORE_ENCRYPTION_KEY": "old-s"}' >"$work/$1/data/keys.json"
}

mode() {
    if stat -c %a "$1" >/dev/null 2>&1; then stat -c %a "$1"; else stat -f %Lp "$1"; fi
}

absent() {
    for file in "$@"; do
        [ ! -e "$file" ] || return 1
    done
}

# 1. Restore drop with keys: the old database, its sidecars, Litestream state and keys
#    move aside; the restore files take their place.
setup drop
fake_db "$work/drop/data/restore/starkbot.db" new-db
echo '{"INTEGRATION_ENCRYPTION_KEY": "new-i", "SECRET_STORE_ENCRYPTION_KEY": "new-s"}' >"$work/drop/data/restore/keys.json"
run drop
replaced=$(ls -d "$work"/drop/data/backups/replaced-* 2>/dev/null || true)
check "restore drop: the server starts" [ "$status" -eq 0 ]
check "restore drop: the server ran" grep -q '^web *$' "$work/drop/stub.log"
check "restore drop: new database installed" [ "$(payload "$work/drop/data/starkbot.db")" = new-db ]
check "restore drop: database mode 600" [ "$(mode "$work/drop/data/starkbot.db")" = 600 ]
check "restore drop: no wal/shm next to the restored database" absent "$work/drop/data/starkbot.db-wal" "$work/drop/data/starkbot.db-shm"
check "restore drop: old Litestream state moved" [ ! -e "$work/drop/data/.starkbot.db-litestream" ]
check "restore drop: one replaced-<time> directory" [ -d "${replaced:-/nonexistent}" ]
check "restore drop: old files kept" [ "$(cat "$replaced/starkbot.db" "$replaced/starkbot.db-wal" "$replaced/starkbot.db-shm")" = "old-db
old-wal
old-shm" ]
check "restore drop: keys installed" grep -q new-i "$work/drop/data/keys.json"
check "restore drop: old keys kept" grep -q old-i "$replaced/keys.json"
check "restore drop: restore files consumed" absent "$work/drop/data/restore/starkbot.db" "$work/drop/data/restore/keys.json"
check "restore drop: logged" grep -q "installed $work/drop/data/restore/starkbot.db" "$work/drop/out"

# 2. Restore drop without keys: keys.json stays.
setup nokeys
fake_db "$work/nokeys/data/restore/starkbot.db" new-db
run nokeys
check "restore drop without keys: keys.json unchanged" grep -q old-i "$work/nokeys/data/keys.json"
check "restore drop without keys: database installed" [ "$(payload "$work/nokeys/data/starkbot.db")" = new-db ]

# 3. No restore drop: nothing moves.
setup none
rmdir "$work/none/data/restore"
run none
check "no restore drop: database untouched" [ "$(cat "$work/none/data/starkbot.db")" = old-db ]
check "no restore drop: wal untouched" [ -e "$work/none/data/starkbot.db-wal" ]
check "no restore drop: no backups directory" [ ! -e "$work/none/data/backups" ]

# 4. Other commands (web backup) never consume a restore drop.
setup backup
fake_db "$work/backup/data/restore/starkbot.db" new-db
STUB_LOG="$work/backup/stub.log" PATH="$work/bin:$PATH" DATA_DIR="$work/backup/data" sh "$entrypoint" web backup >/dev/null 2>&1
check "web backup: restore drop left alone" [ "$(cat "$work/backup/data/starkbot.db")" = old-db ]

# 5. Litestream: keys equal to keys.json apart from surrounding whitespace are accepted
#    (the server trims them too); the server gets LITESTREAM_STATUS_URL.
setup trim
rmdir "$work/trim/data/restore"
run trim LITESTREAM_REPLICA_URL=file:///replica INTEGRATION_ENCRYPTION_KEY="old-i " SECRET_STORE_ENCRYPTION_KEY=" old-s"
check "litestream: whitespace-padded keys accepted" [ "$status" -eq 0 ]
check "litestream: replicate wraps the server" grep -q "^litestream replicate -config $work/trim/litestream.yml -no-expand-env -exec web$" "$work/trim/stub.log"
check "litestream: LITESTREAM_STATUS_URL exported" grep -q "^status_url=unix://$work/trim/litestream.sock$" "$work/trim/stub.log"
check "litestream: control socket configured" grep -q "path: '$work/trim/litestream.sock'" "$work/trim/litestream.yml"

# 6. Litestream: a key that differs from keys.json is refused.
setup differ
rmdir "$work/differ/data/restore"
run differ LITESTREAM_REPLICA_URL=file:///replica INTEGRATION_ENCRYPTION_KEY=other SECRET_STORE_ENCRYPTION_KEY=old-s
check "litestream: differing key refused" [ "$status" -ne 0 ]
check "litestream: differing key explained" grep -q "INTEGRATION_ENCRYPTION_KEY differs" "$work/differ/out"

# 7. Without Litestream the server gets no LITESTREAM_STATUS_URL.
check "no litestream: no LITESTREAM_STATUS_URL" grep -q '^status_url=$' "$work/none/stub.log"

# 8. A drop not owned by the server's uid is refused before anything moves (a stub `id`
#    plays a server uid that does not own the test's files).
setup owner
fake_db "$work/owner/data/restore/starkbot.db" new-db
mkdir "$work/owner/bin"
printf '#!/bin/sh\necho 4242\n' >"$work/owner/bin/id"
chmod +x "$work/owner/bin/id"
run owner PATH="$work/owner/bin:$work/bin:$PATH"
check "foreign owner: refused" [ "$status" -ne 0 ]
check "foreign owner: explained" grep -q "is not owned by uid 4242; nothing was restored" "$work/owner/out"
check "foreign owner: nothing moved" [ "$(cat "$work/owner/data/starkbot.db")" = old-db ]
check "foreign owner: drop kept" [ -e "$work/owner/data/restore/starkbot.db" ]

# 9. A drop that is not a SQLite database (an unpacked admin tar, a .gz, an HTML error
#    body, or a file failing integrity_check) is renamed starkbot.db.rejected-<time>
#    and the existing database boots; nothing moves.
reject_case() {
    name=$1
    setup "$name"
    cp "$work/$name.input" "$work/$name/data/restore/starkbot.db"
    run "$name"
    rejected=$(ls "$work/$name"/data/starkbot.db.rejected-* 2>/dev/null || true)
    check "$name drop: the server starts" [ "$status" -eq 0 ]
    check "$name drop: the server ran" grep -q '^web *$' "$work/$name/stub.log"
    check "$name drop: existing database untouched" [ "$(cat "$work/$name/data/starkbot.db")" = old-db ]
    check "$name drop: wal untouched" [ "$(cat "$work/$name/data/starkbot.db-wal")" = old-wal ]
    check "$name drop: keys untouched" grep -q old-i "$work/$name/data/keys.json"
    check "$name drop: no replaced-<time> directory" [ ! -e "$work/$name/data/backups" ]
    check "$name drop: renamed to starkbot.db.rejected-<time>" cmp -s "${rejected:-/nonexistent}" "$work/$name.input"
    check "$name drop: consumed" absent "$work/$name/data/restore/starkbot.db"
    check "$name drop: logged" grep -q "rejected $work/$name/data/restore/starkbot.db: $2" "$work/$name/out"
}
mkdir "$work/tarsrc"
fake_db "$work/tarsrc/starkbot.db" new-db
tar -cf "$work/tar.input" -C "$work/tarsrc" starkbot.db
reject_case tar "it does not start with the SQLite header"
gzip -c "$work/tarsrc/starkbot.db" >"$work/gzip.input"
reject_case gzip "it does not start with the SQLite header"
echo '<!doctype html><title>502 Bad Gateway</title>' >"$work/html.input"
reject_case html "it does not start with the SQLite header"
fake_db "$work/corrupt.input" corrupt
reject_case corrupt "PRAGMA integrity_check failed"

if [ "$failures" -ne 0 ]; then
    echo "$failures check(s) failed" >&2
    exit 1
fi
echo "entrypoint tests passed"
