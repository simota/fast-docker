#!/bin/bash
# Runs the same commands through fdock's own CLI and through the docker CLI
# talking to fdock's Engine API, and fails on any difference. The two front
# ends share one implementation of list filters (src/filters.rs), prunes and
# create validation (ops::validate_create); this keeps them from drifting.
#
# Run inside `scripts/dev.sh bash` (or any root shell with cgroup v2), with
# fdock built. Uses an image that is already present or can be pulled.
#   FDOCK=target/release/fdock DOCKER=docker-cli IMAGE=alpine tests/compat/cli_api_parity.sh
F=${FDOCK:-target/release/fdock}
DOCKER=${DOCKER:-docker-cli}
IMAGE=${IMAGE:-alpine}
SOCK=${SOCK:-/run/fdock-parity.sock}
D="timeout -s KILL 60 $DOCKER -H unix://$SOCK"
pass=0
fail=0

rm -f $SOCK
$F system service --socket $SOCK 2>/tmp/parity-api.log &
API=$!
trap 'kill $API 2>/dev/null' EXIT
for i in $(seq 1 100); do [ -S $SOCK ] && break; sleep 0.05; done
$F image inspect "$IMAGE" >/dev/null 2>&1 || $F pull "$IMAGE" >/dev/null || exit 1

cleanup() {
  $F rm -f pa pb pc >/dev/null 2>&1
  $F network rm pn1 pn2 >/dev/null 2>&1
  $F volume rm pv1 pv2 >/dev/null 2>&1
  $F ps -aq --filter label=parity=1 | xargs -r $F rm -f >/dev/null 2>&1
}
cleanup
$F create --name pa -l app=x -l tier=web "$IMAGE" true >/dev/null
$F run --name pb -l app=x -l tier=db "$IMAGE" true >/dev/null
$F run -d --name pc "$IMAGE" sleep 60 >/dev/null
$F network create --label env=prod pn1 >/dev/null
$F network create --label env=dev pn2 >/dev/null
$F volume create --label env=prod pv1 >/dev/null
$F volume create --label env=dev pv2 >/dev/null

# Sorted output plus exit code, with the program name ($1) replaced by PROG.
run() {
  local prog=$1; shift
  local out code
  out=$("$@" 2>&1); code=$?
  printf '%s\nexit=%s' "$out" "$code" | sed "s#\b$prog\b#PROG#g" | sort | tr '\n' ' '
}

same() {
  local name=$1; shift
  local a b
  a=$(run "$(basename "$F")" $F "$@")
  b=$(run "$(basename "$DOCKER")" $D "$@")
  if [ "$a" == "$b" ]; then
    pass=$((pass + 1))
  else
    fail=$((fail + 1))
    echo "DIFF: $name"
    echo "  fdock CLI:  $a"
    echo "  docker CLI: $b"
  fi
}

# Raw API status codes for errors the docker CLI would mask.
status() {
  local name=$1 want=$2; shift 2
  local got
  got=$(curl -s -o /dev/null -w '%{http_code}' --unix-socket $SOCK "$@")
  if [ "$got" == "$want" ]; then pass=$((pass + 1)); else fail=$((fail + 1)); echo "STATUS: $name: got $got, want $want"; fi
}

same "ps status alternatives" ps -a --filter status=exited --filter status=running --format '{{.Names}}'
same "ps every label must match" ps -a --filter label=app=x --filter label=tier=web --format '{{.Names}}'
same "ps exited" ps -a --filter exited=0 --format '{{.Names}}'
same "ps ancestor" ps -a --filter ancestor=$IMAGE --format '{{.Names}}'
same "ps name" ps -a --filter name=^p[ab] --format '{{.Names}}'
same "ps unknown key" ps -a --filter bogus=1
same "ps bad status" ps -a --filter status=bogus
same "ps before missing" ps -a --filter before=nosuch
same "network label" network ls --filter label=env=prod --format '{{.Name}}'
same "network labels all" network ls --filter label=env=prod --filter label=env=dev --format '{{.Name}}'
same "network type" network ls --filter type=custom --format '{{.Name}}'
same "network unknown key" network ls --filter bogus=1
same "volume label" volume ls --filter label=env=prod --format '{{.Name}}'
same "volume dangling" volume ls --filter dangling=false --format '{{.Name}}'
same "volume bad dangling" volume ls --filter dangling=maybe
same "volume unknown key" volume ls --filter bogus=1
same "images reference" images --filter reference=$IMAGE --format '{{.Repository}}'
same "images reference none" images --filter reference=nomatch --format '{{.Repository}}'
same "images label" images --filter label=nosuch=label --format '{{.Repository}}'
same "images unknown key" images --filter bogus=1
same "create bad restart" create -l parity=1 --restart bogus $IMAGE true
same "create rm and restart" create -l parity=1 --rm --restart always $IMAGE true
same "run rm and restart" run -l parity=1 --rm --restart always $IMAGE true
same "create relative workdir" create -l parity=1 -w rel $IMAGE true
same "create bad log driver" create -l parity=1 --log-driver bogus $IMAGE true
same "create bad runtime" create -l parity=1 --runtime kata $IMAGE true
same "create publish with container network" create -l parity=1 -p 80 --network container:pc $IMAGE true
same "create missing image" create -l parity=1 --pull never nosuch-image true

# The docker CLI rejects a malformed --filter while parsing flags, with cobra's
# usage text; fdock gives the same reason without that usage block.
case "$($F ps -a --filter nokey 2>&1)" in
  *"bad format of filter (expected name=value)"*) pass=$((pass + 1)) ;;
  *) fail=$((fail + 1)); echo "FAIL: ps --filter without '=' is not rejected" ;;
esac

json='Content-Type: application/json'
status "unknown filter key" 400 'http://x/containers/json?filters=%7B%22bogus%22%3A%5B%221%22%5D%7D'
status "malformed filters" 400 'http://x/containers/json?filters=%7Bbad'
status "rm and restart" 400 -XPOST -H "$json" -d "{\"Image\":\"$IMAGE\",\"HostConfig\":{\"AutoRemove\":true,\"RestartPolicy\":{\"Name\":\"always\"}}}" http://x/containers/create
status "blkio weight" 400 -XPOST -H "$json" -d "{\"Image\":\"$IMAGE\",\"HostConfig\":{\"BlkioWeight\":70000}}" http://x/containers/create
status "missing image" 404 -XPOST -H "$json" -d '{"Image":"nosuch-image"}' http://x/containers/create
status "bad log driver" 400 -XPOST -H "$json" -d "{\"Image\":\"$IMAGE\",\"HostConfig\":{\"LogConfig\":{\"Type\":\"bogus\"}}}" http://x/containers/create
status "prune unknown key" 400 -XPOST 'http://x/containers/prune?filters=%7B%22bogus%22%3A%5B%221%22%5D%7D'

cleanup
echo "parity: $pass passed, $fail failed"
[ $fail -eq 0 ]
