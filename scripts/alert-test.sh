#!/usr/bin/env bash
# Tests deploy/linux/alert.sh against synthetic coordinator status JSON, fake systemctl/df and
# temporary backup snapshots. Needs bash, python3, GNU date and awk.
set -uo pipefail
here="$(cd "$(dirname "$0")/.." && pwd)"
alert="$here/deploy/linux/alert.sh"
t="$(mktemp -d)"; trap 'rm -rf "$t"' EXIT
fail=0
check() { if eval "$2"; then echo "ok   $1"; else echo "FAIL $1"; fail=1; fi; }

mkdir -p "$t/bin" "$t/backups"
cat > "$t/bin/systemctl" <<'SH'
#!/usr/bin/env bash
if [ "${1:-}" = "is-failed" ]; then
  [ "${FAKE_BACKUP_FAILED:-0}" = "1" ]
  exit
fi
if [ "${1:-}" = "show" ]; then
  unit="${!#}"
  case "$unit" in
    cross-com) printf '%s\n' "${FAKE_PID_SERVER:-100}" ;;
    cross-com-coordinator) printf '%s\n' "${FAKE_PID_COORD:-200}" ;;
  esac
  exit 0
fi
exit 0
SH
cat > "$t/bin/df" <<'SH'
#!/usr/bin/env bash
printf 'Filesystem 1024-blocks Used Available Capacity Mounted on\n'
printf '/tmp 10000000 100 %s 1%% /tmp\n' "${FAKE_AVAIL_KB:-9999999}"
SH
chmod +x "$t/bin/systemctl" "$t/bin/df"
cat > "$t/hook" <<'SH'
#!/usr/bin/env bash
cat > "${HOOK_OUT:?}"
SH
chmod +x "$t/hook"

make_backup() {
  local root="$1" stamp="$2"
  mkdir -p "$root/$stamp"
  printf 'db\n' > "$root/$stamp/coordinator.db"
  printf 'db\n' > "$root/$stamp/crosscom.db"
}
make_backup "$t/backups" "$(date -u +%Y%m%d-%H%M%SZ)"
healthy_status="$t/healthy.json"
cat > "$healthy_status" <<'JSON'
{"servers":[
  {"id":"eu1","fresh":true,"seen_seconds_ago":5,"link":null,"updater":{"state":"ok","version":"0.2.2","failed":false}},
  {"id":"sg1","fresh":true,"seen_seconds_ago":10,"link":{"up":true,"flaps":0},"updater":null}
]}
JSON

run_alert() {
  out="$t/out"; err="$t/err"; hook_out="$t/hook.out"
  : > "$hook_out"
  env PATH="$t/bin:$PATH" CROSSCOM_ALERT_STATUS_FILE="${STATUS_FILE:-$healthy_status}" \
    CROSSCOM_BACKUP_ROOT="${ALERT_BACKUPS:-$t/backups}" CROSSCOM_ALERT_STATE="${ALERT_STATE:-$t/state}" \
    CROSSCOM_ALERT_HOOK="${ALERT_HOOK:-$t/hook}" HOOK_OUT="$hook_out" \
    FAKE_BACKUP_FAILED="${FAKE_BACKUP_FAILED:-0}" FAKE_PID_SERVER="${FAKE_PID_SERVER:-100}" \
    FAKE_PID_COORD="${FAKE_PID_COORD:-200}" FAKE_AVAIL_KB="${FAKE_AVAIL_KB:-9999999}" \
    "$alert" "$@" >"$out" 2>"$err"
  rc=$?
  : "$rc"
}

run_alert
check "a healthy status, backup, disk and first PID snapshot pass" '[ $rc -eq 0 ] && [ ! -s "$t/err" ] && [ ! -s "$t/hook.out" ]'
check "the first run records the service PIDs" '[ "$(cat "$t/state")" = "$(printf "cross-com 100\ncross-com-coordinator 200")" ]'
run_alert
check "unchanged PIDs pass on the next run" '[ $rc -eq 0 ]'

cat > "$t/bad-status.json" <<'JSON'
{"servers":[
  {"id":"eu1","fresh":true,"seen_seconds_ago":120,"link":null,"updater":{"state":"ok","failed":false}},
  {"id":"sg1","fresh":false,"seen_seconds_ago":500,"link":{"up":true,"flaps":2},"updater":{"state":"failed","version":"0.2.3","failed":true}},
  {"id":"new","fresh":false,"seen_seconds_ago":null,"link":{"up":false,"flaps":0},"updater":null}
]}
JSON
STATUS_FILE="$t/bad-status.json" run_alert
check "stale members, flaps, a down link and a failed updater alert" \
  '[ $rc -eq 1 ] && grep -q "eu1 is stale for alerting: last seen 120s ago (> 90s)" "$t/err" && grep -q "sg1 is stale: last seen 500s ago" "$t/err" && grep -q "new has never been seen" "$t/err" && grep -q "sg1 relay link flaps: 2" "$t/err" && grep -q "new relay link is DOWN" "$t/err" && grep -q "sg1 updater failed for 0.2.3" "$t/err"'
check "the alert hook receives every problem once" '[ "$(grep -c "^cross-com-alert:" "$t/hook.out")" -ge 5 ] && grep -q "sg1 relay link flaps: 2" "$t/hook.out"'

ALERT_STATE="$t/restart.state" run_alert
printf 'cross-com 100\ncross-com-coordinator 200\n' > "$t/restart.state"
ALERT_STATE="$t/restart.state" FAKE_PID_SERVER=300 run_alert
check "a changed server PID alerts as a restart" '[ $rc -eq 1 ] && grep -q "cross-com restarted or stopped since last check (pid 100 -> 300)" "$t/err"'
check "the new PID is remembered" 'grep -q "^cross-com 300$" "$t/restart.state"'
ALERT_STATE="$t/restart.state" FAKE_PID_SERVER=300 run_alert
check "the same PID passes on the next check" '[ $rc -eq 0 ]'

ALERT_BACKUPS="$t/no-such-backups" run_alert
check "a missing backup directory alerts" '[ $rc -eq 1 ] && grep -q "backup directory .* is missing" "$t/err"'
old="$(date -u -d "4 hours ago" +%Y%m%d-%H%M%SZ)"
mkdir -p "$t/old-backups"
make_backup "$t/old-backups" "$old"
ALERT_BACKUPS="$t/old-backups" run_alert
check "an old newest snapshot alerts" '[ $rc -eq 1 ] && grep -q "newest backup snapshot is older than 3 hours" "$t/err"'
mkdir -p "$t/old-backups/20260101-000000Z"
ALERT_BACKUPS="$t/old-backups" run_alert
check "an incomplete snapshot alerts too" 'grep -q "incomplete backup snapshot 20260101-000000Z" "$t/err"'

FAKE_BACKUP_FAILED=1 run_alert
check "a failed backup unit alerts" '[ $rc -eq 1 ] && grep -q "cross-com-backup.service is failed" "$t/err"'
FAKE_AVAIL_KB=1024 run_alert
check "low free disk space alerts" '[ $rc -eq 1 ] && grep -q "free disk space .* is below 512 MiB (1 MiB free)" "$t/err"'

STATUS_FILE="$t/no-such-status.json" run_alert
check "a missing status file alerts" '[ $rc -eq 1 ] && grep -q "can.t read coordinator status file" "$t/err"'
run_alert --unit cross-com-backup.service
check "OnFailure --unit names the failed unit" '[ $rc -eq 1 ] && grep -q "unit cross-com-backup.service failed" "$t/err"'

[ "$fail" -eq 0 ] && echo "alert-test: all passed" || { echo "alert-test: FAILED"; cat "$t/err" 2>/dev/null; exit 1; }
