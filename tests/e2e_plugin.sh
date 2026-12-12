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

HERE=$(cd "$(dirname "$0")" && pwd)
$F rm -f $($F ps -aq) >/dev/null 2>&1
for p in $($F plugin ls -q 2>/dev/null); do $F plugin rm -f $p >/dev/null 2>&1; done

C=$(mktemp -d)
mkdir -p $C/rootfs
$F create --name plugrootfs python:3-alpine >/dev/null 2>&1
$F export plugrootfs | tar -x -C $C/rootfs
$F rm plugrootfs >/dev/null
cp $HERE/plugin/volplugin.py $C/rootfs/volplugin.py
cp $HERE/plugin/config.json $C/config.json

check "plugin create" "testvol" "$($F plugin create testvol $C 2>&1)"
check "plugin ls disabled" "false" "$($F plugin ls)"
check "plugin enable" "testvol" "$($F plugin enable testvol 2>&1)"
check "plugin ls enabled" "true" "$($F plugin ls --format '{{.Name}} {{.Enabled}}')"
check "plugin inspect" "docker.volumedriver/1.0" "$($F plugin inspect -f '{{json .Config.Interface}}' testvol)"
check "plugin hidden from ps" "" "$($F ps -a --format '{{.Names}}' | grep fast-docker-plugin)"

check "volume create via plugin" "pv1" "$($F volume create -d testvol pv1 2>&1)"
check "volume ls driver" "testvol" "$($F volume ls --format '{{.Driver}} {{.Name}}' | grep pv1)"
$F run --rm -v pv1:/data alpine sh -c 'echo plugin-data > /data/f'
check "data persisted in plugin volume" "plugin-data" "$($F run --rm -v pv1:/data alpine cat /data/f)"
check "volume inspect mountpoint" "propagated-mount" "$($F volume inspect -f '{{.Mountpoint}}' pv1)"
$F volume create -d testvol -o tmpfs=1 pvt >/dev/null
check "propagated mount reaches containers" "tmpfs" "$($F run --rm -v pvt:/t alpine sh -c 'grep " /t " /proc/mounts')"
check "disable refused while in use" "in use" "$($F plugin disable testvol 2>&1)"
$F volume rm pv1 pvt >/dev/null
check "volume removed via plugin" "" "$($F volume ls -q | grep -E '^pv')"

$F plugin disable testvol >/dev/null
check "set while disabled" "/data/alt" "$($F plugin set testvol VOL_ROOT=/data/alt; $F plugin inspect -f '{{json .Settings.Env}}' testvol)"
$F plugin enable testvol >/dev/null
$F volume create -d testvol pvalt >/dev/null
check "setting applied" "pvalt" "$(ls $($F info --format '{{.DockerRootDir}}')/plugins/*/propagated-mount/alt)"
$F volume rm pvalt >/dev/null

$F run -d --name preg -p 5001:5000 registry:2 >/dev/null 2>&1
sleep 1
$F plugin disable testvol >/dev/null
$F plugin rm testvol >/dev/null
$F plugin create localhost:5001/fast-docker/testvol:1 $C >/dev/null
check "plugin push" "digest: sha256:" "$($F plugin push localhost:5001/fast-docker/testvol:1 2>&1)"
$F plugin rm localhost:5001/fast-docker/testvol:1 >/dev/null
check "plugin install" "Installed plugin" "$($F plugin install --grant-all-permissions --alias tv2 localhost:5001/fast-docker/testvol:1 2>&1)"
check "installed plugin enabled" "tv2 true" "$($F plugin ls --format '{{.Name}} {{.Enabled}}')"
check "installed plugin works" "pv2" "$($F volume create -d tv2 pv2 2>&1)"
$F volume rm pv2 >/dev/null

SOCK=/run/fast-docker-plug.sock
$F system service --socket $SOCK >/dev/null 2>&1 &
API=$!
for i in $(seq 1 100); do [ -S $SOCK ] && break; sleep 0.05; done
if command -v docker-cli >/dev/null; then
  export DOCKER_HOST=unix://$SOCK
  check "docker plugin ls" "tv2" "$(docker-cli plugin ls 2>&1)"
  check "docker volume create -d" "dv1" "$(docker-cli volume create -d tv2 dv1 2>&1)"
  check "docker run plugin volume" "dk" "$(docker-cli run --rm -v dv1:/d alpine sh -c 'echo dk > /d/f; cat /d/f' 2>&1)"
  docker-cli volume rm dv1 >/dev/null 2>&1
  check "docker plugin disable" "tv2" "$(docker-cli plugin disable tv2 2>&1)"
  check "docker plugin enable" "tv2" "$(docker-cli plugin enable tv2 2>&1)"
  check "docker plugin inspect" "true" "$(docker-cli plugin inspect -f '{{.Enabled}}' tv2 2>&1)"
  unset DOCKER_HOST
fi
kill $API

$F plugin rm -f tv2 >/dev/null

PIDS=()
for m in net ipam authz; do
  python3 $HERE/plugin/miscplugin.py $m /run/docker/plugins/p$m.sock >/dev/null 2>&1 &
  PIDS+=($!)
done
for i in $(seq 1 50); do [ -S /run/docker/plugins/pauthz.sock ] && break; sleep 0.1; done
sleep 0.3
check "remote network create" "" "$($F network create -d pnet --subnet 10.124.0.0/16 rnet 2>&1 | grep -i error)"
check "remote network bridge" "pbr" "$(ip link show | grep -o 'pbr[0-9a-f]*' | head -1)"
$F run -d --name rn1 --network rnet alpine sleep 300 >/dev/null
check "remote endpoint ip" "10.124." "$($F exec rn1 ip -4 addr show eth0)"
check "remote endpoint reachable" "1 packets received" "$($F run --rm --network rnet alpine ping -c1 -W2 $($F inspect -f '{{range .NetworkSettings.Networks}}{{.IPAddress}}{{end}}' rn1))"
check "remote network dns" "1 packets received" "$($F run --rm --network rnet alpine ping -c1 -W2 rn1)"
$F rm -f rn1 >/dev/null
check "remote leave removes veth" "" "$(ip link show | grep -o 'ph[0-9a-f]\{8\}')"
$F network rm rnet >/dev/null
check "remote network delete" "" "$(ip link show | grep -o 'pbr[0-9a-f]*')"
$F network create --ipam-driver pipam inet >/dev/null
check "ipam pool" "10.123.0.0/24" "$($F network inspect -f '{{json .IPAM}}' inet)"
check "ipam address" "10.123.0.1" "$($F run --rm --network inet alpine ip -4 addr show eth0)"
$F network rm inet >/dev/null
SOCK2=/run/fast-docker-authz.sock
$F system service --socket $SOCK2 --authorization-plugin pauthz >/dev/null 2>&1 &
API2=$!
for i in $(seq 1 100); do [ -S $SOCK2 ] && break; sleep 0.05; done
check "authz allows" "allowed-vol" "$(curl -s --unix-socket $SOCK2 -XPOST -H 'Content-Type: application/json' -d '{"Name":"allowed-vol"}' http://x/v1.47/volumes/create)"
check "authz denies" "authorization denied by plugin pauthz: deny-me is not allowed" "$(curl -s --unix-socket $SOCK2 -XPOST -H 'Content-Type: application/json' -d '{"Name":"deny-me"}' http://x/v1.47/volumes/create)"
if command -v docker-cli >/dev/null; then
  check "authz via docker cli" "authorization denied" "$(DOCKER_HOST=unix://$SOCK2 docker-cli volume create deny-me 2>&1)"
fi
kill $API2
$F volume rm allowed-vol >/dev/null 2>&1
kill ${PIDS[@]}
check "plugin rm" "" "$($F plugin ls -q)"
$F rm -f preg >/dev/null
rm -rf $C

echo "passed=$pass failed=$fail"
[ $fail -eq 0 ] || { printf '%s\n' "${failed[@]}"; exit 1; }
