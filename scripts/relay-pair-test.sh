#!/usr/bin/env bash
# Two players' games through relay nodes, with real processes, in Docker on this machine: a
# matchmaking server (relay_all, two relay nodes in [relay_nodes], players forced onto nodes by
# name), two relay nodes (the same program, role = "relay"), bots that play the games' part
# (crosscom-testbot --relay-pair) and a stranger that sprays the relay ports. No cloud servers.
#   - A pair on one node: each bot's echo gives it its relay URL there; they exchange UDP through
#     the node, both ways; nothing the joiner sends before the host has sent gets through, now or
#     later; the stranger's packets go nowhere; the server's own relay carries nothing.
#   - The link: a tap between node-x and the server sends one datagram of each direction again;
#     the node and the server must refuse them.
#   - A pair split over two nodes (the joiner forced onto node-x, the host onto node-y, the host
#     with the higher account number): they meet on the host's node, node-x carries none of it,
#     and the server logs and records relay_conflict.
#
# What it doesn't prove: the bots could reach each other directly (relay_all sends them through
# the relay anyway), and the "NAT" is only each game socket being used for one destination, as a
# router giving each destination its own port makes it look to the relay; there's no conntrack,
# filtering of unasked packets or mapping timeouts, no carrier with several public addresses, and
# nothing about which URLs the real game tries.
#
#   scripts/relay-pair-test.sh [--netem "delay 120ms loss 2%"]
#
# --netem shapes only the link between the server and the nodes (both ways, in their own network
# namespaces, never this machine's). The run's containers and network are removed at the end.
# Builds crosscom-server and crosscom-testbot in the build image (IMAGE, TARGET as check.sh).
set -uo pipefail
cd "$(dirname "$0")/.." || exit 1
. scripts/build-container.sh
image=${IMAGE:-fes-build:local}
target=${TARGET:-/target}
netem=""
while [ $# -gt 0 ]; do
  case $1 in
    --netem) [ $# -ge 2 ] || { echo "--netem needs netem arguments, such as \"delay 120ms\""; exit 2; }; netem=$2; shift 2 ;;
    *) sed -n '2,24p' "$0"; exit 2 ;;
  esac
done

docker run --rm "${CONFINED[@]}" "${SOURCE_MOUNTS[@]}" -w /src -v fe-cargo-registry:/usr/local/cargo/registry -v ccb-target:/target \
  -e CARGO_TARGET_DIR="$target" "$image" cargo build -q -p crosscom-server -p crosscom-testbot || { echo "relay-pair-test: the build failed"; exit 1; }
server="$target/debug/crosscom-server"
bot="$target/debug/crosscom-testbot"

# A network of its own at addresses the server counts as public (a node can't carry players it
# sees at private ones), with no way out.
run=ccrp-$$
net=198.18.200
mm=$net.10 nx=$net.11 ny=$net.12
ports=21032-21035
fail=0
cleanup() {
  docker ps -aq --filter "name=^$run-" | xargs -r docker rm -f >/dev/null 2>&1
  docker network rm "$run" >/dev/null 2>&1
}
trap cleanup EXIT
docker network create --internal --subnet "$net.0/24" "$run" >/dev/null || { echo "relay-pair-test: no network at $net.0/24 (another run?)"; exit 1; }
as_me=(--network "$run" --cap-drop ALL --security-opt no-new-privileges --user "$(id -u):$(id -g)" -e HOME=/tmp -w /tmp -v ccb-target:/target:ro)
start() { # NAME IP [DOCKER_OPTION...] -- COMMAND...: a container of the run, in the background
  local name=$1 ip=$2 opts=()
  shift 2
  while [ "$1" != -- ]; do opts+=("$1"); shift; done
  shift
  docker run -d --name "$run-$name" --ip "$ip" "${as_me[@]}" ${opts[@]+"${opts[@]}"} "$image" "$@" >/dev/null
}
logs() { docker logs "$run-$1" 2>&1; }
# has NAME PATTERN: whether a container's log has a line matching PATTERN. (grep reads the whole
# log: a grep -q that stops early fails the pipe, pipefail being on.)
has() { logs "$1" | grep -- "$2" >/dev/null; }
check() { if eval "$2"; then echo "ok   $1"; else echo "FAIL $1"; fail=1; fi; }
finish() {
  if [ "$fail" -ne 0 ]; then
    for c in mm node-x node-y botp1 botp2 botc1 botc2 stranger-p stranger-c; do
      echo "--- $c"
      logs "$c" | grep -v 'DEBG.*\(packet\|PRUDP\|prudp\)' | tail -n 60
    done
    echo "relay-pair-test: FAILED"
    exit 1
  fi
  echo "relay-pair-test: all passed"
  exit 0
}
key() { od -An -tx1 -N32 /dev/urandom | tr -d ' \n'; }
kx=$(key) ky=$(key)

# The matchmaking server. The cross-node pair's joiner (botc2) gets the lower account number.
read -r -d '' mm_config <<EOF
public_address = "$mm"
listen_ip = "0.0.0.0"
http_port = 8080
database = "/tmp/crosscom.db"
log_level = "debug"
relay_all = true
relay_ports = "$ports"

[relay_nodes]
link = "0.0.0.0:21049"

[[relay_nodes.nodes]]
id = "node-x"
address = "$nx"
ports = "$ports"
key = "$kx"

[[relay_nodes.nodes]]
id = "node-y"
address = "$ny"
ports = "$ports"
key = "$ky"
EOF
start mm "$mm" -e CONFIG="$mm_config" -e CROSSCOM_RELAY_FORCE="botp1=node-x botp2=node-x botc1=node-y botc2=node-x" -- sh -c "
  printf '%s\n' \"\$CONFIG\" >/tmp/mm.toml
  for n in botp1 botp2 botc2 botc1; do $server --config /tmp/mm.toml add-account \$n pass-\$n-1 >/dev/null || exit 1; done
  exec $server --config /tmp/mm.toml"

node() { # ID IP KEY MM_ADDRESS [TAP]: a relay node; with TAP, its link goes through a tap on 127.0.0.1
  local config="role = \"relay\"
public_address = \"$2\"
listen_ip = \"0.0.0.0\"
relay_ports = \"$ports\"
database = \"/tmp/crosscom.db\"
log_level = \"debug\"

[relay_role]
mm_address = \"$4\"
node_id = \"$1\"
key_file = \"/tmp/relay-link.key\""
  local tap=":"
  [ -z "${5:-}" ] || tap="$bot --link-tap $4 $mm:21049 & sleep 0.5"
  start "$1" "$2" -e CONFIG="$config" -e KEY="$3" -- sh -c "
    printf '%s\n' \"\$CONFIG\" >/tmp/node.toml
    (umask 077; printf '%s' \"\$KEY\" >/tmp/relay-link.key)
    $tap
    exec $server --config /tmp/node.toml"
}
node node-x "$nx" "$kx" 127.0.0.1:21049 tap
node node-y "$ny" "$ky" "$mm:21049"

up() { has mm "Relay node $1.* up"; }
for _ in $(seq 100); do
  up node-x && up node-y && break
  sleep 0.2
done
check "both relay nodes link to the server and are up" 'up node-x && up node-y'
[ "$fail" -eq 0 ] || finish

if [ -n "$netem" ]; then
  shape() { # CONTAINER DESTINATION...: netem on the container's traffic to those addresses only
    local c=$1
    shift
    local filters=""
    for ip in "$@"; do filters="$filters && tc filter add dev eth0 parent 1: protocol ip u32 match ip dst $ip/32 flowid 1:4"; done
    docker run --rm --network "container:$run-$c" --cap-drop ALL --cap-add NET_ADMIN "$image" sh -c \
      "tc qdisc add dev eth0 root handle 1: prio bands 4 && tc qdisc add dev eth0 parent 1:4 handle 40: netem $netem $filters"
  }
  check "netem ($netem) on the link between the server and the nodes" 'shape mm "$nx" "$ny" && shape node-x "$mm" && shape node-y "$mm"'
fi

pair() { # TAG HOST JOINER HOST_HOME JOINER_HOME PAIR_NODE: one pair, with a stranger meanwhile
  local tag=$1 host=$2 joiner=$3
  local hip jip sip
  case $tag in p) hip=$net.21 jip=$net.22 sip=$net.30 ;; *) hip=$net.23 jip=$net.24 sip=$net.31 ;; esac
  start "stranger-$tag" "$sip" -- "$bot" --stranger 15 "$nx:$ports" "$ny:$ports" "$mm:$ports"
  start "$host" "$hip" -- "$bot" "$mm" "$host" "pass-$host-1" 8080 --relay-pair host "$joiner" "$4" "$6" 60
  start "$joiner" "$jip" -- "$bot" "$mm" "$joiner" "pass-$joiner-1" 8080 --relay-pair join "$host" "$5" "$6"
  for c in "$host" "$joiner" "stranger-$tag"; do
    [ "$(docker wait "$run-$c")" = 0 ] || { echo "--- $c failed:"; logs "$c" | tail -n 20; }
  done
}
exited() { [ "$(docker inspect -f '{{.State.ExitCode}}' "$run-$1")" = 0 ]; }
pid_of() { logs "$1" | sed -n 's/.*signed in as [a-z0-9]* (PID \(0x[0-9a-f]*\)).*/\1/p' | head -n 1; }

# 1. A pair on one node.
pair p botp1 botp2 "$nx" "$nx" "$nx"
check "the host's game hears the joiner's through node-x, and none of what was sent alone" 'exited botp1'
check "the joiner's game hears the host's through node-x" 'exited botp2'
check "a stranger's packets to every relay port go nowhere" 'exited stranger-p'
# shellcheck disable=SC2034  # used by the checks below, which run their command strings with eval
hp=$(pid_of botp1) jp=$(pid_of botp2)
check "node-x relays the pair" 'has node-x "Relaying \($hp\|$jp\)"'
check "both were homed on node-x, as forced" '[ "$(logs mm | grep -c "relay home: node-x (forced)")" -ge 2 ]'
check "the server's own relay carries nothing" '! has mm "Relaying 0x"'
sleep 1.5
check "the tap sent an introduction and a report again" 'has node-x "tap: sent the server.s first introduction" && has node-x "tap: sent the node.s first report"'
check "node-x refuses the introduction sent again" 'has node-x "Link datagram refused: \(Duplicate\|TooOld\)"'
check "the server refuses the report sent again" 'has mm "Relay node node-x: link datagram refused: \(Duplicate\|TooOld\)"'
check "and neither took it for a restart" '! has node-x "MM restarted" && ! has mm "Relay node node-x.* restarted"'

# 2. A pair split over two nodes: the host's (node-y) carries it.
pair c botc1 botc2 "$ny" "$nx" "$ny"
hc=$(pid_of botc1) jc=$(pid_of botc2)
check "the host ($hc) has the higher account number than the joiner ($jc)" '[ $((hc)) -gt $((jc)) ]'
check "the split pair's games hear each other through node-y, the host's node" 'exited botc1 && exited botc2'
check "a stranger's packets go nowhere" 'exited stranger-c'
check "node-y relays them" 'has node-y "Relaying \($hc\|$jc\)"'
check "node-x carries none of their games" '! has node-x "Relaying \($hc\|$jc\)"'
check "the server logs relay_conflict for them, carried by node-y" 'has mm "relay_conflict $jc $hc node-x node-y: carried by node-y"'
check "and no port on node-x was given to the host" '! has mm "relay_conflict .*carried by node-x" && ! has botc2 "hosted by $hc at .*$nx"'
summary=$(docker exec "$run-mm" "$server" --config /tmp/mm.toml connections 1 2>&1)
check "and the connection records count it" 'grep "(relay_conflict): 1 joins" >/dev/null <<<"$summary"'
[ "$fail" -eq 0 ] || printf -- '--- connections 1\n%s\n' "$summary"
finish
