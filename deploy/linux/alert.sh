#!/usr/bin/env bash
# Cross-Com alert check: coordinator members, links/updaters, service restarts, backups and disk.
# Checks the local coordinator's JSON status, the backup snapshots and systemd's processes;
# prints problems to stderr, logs them to the journal and exits 1. With CROSSCOM_ALERT_HOOK set
# to an executable, the message is also piped to it once (there is no built-in remote push).
# CROSSCOM_ALERT_STATUS_FILE reads synthetic/status JSON instead of asking the coordinator;
# CROSSCOM_ALERT_STATE is the small systemd-PID memory (/run/cross-com-alert.state by default).
# Environment overrides: CROSSCOM_BACKUP_ROOT, CROSSCOM_COORDINATOR, CROSSCOM_COORDINATOR_DB,
# CROSSCOM_ALERT_STALE_SECONDS (90), CROSSCOM_ALERT_DISK_MIN_MB (512).
set -uo pipefail

STATE="${CROSSCOM_ALERT_STATE:-/run/cross-com-alert.state}"
BACKUP_ROOT="${CROSSCOM_BACKUP_ROOT:-/var/backups/cross-com}"
COORDINATOR="${CROSSCOM_COORDINATOR:-crosscom-coordinator}"
DB="${CROSSCOM_COORDINATOR_DB:-/var/lib/cross-com-coordinator/coordinator.db}"
STALE_SECONDS="${CROSSCOM_ALERT_STALE_SECONDS:-90}"
DISK_MIN_MB="${CROSSCOM_ALERT_DISK_MIN_MB:-512}"
HOOK="${CROSSCOM_ALERT_HOOK:-}"
STATUS_FILE="${CROSSCOM_ALERT_STATUS_FILE:-}"
UNIT=""
if [ "${1:-}" = "--unit" ]; then UNIT="${2:-unknown}"; fi

alerts=()
alert() { alerts+=("$*"); }

if [ -n "$UNIT" ]; then alert "unit $UNIT failed"; fi

status=""
if [ -n "$STATUS_FILE" ]; then
  if ! status="$(cat "$STATUS_FILE" 2>/dev/null)"; then
    alert "can't read coordinator status file $STATUS_FILE"
    status=""
  fi
else
  if ! status="$("$COORDINATOR" --db "$DB" status --json 2>&1)"; then
    alert "coordinator status failed: $(printf '%s' "$status" | tr '\n' ' ' | cut -c1-200)"
    status=""
  fi
fi

py=$(cat <<'PY'
import json
import sys

stale = int(sys.argv[1])
try:
    data = json.load(sys.stdin)
    servers = data.get("servers", [])
except Exception as exc:
    print("invalid coordinator status JSON: %s" % exc)
    sys.exit(0)
if not isinstance(servers, list):
    print("invalid coordinator status JSON: servers isn't a list")
    sys.exit(0)
for s in servers:
    if not isinstance(s, dict):
        continue
    sid = s.get("id", "?")
    age = s.get("seen_seconds_ago")
    if not s.get("fresh"):
        if age is None:
            print("member %s has never been seen" % sid)
        else:
            print("member %s is stale: last seen %ss ago" % (sid, age))
    elif isinstance(age, (int, float)) and age > stale:
        print("member %s is stale for alerting: last seen %ss ago (> %ss)" % (sid, age, stale))
    link = s.get("link")
    if isinstance(link, dict):
        flaps = link.get("flaps", 0)
        if isinstance(flaps, (int, float)) and flaps > 0:
            print("member %s relay link flaps: %s" % (sid, flaps))
        if link.get("up") is False:
            print("member %s relay link is DOWN" % sid)
    updater = s.get("updater")
    if isinstance(updater, dict):
        state = updater.get("state")
        failed = updater.get("failed")
        if failed is None:
            failed = state in ("failed", "rolled-back") and updater.get("cleared_at") != updater.get("at")
        if failed:
            print("member %s updater %s for %s" % (sid, state, updater.get("version", "?")))
PY
)
if [ -n "$status" ] && command -v python3 >/dev/null 2>&1; then
  if ! parsed="$(printf '%s' "$status" | python3 -c "$py" "$STALE_SECONDS" 2>&1)"; then
    alert "couldn't read coordinator status JSON: $(printf '%s' "$parsed" | tr '\n' ' ' | cut -c1-200)"
  else
    while IFS= read -r line; do
      [ -n "$line" ] && alert "$line"
    done <<< "$parsed"
  fi
elif [ -n "$status" ]; then
  alert "python3 is needed to read coordinator status JSON"
fi

if command -v systemctl >/dev/null 2>&1; then
  if systemctl is-failed --quiet cross-com-backup.service; then
    alert "cross-com-backup.service is failed"
  fi
fi

if [ ! -d "$BACKUP_ROOT" ]; then
  alert "backup directory $BACKUP_ROOT is missing"
fi
latest="$(find "$BACKUP_ROOT" -mindepth 1 -maxdepth 1 -type d -name '20*' -printf '%f\n' 2>/dev/null | sort | tail -1)"
cutoff="$(date -u -d '3 hours ago' +%Y%m%d-%H%M%SZ 2>/dev/null || true)"
if [ -z "$latest" ]; then
  alert "no backup snapshot in $BACKUP_ROOT"
elif [ -n "$cutoff" ] && [[ "$latest" < "$cutoff" ]]; then
  alert "newest backup snapshot is older than 3 hours ($latest)"
fi
for d in "$BACKUP_ROOT"/20*; do
  [ -d "$d" ] || continue
  if [ ! -s "$d/coordinator.db" ] || [ ! -s "$d/crosscom.db" ]; then
    alert "incomplete backup snapshot ${d##*/}"
  fi
done

avail_kb="$(df -Pk "$BACKUP_ROOT" 2>/dev/null | awk 'NR==2 {print $4}')"
if ! [[ "$avail_kb" =~ ^[0-9]+$ ]]; then
  alert "couldn't read free disk space for $BACKUP_ROOT"
else
  min_kb=$((DISK_MIN_MB * 1024))
  if [ "$avail_kb" -lt "$min_kb" ]; then
    alert "free disk space for $BACKUP_ROOT is below ${DISK_MIN_MB} MiB ($((avail_kb / 1024)) MiB free)"
  fi
fi

if command -v systemctl >/dev/null 2>&1; then
  current=""
  for unit in cross-com cross-com-coordinator; do
    pid="$(systemctl show -p MainPID --value "$unit" 2>/dev/null | tr -d '[:space:]')"
    if [ -n "$pid" ]; then current+="$unit $pid"$'\n'; fi
  done
  if [ -n "$current" ]; then
    if [ -s "$STATE" ]; then
      while read -r unit oldpid; do
        [ -n "${unit:-}" ] || continue
        newpid="$(printf '%s' "$current" | awk -v u="$unit" '$1 == u {print $2}')"
        if [ -n "$newpid" ] && [ -n "${oldpid:-}" ] && [ "$newpid" != "$oldpid" ]; then
          alert "$unit restarted or stopped since last check (pid $oldpid -> $newpid)"
        fi
      done < "$STATE"
    fi
    state_dir="$(dirname "$STATE")"
    if [ -d "$state_dir" ] && [ -w "$state_dir" ]; then
      if printf '%s' "$current" > "$STATE.tmp.$$"; then
        mv "$STATE.tmp.$$" "$STATE" || rm -f "$STATE.tmp.$$"
      else
        rm -f "$STATE.tmp.$$"
      fi
    fi
  fi
fi

if [ "${#alerts[@]}" -eq 0 ]; then
  exit 0
fi
for line in "${alerts[@]}"; do
  printf 'cross-com-alert: %s\n' "$line" >&2
done
message="$(printf 'cross-com-alert: %s\n' "${alerts[@]}")"
logger -t cross-com-alert -p daemon.err -- "$message" 2>/dev/null || true
if [ -n "$HOOK" ]; then
  if [ -x "$HOOK" ]; then
    if ! printf '%s\n' "$message" | "$HOOK" >/dev/null 2>&1; then
      printf 'cross-com-alert: alert hook %s failed\n' "$HOOK" >&2
    fi
  else
    printf 'cross-com-alert: alert hook %s is not executable\n' "$HOOK" >&2
  fi
fi
exit 1
