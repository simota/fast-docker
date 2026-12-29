#!/bin/bash
# Runs the same commands through fast-docker's own CLI and through the docker CLI
# talking to fast-docker's Engine API, and fails on any difference. The two front
# ends share one implementation of list filters (src/filters.rs), prunes and
# create validation (ops::validate_create); this keeps them from drifting.
#
# Run inside `scripts/dev.sh bash` (or any root shell with cgroup v2), with
# fast-docker built. Uses an image that is already present or can be pulled.
#   FAST_DOCKER=target/release/fast-docker DOCKER=docker-cli IMAGE=alpine tests/compat/cli_api_parity.sh
F=${FAST_DOCKER:-target/release/fast-docker}
DOCKER=${DOCKER:-docker-cli}
IMAGE=${IMAGE:-alpine}
SOCK=${SOCK:-/run/fast-docker-parity.sock}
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
$F run -d --name pc -l app=x "$IMAGE" sleep 600 >/dev/null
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
    echo "  fast-docker CLI:  $a"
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
same "ps label lists only running without -a" ps --filter label=app=x --format '{{.Names}}'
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
same "volume fields" volume ls --filter label=env=prod --format '{{.Driver}}|{{.Name}}|{{.Scope}}|{{.Labels}}|{{.Links}}|{{.Size}}|{{.Group}}|{{.Availability}}|{{.Status}}'
same "volume table" volume ls --filter label=env --format 'table {{.Name}}\t{{.Labels}}\t{{.Size}}'
same "commit bad change" commit -c 'BOGUS x' pc parity-commit:bad
same "images reference" images --filter reference=$IMAGE --format '{{.Repository}}'
same "images reference none" images --filter reference=nomatch --format '{{.Repository}}'
same "images label" images --filter label=nosuch=label --format '{{.Repository}}'
same "images unknown key" images --filter bogus=1
same "system df summary" system df --format '{{.Type}} {{.TotalCount}} {{.Active}} {{.Size}} {{.Reclaimable}}'
same "system df json" system df --format json
same "create bad restart" create -l parity=1 --restart bogus $IMAGE true
same "create rm and restart" create -l parity=1 --rm --restart always $IMAGE true
same "run rm and restart" run -l parity=1 --rm --restart always $IMAGE true
same "create relative workdir" create -l parity=1 -w rel $IMAGE true
same "create bad log driver" create -l parity=1 --log-driver bogus $IMAGE true
same "create bad runtime" create -l parity=1 --runtime kata $IMAGE true
same "create publish with container network" create -l parity=1 -p 80 --network container:pc $IMAGE true
same "create missing image" create -l parity=1 --pull never nosuch-image true

# The docker CLI rejects a malformed --filter while parsing flags, with cobra's
# usage text; fast-docker gives the same reason without that usage block.
case "$($F ps -a --filter nokey 2>&1)" in
  *"bad format of filter (expected name=value)"*) pass=$((pass + 1)) ;;
  *) fail=$((fail + 1)); echo "FAIL: ps --filter without '=' is not rejected" ;;
esac

# A container created by `fast-docker create FLAGS` must look exactly like one the
# docker CLI creates with the same FLAGS through the API, warnings included.
n=0
inspected() {
  $F inspect "$1" | jq -S '.[0] | del(.Id, .Created, .Name, .HostnamePath, .HostsPath, .ResolvConfPath, .LogPath, .GraphDriver, .Config.Hostname)'
}
create_same() {
  n=$((n + 1))
  local wa wb a b
  wa=$($F create --name pf$n -l parity=1 "$@" "$IMAGE" true 2>&1 >/dev/null)
  wb=$($D create --name pd$n -l parity=1 "$@" "$IMAGE" true 2>&1 >/dev/null)
  a=$(inspected pf$n 2>&1); b=$(inspected pd$n 2>&1)
  if [ "$a" == "$b" ] && [ "$wa" == "$wb" ]; then
    pass=$((pass + 1))
  else
    fail=$((fail + 1))
    echo "DIFF: create $*"
    [ "$wa" == "$wb" ] || echo "  warnings: fast-docker=[$wa] docker=[$wb]"
    diff <(echo "$a") <(echo "$b") | grep '^[<>]' | head -10 | sed 's/^/  /'
  fi
}
create_same -e A=1 -w /tmp -u 1000
create_same --memory 64m --memory-swap 128m --cpus 1.5 --cpu-shares 512 --pids-limit 50
create_same -p 8080:80 -p 127.0.0.1:9090:90/udp --expose 7000
create_same -v /tmp:/data:ro --tmpfs /run:size=64k --mount type=volume,source=parityvol,target=/v
create_same --restart on-failure:3 --stop-signal SIGINT --stop-timeout 5 --init
create_same --cap-add net_admin --cap-drop CHOWN --cap-add all --read-only --security-opt no-new-privileges
create_same --dns 1.1.1.1 --dns-search x.com --dns-option ndots:2 --add-host h:1.2.3.4 --hostname box --domainname d.com
create_same --health-cmd true --health-interval 5s --health-retries 2
create_same --ulimit nofile=100:200 --sysctl net.ipv4.ip_forward=1 --shm-size 128m --oom-score-adj 100
create_same --log-driver json-file --log-opt max-size=1m --entrypoint /bin/sh -t -i
create_same --cpuset-mems 0 --blkio-weight 300 --annotation a=b --device-cgroup-rule 'c 1:3 r'
create_same --blkio-weight-device /dev/null:200 --device-read-bps /dev/null:1mb --device-write-iops /dev/null:100
create_same --link-local-ip 169.254.1.1 --oom-kill-disable --memory-swappiness 10
$F volume rm parityvol >/dev/null 2>&1

# commit pauses a running container by default and thaws it; -p=false does
# not pause. The docker CLI sends pause only when it is false (pause=0).
commit_pauses() {
  local since
  since=$(date +%s)
  "$@" >/dev/null 2>&1 || { echo "commit failed: $*"; return; }
  sleep 1
  printf '%s %s' "$($F events --since "$since" --until "$(date +%s)" --filter container=pc --format '{{.Action}}' | grep -E '^(pause|unpause|commit)$' | tr '\n' ,)" "$($F inspect -f '{{.State.Paused}}' pc)"
}
for front in "$F" "$D"; do
  for args in "" "-p=false"; do
    got=$(commit_pauses $front commit $args pc parity-commit:x)
    want="pause,unpause,commit, false"
    [ -n "$args" ] && want="commit, false"
    if [ "$got" == "$want" ]; then pass=$((pass + 1)); else fail=$((fail + 1)); echo "DIFF: commit $args via $front: got '$got', want '$want'"; fi
  done
done
$F rmi -f parity-commit:x >/dev/null 2>&1

# Results recorded from Docker Engine 29.10.2.
gives() {
  local name=$1 want=$2 got
  shift 2
  got=$("$@" 2>&1)
  if [ "$got" == "$want" ]; then pass=$((pass + 1)); else fail=$((fail + 1)); echo "FAIL: $name: got '$got', want '$want'"; fi
}
copied() { "$@" - | tar tf - | tr '\n' ' '; }
attached() {
  local out code
  out=$(mktemp)
  timeout -s KILL 10 $DOCKER -H unix://$SOCK attach pattach >"$out" 2>&1 &
  sleep 1
  $D exec pattach touch /go
  wait $!
  code=$?
  echo "$(cat "$out") rc=$code"
  rm -f "$out"
}
matching() { $D ps --filter "publish=$1" --format '{{.Names}}'; }

$D run -d --name pattach -l parity=1 -p 28081:6379 -p 5353/udp "$IMAGE" sh -c 'mkdir -p /o/d; echo x >/o/d/f; ln -s /o /l; until [ -e /go ]; do sleep 0.1; done; echo attached' >/dev/null
gives "container id length" 64 sh -c "printf %s \$($DOCKER -H unix://$SOCK inspect -f '{{.Id}}' pattach) | wc -c | tr -d ' '"
gives "attached run" "hi" timeout -s KILL 10 $DOCKER -H unix://$SOCK run --rm "$IMAGE" echo hi
gives "attached run with stdin" "piped" sh -c "echo piped | timeout -s KILL 10 $DOCKER -H unix://$SOCK run --rm -i $IMAGE cat"
for front in "$F" "$D"; do
  gives "run terminal size via $front" "30 100" sh -c "python3 tests/pty_run.py 30 100 $front run --rm -it $IMAGE stty size | tr -d '\r'"
  gives "exec terminal size via $front" "30 100" sh -c "python3 tests/pty_run.py 30 100 $front exec -it pattach stty size | tr -d '\r'"
  gives "cp contents via $front" "./ ./d/ ./d/f " copied $front cp pattach:/o/.
  gives "cp directory via $front" "o/ o/d/ o/d/f " copied $front cp pattach:/o
  gives "cp directory with a slash via $front" "o/ o/d/ o/d/f " copied $front cp pattach:/o/
  gives "cp contents of a link via $front" "./ ./d/ ./d/f " copied $front cp pattach:/l/.
  dir=$(mktemp -d)
  $front cp pattach:/o/. "$dir" >/dev/null 2>&1
  $front cp pattach:/o/. "$dir/new" >/dev/null 2>&1
  gives "cp contents to the host via $front" "./d/f ./new/d/f" sh -c "cd $dir && find . -type f | sort | xargs"
  $front cp "$dir/." pattach:/tmp >/dev/null 2>&1
  gives "cp contents from the host via $front" "x" $D exec pattach cat /tmp/new/d/f
  $D exec pattach rm -r /tmp/new /tmp/d
  rm -r "$dir"
done
random=$($D port pattach 5353/udp | head -1 | sed 's/.*://')
gives "ps publish by host port" "pattach" matching 28081/tcp
gives "ps publish in a host port range" "pattach" matching 28080-28082
gives "ps publish by allocated host port" "pattach" matching "$random/udp"
gives "ps publish ignores the container port" "" matching 6379/tcp
gives "attach to a running container" "attached rc=0" attached
gives "extra host on the host network" "192.0.2.9 probe.test" sh -c "$DOCKER -H unix://$SOCK run --rm --network host --add-host=probe.test:192.0.2.9 $IMAGE grep probe /etc/hosts | tr '\t' ' '"
gives "host-gateway on the host network" "$($F network inspect bridge | jq -r '.[0].IPAM.Config[0].Gateway') gw.test" sh -c "$DOCKER -H unix://$SOCK run --rm --network host --add-host=gw.test:host-gateway $IMAGE grep gw.test /etc/hosts | tr '\t' ' '"
config=$(mktemp -d)
$F --config "$config" context create parity-config --docker host=unix:///nowhere.sock >/dev/null 2>&1
gives "--config selects the client directory" "parity-config" sh -c "DOCKER_CONFIG=$config $F context ls -q | grep parity-config"
rm -r "$config"
$D rm -f pattach >/dev/null

json='Content-Type: application/json'
status "unknown filter key" 400 'http://x/containers/json?filters=%7B%22bogus%22%3A%5B%221%22%5D%7D'
status "malformed filters" 400 'http://x/containers/json?filters=%7Bbad'
status "rm and restart" 400 -XPOST -H "$json" -d "{\"Image\":\"$IMAGE\",\"HostConfig\":{\"AutoRemove\":true,\"RestartPolicy\":{\"Name\":\"always\"}}}" http://x/containers/create
status "blkio weight" 400 -XPOST -H "$json" -d "{\"Image\":\"$IMAGE\",\"HostConfig\":{\"BlkioWeight\":70000}}" http://x/containers/create
status "missing image" 404 -XPOST -H "$json" -d '{"Image":"nosuch-image"}' http://x/containers/create
status "bad log driver" 400 -XPOST -H "$json" -d "{\"Image\":\"$IMAGE\",\"HostConfig\":{\"LogConfig\":{\"Type\":\"bogus\"}}}" http://x/containers/create
status "build prune unknown key" 400 -XPOST 'http://x/build/prune?filters=%7B%22bogus%22%3A%5B%221%22%5D%7D'
status "build prune bad keep-storage" 400 -XPOST 'http://x/build/prune?keep-storage=lots'
status "prune unknown key" 400 -XPOST 'http://x/containers/prune?filters=%7B%22bogus%22%3A%5B%221%22%5D%7D'

cleanup
echo "parity: $pass passed, $fail failed"
[ $fail -eq 0 ]
