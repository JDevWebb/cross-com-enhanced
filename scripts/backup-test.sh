#!/usr/bin/env bash
# Tests deploy/linux/backup.sh in temporary folders: a normal snapshot and its integrity, a
# held SQLite write lock (busy timeout/retry), failure cleanup, incomplete-snapshot pruning and
# retention count. Needs bash, sqlite3 and python3. Runs unprivileged.
set -uo pipefail
here="$(cd "$(dirname "$0")/.." && pwd)"
backup="$here/deploy/linux/backup.sh"
t="$(mktemp -d)"; trap 'rm -rf "$t"' EXIT
fail=0
check() { if eval "$2"; then echo "ok   $1"; else echo "FAIL $1"; fail=1; fi; }

mkdir -p "$t/coord" "$t/data"
sqlite3 "$t/coord/coordinator.db" "create table rollout(id integer primary key, target text); insert into rollout values(1,'0.2.2');"
sqlite3 "$t/data/crosscom.db" "pragma journal_mode=delete; create table accounts(name text); insert into accounts values('Kozak');"
printf '{"server_id":"eu1"}\n' > "$t/data/coordinator-credentials"
for k in cl1 kr1 na1 sg1; do printf 'key-%s\n' "$k" > "$t/data/relay-$k.key"; done
printf 'database = "x"\n' > "$t/config.toml"

# run ROOT [DATA_DIR] [KEEP]
run() {
  env CROSSCOM_BACKUP_ROOT="$1" CROSSCOM_COORD_DIR="$t/coord" CROSSCOM_DATA_DIR="${2:-$t/data}" \
    CROSSCOM_CONFIG="$t/config.toml" CROSSCOM_BACKUP_ENV="$t/no-env" CROSSCOM_BACKUP_KEEP="${3:-48}" \
    "$backup" >"$t/last.out" 2>&1
}
snap() { ls -1d "$1"/20* 2>/dev/null | sort | tail -1; }

run "$t/out"; rc=$?
latest=$(snap "$t/out")
: "$latest"
check "a normal snapshot succeeds" '[ $rc -eq 0 ]'
check "it has the 8 expected files" '[ -n "$latest" ] && [ "$(find "$latest" -maxdepth 1 -type f | wc -l | tr -d " ")" = 8 ]'
check "its two DBs pass quick_check" '[ "$(sqlite3 "$latest/coordinator.db" "pragma quick_check;")" = ok ] && [ "$(sqlite3 "$latest/crosscom.db" "pragma quick_check;")" = ok ]'

# Hold an exclusive lock on the server DB for 3 seconds: the backup's busy timeout must wait.
python3 - "$t/data/crosscom.db" <<'PY' &
import sqlite3, sys, time
c = sqlite3.connect(sys.argv[1], isolation_level=None)
c.execute("BEGIN EXCLUSIVE")
time.sleep(3)
c.execute("COMMIT"); c.close()
PY
locker=$!
sleep 1
run "$t/out-lock"; rc=$?
wait "$locker"
check "a held write lock is waited out" '[ $rc -eq 0 ] && [ -n "$(snap "$t/out-lock")" ]'

mkdir -p "$t/empty"
run "$t/out-fail" "$t/empty"; rc=$?
check "a failed snapshot leaves no partial directory" '[ $rc -ne 0 ] && [ -z "$(ls -A "$t/out-fail" 2>/dev/null)" ]'

mkdir -p "$t/out-incomplete/20260101-000000Z"
cp "$t/coord/coordinator.db" "$t/out-incomplete/20260101-000000Z/"
: > "$t/out-incomplete/20260101-000000Z/crosscom.db"
run "$t/out-incomplete"; rc=$?
check "an incomplete snapshot is removed and a new one written" \
  '[ $rc -eq 0 ] && [ ! -e "$t/out-incomplete/20260101-000000Z" ] && [ -n "$(snap "$t/out-incomplete")" ]'

for d in 20200101-000000Z 20200102-000000Z; do
  mkdir -p "$t/out-keep/$d"
  cp "$t/coord/coordinator.db" "$t/data/crosscom.db" "$t/out-keep/$d/"
  chmod 600 "$t/out-keep/$d"/*
done
run "$t/out-keep" "$t/data" 2; rc=$?
: "$rc"
check "only the newest KEEP complete snapshots remain" \
  '[ $rc -eq 0 ] && [ "$(ls -1d "$t/out-keep"/20* | wc -l | tr -d " ")" = 2 ] && [ ! -e "$t/out-keep/20200101-000000Z" ] && [ -e "$t/out-keep/20200102-000000Z" ]'

[ "$fail" -eq 0 ] && echo "backup-test: all passed" || { echo "backup-test: FAILED"; cat "$t/last.out" 2>/dev/null; exit 1; }
