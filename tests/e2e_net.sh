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

$F rm -f $($F ps -aq) >/dev/null 2>&1
for n in en1 en2 en6; do $F network rm $n >/dev/null 2>&1; done

(timeout 5 $F events --filter type=container --format '{{.Action}} {{.Actor.Attributes.name}}' > /tmp/e2e-events.txt &)
sleep 0.3
$F run --rm --name evc alpine true
$F run -d --name evk alpine sleep 100 >/dev/null
$F kill evk >/dev/null
$F rm evk >/dev/null
sleep 5
ev=$(cat /tmp/e2e-events.txt)
check "events create" "create evc" "$ev"
check "events start" "start evc" "$ev"
check "events die" "die evc" "$ev"
check "events destroy" "destroy evc" "$ev"
check "events kill" "kill evk" "$ev"
sleep 1
check "events since/until" "die" "$($F events --since 30s --until 0s --filter event=die --filter container=evc)"
check "events json" '"Action":"start"' "$($F events --since 30s --until 0s --format json --filter container=evc)"

$F network create en1 >/dev/null
$F network create en2 >/dev/null
$F network create --ipv6 en6 >/dev/null
$F run -d --name srv1 --network en1 --network-alias db alpine sleep 1000 >/dev/null
check "embedded resolver" "nameserver 127.0.0.11" "$($F run --rm --network en1 alpine cat /etc/resolv.conf)"
check "dns by name" "Address: 10." "$($F run --rm --network en1 alpine nslookup srv1 2>&1 | grep Address: | tail -1)"
check "dns by alias" "Address: 10." "$($F run --rm --network en1 alpine nslookup db 2>&1 | grep Address: | tail -1)"
check "dns external" "Address" "$($F run --rm --network en1 alpine nslookup example.com 2>&1 | grep Address: | tail -1)"
check "dns isolated networks" "bad address" "$($F run --rm --network en2 alpine ping -c1 -W1 srv1 2>&1)"
check "default bridge no dns" "nameserver" "$($F run --rm alpine cat /etc/resolv.conf | grep -v 127.0.0.11)"

$F run -d --name mover --network en2 alpine sleep 1000 >/dev/null
$F network connect --alias mv en1 mover
check "connect running eth1" "eth1" "$($F exec mover ip -4 addr)"
check "connect reachability" "1 packets received" "$($F exec mover ping -c1 -W2 srv1)"
check "connect alias dns" "Address: 10." "$($F exec srv1 nslookup mv 2>&1 | grep Address: | tail -1)"
check "inspect two networks" "en1 en2" "$($F inspect -f '{{range $k, $v := .NetworkSettings.Networks}}{{$k}} {{end}}' mover)"
check "network inspect lists" "mover" "$($F network inspect -f '{{json .Containers}}' en1)"
$F network disconnect en1 mover
check "disconnect removes iface" "" "$($F exec mover ip link | grep eth1)"
check "disconnect inspect" "en2" "$($F inspect -f '{{range $k, $v := .NetworkSettings.Networks}}{{$k}} {{end}}' mover)"
check "multi --network" "eth1" "$($F run --rm --network en1 --network en2 alpine ip -4 addr)"
check "static ip" "10.250.0.77" "$($F network create --subnet 10.250.0.0/24 enstatic >/dev/null; $F run --rm --network enstatic --ip 10.250.0.77 alpine ip -4 addr show eth0; $F network rm enstatic >/dev/null)"
check "mac address" "02:42:aa:bb:cc:dd" "$($F run --rm --mac-address 02:42:aa:bb:cc:dd alpine ip link show eth0)"
$F stop -t 0 mover >/dev/null
$F network connect en1 mover
$F start mover >/dev/null
check "connect stopped then start" "eth1" "$($F exec mover ip -4 addr)"

$F run -d --name v6srv --network en6 alpine sleep 1000 >/dev/null
check "ipv6 address" "inet6 fd" "$($F exec v6srv ip -6 addr show eth0)"
check "ipv6 default route" "default via fd" "$($F exec v6srv ip -6 route)"
check "ipv6 ping by name" "1 packets received" "$($F run --rm --network en6 alpine ping -6 -c1 -W2 v6srv)"
check "ipv6 inspect" "fd" "$($F inspect -f '{{range .NetworkSettings.Networks}}{{.GlobalIPv6Address}}{{end}}' v6srv)"
check "ipv6 network inspect" "true" "$($F network inspect -f '{{.EnableIPv6}}' en6)"

$F rm -f srv1 mover v6srv >/dev/null
for n in en1 en2 en6; do $F network rm $n >/dev/null; done

$F run -d --name ra --restart always alpine sleep 1000 >/dev/null
$F run -d --name ru --restart unless-stopped alpine sleep 1000 >/dev/null
$F run -d --name rus --restart unless-stopped alpine sleep 1000 >/dev/null
$F run -d --name rn alpine sleep 1000 >/dev/null
$F stop -t 0 rus >/dev/null
for c in ra ru rus rn; do p=$($F inspect -f '{{.State.Pid}}' $c); [ "$p" -gt 0 ] && kill -9 $p; done
pkill -9 -x fast-docker
echo previous-boot > ${FAST_DOCKER_ROOT:-/var/lib/fast-docker}/boot_id
states=$($F ps -a --format '{{.Names}}={{.State}}')
check "boot restore always" "ra=running" "$states"
check "boot restore unless-stopped" "ru=running" "$states"
check "boot keeps manual stop" "rus=exited" "$states"
check "boot keeps no policy" "rn=exited" "$states"
$F rm -f ra ru rus rn >/dev/null

$F network create concnet >/dev/null
for i in 1 2 3 4 5 6; do $F run -d --name conc$i --network concnet alpine sleep 1d >/dev/null & done
wait
check "concurrent starts get distinct IPs" "6" "$(for i in 1 2 3 4 5 6; do $F inspect conc$i -f '{{range .NetworkSettings.Networks}}{{.IPAddress}}{{end}}'; done | sort -u | grep -c .)"
for i in 1 2 3 4 5 6; do $F rm -f conc$i >/dev/null; done
$F network rm concnet >/dev/null

echo "passed=$pass failed=$fail"
[ $fail -eq 0 ] || { printf '%s\n' "${failed[@]}"; exit 1; }
