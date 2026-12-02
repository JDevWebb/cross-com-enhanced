#!/usr/bin/env bash
# Tests the root updater (deploy/linux/update.sh.in) against fake signed releases: a good update,
# one signed with another key, a tampered download, one that doesn't come back (rolled back), a
# downgrade, a rollback to the kept copy and a request that's a link. Needs bash, OpenSSL 3, curl,
# python3. Runs unprivileged, in a temporary folder.
set -uo pipefail
here="$(cd "$(dirname "$0")/.." && pwd)"
t="$(mktemp -d)"; trap 'kill $(cat "$t/server.pid" 2>/dev/null) 2>/dev/null; rm -rf "$t"' EXIT
port=$((20000 + RANDOM % 20000))
fail=0
check() { if eval "$2"; then echo "ok   $1"; else echo "FAIL $1"; fail=1; fi; }

openssl genpkey -algorithm ed25519 -out "$t/key.pem" 2>/dev/null
openssl pkey -in "$t/key.pem" -pubout -out "$t/pub.pem"
openssl genpkey -algorithm ed25519 -out "$t/other.pem" 2>/dev/null

# A release: a "server" that is a script reporting its version, signed as sign-release.sh does.
release() { # VERSION [KEY] [SERVES_AS]
  local v=$1 key=${2:-$t/key.pem} serves=${3:-$1} d="$t/dl/v$1"
  mkdir -p "$d"
  printf '#!/usr/bin/env bash\n# SERVES=%s\n[ "${1:-}" = --version ] && echo "crosscom-server %s"\n' "$serves" "$serves" >"$d/crosscom-server-linux-x86_64"
  (cd "$d" && sha256sum crosscom-server-linux-x86_64 >SHA256SUMS)
  { printf 'cross-com/release/v1\n%s\n' "$v"; cat "$d/SHA256SUMS"; } >"$t/msg"
  openssl pkeyutl -sign -inkey "$key" -rawin -in "$t/msg" 2>/dev/null | openssl base64 -A >"$d/SHA256SUMS.sig"
}

# The machine: /opt/cross-com with 0.1.9, a fake systemctl that restarts a tiny web server which
# answers /api/info with what the installed program says it serves.
mkdir -p "$t/root/opt/cross-com" "$t/root/var/lib/cross-com" "$t/bin"
printf '#!/usr/bin/env bash\n# SERVES=0.1.9\n' >"$t/root/opt/cross-com/crosscom-server"; chmod 755 "$t/root/opt/cross-com/crosscom-server"
cat >"$t/info.py" <<PY
import http.server, re, sys
prog = "$t/root/opt/cross-com/crosscom-server"
class H(http.server.BaseHTTPRequestHandler):
    def do_GET(self):
        v = re.search(r"SERVES=(\S+)", open(prog).read()).group(1)
        b = ('{"version":"%s"}' % v).encode()
        self.send_response(200); self.end_headers(); self.wfile.write(b)
    def log_message(self, *a): pass
http.server.HTTPServer(("127.0.0.1", $port), H).serve_forever()
PY
cat >"$t/bin/systemctl" <<SH
#!/usr/bin/env bash
[ "\$1" = restart ] || exit 0
kill \$(cat "$t/server.pid" 2>/dev/null) 2>/dev/null; sleep 0.3
if grep -q 'SERVES=down' "$t/root/opt/cross-com/crosscom-server"; then exit 0; fi
python3 "$t/info.py" & echo \$! >"$t/server.pid"; sleep 0.5
SH
chmod 755 "$t/bin/systemctl"
"$t/bin/systemctl" restart cross-com.service

install_updater() {
  "$here/deploy/linux/install-updater.sh" --root "$t/root" --key "${1:-$t/pub.pem}" --download-base "file://$t/dl" \
    --health-url "http://127.0.0.1:$port/api/info" --health-wait 4 --systemctl "$t/bin/systemctl" --no-systemd --release 0.1.9 >/dev/null
}
install_updater || { echo "FAIL install-updater"; exit 1; }
up="$t/root/opt/cross-com/update.sh"; req="$t/root/var/lib/cross-com/update-request"
state() { sed -E 's/.*"state":"([^"]*)".*/\1/' "$t/root/var/lib/cross-com-update/update-status.json"; }
now_runs() { grep -o 'SERVES=[^ ]*' "$t/root/opt/cross-com/crosscom-server" | cut -d= -f2; }
ask() { echo "$1" >"$req"; "$up" >"$t/out" 2>&1; }

release 0.2.0; ask 0.2.0
check "a signed release installs"        '[ "$(state)" = ok ] && [ "$(now_runs)" = 0.2.0 ]'
check "the request is taken"             '[ ! -e "$req" ]'
check "the old program is kept"          '[ "$(cat "$t/root/opt/cross-com/previous/release")" = 0.1.9 ]'
check "no release below the old one"     '[ "$(cat "$t/root/etc/cross-com/min-release")" = 0.1.9 ]'

release 0.3.0 "$t/other.pem"; ask 0.3.0
check "another key's signature is refused" '[ "$(state)" = failed ] && [ "$(now_runs)" = 0.2.0 ]'

release 0.3.1; echo tampered >>"$t/dl/v0.3.1/crosscom-server-linux-x86_64"; ask 0.3.1
check "a download not matching SHA256SUMS is refused" '[ "$(state)" = failed ] && [ "$(now_runs)" = 0.2.0 ]'

release 0.4.0 "$t/key.pem" down; ask 0.4.0
check "a release that doesn't answer is rolled back" '[ "$(state)" = rolled-back ] && [ "$(now_runs)" = 0.2.0 ]'
check "and the old program answers again"           'curl -s "http://127.0.0.1:$port/api/info" | grep -q "\"version\":\"0.2.0\""'
ask 0.4.0
check "a failed release isn't tried again at once"  'grep -q "not trying again" "$t/out"'

release 0.1.0; ask 0.1.0
check "an older release is refused"      '[ "$(state)" = failed ] && [ "$(now_runs)" = 0.2.0 ]'

ask 0.1.9
check "the kept copy can be put back"    '[ "$(state)" = ok ] && [ "$(now_runs)" = 0.1.9 ]'

ln -s /etc/passwd "$req"; "$up" >/dev/null 2>&1
check "a request that's a link is removed" '[ ! -e "$req" ] && [ ! -L "$req" ] && [ "$(now_runs)" = 0.1.9 ]'

[ "$fail" -eq 0 ] && echo "updater-test: all passed" || { echo "updater-test: FAILED"; cat "$t/out"; exit 1; }
