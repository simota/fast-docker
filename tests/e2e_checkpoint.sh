#!/bin/bash
F=${FAST_DOCKER:-target/release/fast-docker}
pass=0
fail=0
failed=()

check() {
  local name="$1" expected="$2" actual="$3"
  if [[ "$actual" == *"$expected"* ]]; then
    pass=$((pass + 1))
  else
    fail=$((fail + 1))
    failed+=("$name")
    echo "FAIL: $name"
    echo "  expected to contain: $expected"
    echo "  actual: $actual"
  fi
}

command -v criu >/dev/null || { echo "criu not installed"; exit 2; }
$F rm -f $($F ps -aq) >/dev/null 2>&1

$F run -d --name ck alpine sh -c 'i=0; while true; do i=$((i+1)); echo $i; sleep 0.1; done' >/dev/null
sleep 1
ip_before=$($F inspect -f '{{.NetworkSettings.IPAddress}}' ck)
check "checkpoint create" "cp1" "$($F checkpoint create ck cp1 2>&1)"
check "stopped after checkpoint" "exited 0" "$($F inspect -f '{{.State.Status}} {{.State.ExitCode}}' ck)"
check "checkpoint ls" "cp1" "$($F checkpoint ls ck)"
last=$($F logs ck | tail -1)
sleep 0.5
check "restore" "ck" "$($F start --checkpoint cp1 ck 2>&1)"
sleep 0.5
first_after=$($F logs ck | awk -v l="$last" 'f{print; exit} $0==l{f=1}')
check "memory state continues" "$((last + 1))" "$first_after"
check "running after restore" "running" "$($F inspect -f '{{.State.Status}}' ck)"
check "same ip after restore" "$ip_before" "$($F inspect -f '{{.NetworkSettings.IPAddress}}' ck)"
check "exec after restore" "exec-ok" "$($F exec ck echo exec-ok)"
check "network after restore" "1 packets received" "$($F exec ck ping -c1 -W2 10.88.0.1)"
check "leave running" "running" "$($F checkpoint create --leave-running ck cp2 >/dev/null; $F inspect -f '{{.State.Status}}' ck)"
$F checkpoint rm ck cp1
check "checkpoint rm" "cp2" "$($F checkpoint ls ck)"
$F rm -f ck >/dev/null

$F run -d --name ckv -v ckvol:/data alpine sh -c 'echo before > /data/f; sleep 1000' >/dev/null
sleep 0.5
$F checkpoint create ckv c >/dev/null
$F start --checkpoint c ckv >/dev/null
check "volume container restore" "before" "$($F exec ckv cat /data/f)"
$F rm -f ckv >/dev/null
$F volume rm ckvol >/dev/null

D=$(mktemp -d)
$F run -d --name ckd alpine sleep 1000 >/dev/null
$F checkpoint create --checkpoint-dir $D ckd custom >/dev/null
check "checkpoint dir" "inventory.img" "$(ls $D/custom)"
$F start --checkpoint custom --checkpoint-dir $D ckd >/dev/null
check "restore from dir" "running" "$($F inspect -f '{{.State.Status}}' ckd)"
$F rm -f ckd >/dev/null
rm -rf $D

check "tty rejected" "TTY" "$($F run -dt --name ckt alpine sleep 100 >/dev/null; $F checkpoint create ckt x 2>&1; $F rm -f ckt >/dev/null)"

SOCK=/run/fast-docker-ck.sock
$F system service --experimental --socket $SOCK >/dev/null 2>&1 &
API=$!
for i in $(seq 1 100); do [ -S $SOCK ] && break; sleep 0.05; done
if command -v docker-cli >/dev/null; then
  export DOCKER_HOST=unix://$SOCK
  docker-cli run -d --name dck alpine sh -c 'i=0; while true; do i=$((i+1)); echo $i; sleep 0.1; done' >/dev/null 2>&1
  sleep 1
  check "docker checkpoint create" "d1" "$(docker-cli checkpoint create dck d1 2>&1)"
  check "docker checkpoint ls" "d1" "$(docker-cli checkpoint ls dck 2>&1)"
  docker-cli start --checkpoint d1 dck >/dev/null 2>&1
  check "docker start --checkpoint" "running" "$(docker-cli inspect -f '{{.State.Status}}' dck 2>&1)"
  docker-cli rm -f dck >/dev/null 2>&1
  unset DOCKER_HOST
fi
kill $API

echo "passed=$pass failed=$fail"
[ $fail -eq 0 ] || { printf '%s\n' "${failed[@]}"; exit 1; }
