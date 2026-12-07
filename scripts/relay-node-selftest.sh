#!/usr/bin/env bash
# A dry run of deploy/linux/install-relay.sh in a throw-away container with no network: the server
# built from this checkout is made into a fake release signed with a throw-away key, then installed
# as a relay node the way an operator would, on a "machine" that already runs a web server (a
# Caddyfile that must not change) and a fake ufw. It checks that a tampered or wrongly signed
# release is refused, that a second run changes nothing, that ufw is touched only while active,
# that the node answers the root updater's health check, and that --uninstall takes out only what
# was put in. No cloud, no real host, no systemd (--no-systemd).
#
#   scripts/relay-node-selftest.sh            (TARGET as for check.sh: where the build volume's
#                                              outputs go, default /target)
set -euo pipefail
cd "$(dirname "$0")/.."
. scripts/build-container.sh
image=${IMAGE:-fes-build:local}
target=${TARGET:-/target}

echo "relay-node-selftest: building the server"
docker run --rm "${CONFINED[@]}" "${SOURCE_MOUNTS[@]}" -w /src -v fe-cargo-registry:/usr/local/cargo/registry -v ccb-target:/target \
  -e CARGO_TARGET_DIR="$target" "$image" cargo build -q -p crosscom-server

# The machine: root in a container of its own, the checkout and the build read-only, no network.
docker run --rm -i --network none "${SOURCE_MOUNTS[@]}" -v ccb-target:/target:ro -e BIN="$target/debug/crosscom-server" \
  "$image" bash -s <<'TEST'
set -uo pipefail
fail=0
check() { if eval "$2"; then echo "ok   $1"; else echo "FAIL $1"; fail=1; fi; }
t=/selftest; mkdir -p "$t/dl" "$t/bin"
for tool in openssl curl ss useradd runuser python3; do command -v "$tool" >/dev/null || { echo "FAIL the image has no $tool"; exit 1; }; done

# Releases signed as sign-release.sh does: a good one, a tampered one, one signed with another key.
openssl genpkey -algorithm ed25519 -out "$t/key.pem" 2>/dev/null
openssl pkey -in "$t/key.pem" -pubout -out "$t/pub.pem"
openssl genpkey -algorithm ed25519 -out "$t/other.pem" 2>/dev/null
release() { # VERSION KEY [tamper]
  local d="$t/dl/v$1"; mkdir -p "$d"
  cp "$BIN" "$d/crosscom-server-linux-x86_64"
  (cd "$d" && sha256sum crosscom-server-linux-x86_64 >SHA256SUMS)
  { printf 'cross-com/release/v1\n%s\n' "$1"; cat "$d/SHA256SUMS"; } >"$t/msg"
  openssl pkeyutl -sign -inkey "$2" -rawin -in "$t/msg" 2>/dev/null | openssl base64 -A >"$d/SHA256SUMS.sig"
  [ "${3:-}" != tamper ] || printf 'x' >>"$d/crosscom-server-linux-x86_64"
}
release 0.2.0 "$t/key.pem"; release 0.2.1 "$t/key.pem" tamper; release 0.2.2 "$t/other.pem"

# The machine's own web server, which must never change.
mkdir -p /etc/caddy
printf 'example.org {\n\treverse_proxy 127.0.0.1:3000\n}\n' >/etc/caddy/Caddyfile
caddy_before="$(sha256sum /etc/caddy/Caddyfile)"

# A fake ufw: active or not as $t/ufw-state says, its changes written to $t/ufw-log.
echo inactive >"$t/ufw-state"; : >"$t/ufw-log"
cat >"$t/bin/ufw" <<SH
#!/usr/bin/env bash
case "\$1" in status) echo "Status: \$(cat $t/ufw-state)";; *) echo "\$*" >>$t/ufw-log;; esac
SH
chmod 755 "$t/bin/ufw"
echo 0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef >"$t/token"

relay() { # RELEASE [more options]
  local r=$1; shift
  /src/deploy/linux/install-relay.sh --id seoul --public-ip 203.0.113.10 --mm 198.51.100.1:21049 --release "$r" \
    --key "$t/pub.pem" --download-base "file://$t/dl" --no-systemd --ufw "$t/bin/ufw" "$@" >"$t/out" 2>&1
}
said() { grep -q -- "$1" "$t/out"; }

relay 0.2.1; code=$?
check "a tampered release is refused" '[ $code -ne 0 ] && said "match the signed" && [ ! -e /opt/cross-com/crosscom-server ]'
relay 0.2.2; code=$?
check "a release signed with another key is refused" '[ $code -ne 0 ] && said "signed by the release key" && [ ! -e /opt/cross-com/crosscom-server ]'

# A port of the range already taken by another program.
python3 -c 'import socket,time; s=socket.socket(socket.AF_INET,socket.SOCK_DGRAM); s.bind(("0.0.0.0",21040)); time.sleep(30)' & squatter=$!
sleep 0.5
relay 0.2.0; code=$?
check "a relay port in use by another program stops it" '[ $code -ne 0 ] && said "21040" && [ ! -e /opt/cross-com/crosscom-server ]'
kill $squatter; wait $squatter 2>/dev/null

relay 0.2.0 --coordinator http://127.0.0.1:9 --token-file "$t/token"; code=$?
cat "$t/out" | sed 's/^/     | /'
check "installs" '[ $code -eq 0 ]'
check "the program is the signed one" 'cmp -s "$BIN" /opt/cross-com/crosscom-server'
check "its user" 'getent passwd crosscom | grep -q nologin'
check "settings are root's, readable by its group only" '[ "$(stat -c "%a %U %G" /etc/cross-com.toml)" = "640 root crosscom" ]'
check "settings say what was asked" 'grep -qx "role = \"relay\"" /etc/cross-com.toml && grep -qx "mm_address = \"198.51.100.1:21049\"" /etc/cross-com.toml && grep -qx "info_address = \"127.0.0.1:8091\"" /etc/cross-com.toml'
check "the join token is in until it has joined" 'grep -q "^coordinator_token" /etc/cross-com.toml'
key="/var/lib/cross-com/relay-link.key"
check "the link key is its user's alone" '[ "$(stat -c "%a %U" $key)" = "600 crosscom" ] && grep -Eqx "[0-9a-f]{64}" $key'
check "MM's settings are printed, with the same key" 'said "\[\[relay_nodes.nodes\]\]" && said "key = \"$(cat $key)\""'
check "ufw inactive: untouched, and the command to run printed" '[ ! -s "$t/ufw-log" ] && said "nft add rule inet crosscom input udp dport 21032-21047 accept"'
check "the root updater asks the node's loopback address" 'grep -q "^HEALTH_URL=.http://127.0.0.1:8091/api/info" /opt/cross-com/update.sh && [ "$(cat /opt/cross-com/release)" = 0.2.0 ]'

sums() { sha256sum /opt/cross-com/crosscom-server /etc/cross-com.toml "$key" /opt/cross-com/update.sh; }
before="$(sums)"
relay 0.2.0 --coordinator http://127.0.0.1:9 --token-file "$t/token"; code=$?
check "a second run changes nothing" '[ $code -eq 0 ] && [ "$(sums)" = "$before" ] && said "installed already" && ! ls /etc/cross-com.toml.before-* >/dev/null 2>&1'

# Joined: the token comes out.
echo '{"id":"seoul","secret":"s"}' >/var/lib/cross-com/coordinator-credentials
relay 0.2.0 --coordinator http://127.0.0.1:9 --token-file "$t/token"; code=$?
check "once joined, the token is out of the settings" '[ $code -eq 0 ] && ! grep -q coordinator_token /etc/cross-com.toml && grep -q "^coordinator = " /etc/cross-com.toml'
check "the key survives a change of settings" '[ "$(sha256sum "$key")" = "$(echo "$before" | grep relay-link.key)" ]'

echo active >"$t/ufw-state"
relay 0.2.0 --coordinator http://127.0.0.1:9; relay 0.2.0 --coordinator http://127.0.0.1:9; code=$?
check "ufw active: one rule, once" '[ $code -eq 0 ] && [ "$(grep -c "allow 21032:21047/udp" "$t/ufw-log")" = 1 ] && [ "$(cat /etc/cross-com/firewall-rules)" = "21032:21047/udp" ]'

# The node runs, as its unit would start it, and answers the root updater's check. With no network
# here, its matchmaking server is on loopback (a node needs a route to it to start).
relay 0.2.0 --coordinator http://127.0.0.1:9 --mm 127.0.0.1:21049; code=$?
check "new settings are written, the old ones kept" '[ $code -eq 0 ] && grep -qx "mm_address = \"127.0.0.1:21049\"" /etc/cross-com.toml && ls /etc/cross-com.toml.before-* >/dev/null 2>&1'
runuser -u crosscom -- /opt/cross-com/crosscom-server --config /etc/cross-com.toml >"$t/node.log" 2>&1 & node=$!
for _ in $(seq 1 50); do curl -fsS --max-time 1 http://127.0.0.1:8091/api/info >"$t/info" 2>/dev/null && break; sleep 0.2; done
if [ -s "$t/info" ]; then sed 's/^/     | /' "$t/info"; echo; else sed 's/^/     | /' "$t/node.log"; fi
release_built="$(grep -o '"version":"[^"]*"' "$t/info" | head -1)"
check "it answers /api/info on loopback, its release first" '[ -n "$release_built" ] && grep -q "^{\"version\":" "$t/info" && grep -q "\"role\":\"relay\"" "$t/info"'
check "its relay ports are open" '[ "$(ss -Hlun | grep -c ":210[34][0-9] ")" -ge 16 ]'
check "it isn't on any other address" '! ss -Hltn | grep ":8091 " | grep -vq "127.0.0.1:8091"'
check "it says it reports to the coordinator" 'grep -q "Member of the network" "$t/node.log"'
kill $node; wait $node 2>/dev/null

check "a full server's settings aren't taken over" 'cp /etc/cross-com.toml "$t/kept.toml"; printf "http_port = 80\n" >/etc/cross-com.toml; relay 0.2.0; c=$?; cp "$t/kept.toml" /etc/cross-com.toml; [ $c -ne 0 ] && said "full Cross-Com server"'

relay 0.2.0 --uninstall; code=$?
check "uninstall takes out the program, settings and our ufw rule, keeping the key" '[ $code -eq 0 ] && [ ! -e /opt/cross-com ] && [ ! -e /etc/cross-com.toml ] && grep -q "delete allow 21032:21047/udp" "$t/ufw-log" && [ -s "$key" ]'
relay 0.2.0 --uninstall --purge; code=$?
check "--purge takes the key and the user too" '[ $code -eq 0 ] && [ ! -e /var/lib/cross-com ] && ! getent passwd crosscom >/dev/null'
check "the machine's web server settings never changed" '[ "$(sha256sum /etc/caddy/Caddyfile)" = "$caddy_before" ]'
[ "$fail" -eq 0 ] && echo "relay-node-selftest: ok" || { echo "relay-node-selftest: FAILED"; exit 1; }
TEST
