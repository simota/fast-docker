#!/bin/bash
# Embedded DNS lookup latency and DNS-server CPU from inside a container on a
# user-defined network. Each busybox `nslookup NAME` sends an A and an AAAA
# query to 127.0.0.11 and includes the nslookup process start.
#
# usage: FAST_DOCKER=path/to/fast-docker FAST_DOCKER_ROOT=store scripts/bench_dns.sh [LOOKUPS] [ROUNDS]
# The store needs the `alpine` image. To measure with N stored containers,
# populate the store first (e.g. like the fixture of scripts/bench_lifecycle.py).
# Root, cgroup v2 at /sys/fs/cgroup.
F=${FAST_DOCKER:-target/release/fast-docker}; L=${1:-1000}; R=${2:-3}
$F network create benchdns >/dev/null 2>&1
$F rm -f benchdns-web benchdns-cli >/dev/null 2>&1
$F run -d --name benchdns-web --network benchdns alpine sleep 100000 >/dev/null
$F run -d --name benchdns-cli --network benchdns alpine sleep 100000 >/dev/null
cpid=$($F inspect -f '{{.State.Pid}}' benchdns-cli)
# The DNS server is the fast-docker process inside the client's network namespace.
ns=$(readlink /proc/$cpid/ns/net); dpid=""
for p in $(pgrep -f fast-docker); do [ "$(readlink /proc/$p/ns/net 2>/dev/null)" = "$ns" ] && dpid=$p; done
cpu() { awk '{print $14+$15}' /proc/$dpid/stat; }
echo "stored containers: $($F ps -aq | wc -l)"
for r in $(seq $R); do
  c0=$(cpu)
  $F exec benchdns-cli sh -c "i=0; t0=\$(cat /proc/uptime); while [ \$i -lt $L ]; do nslookup benchdns-web >/dev/null 2>&1 || echo FAIL; i=\$((i+1)); done; t1=\$(cat /proc/uptime); echo \"\$t0 \$t1\"" |
    awk -v L=$L '/FAIL/{f++} !/FAIL/{t=($3-$1)*1000} END{printf "%d lookups: %.0f ms (%.3f ms/lookup), failed %d", L, t, t/L, f}'
  c1=$(cpu); echo ", dns-server cpu $(( (c1-c0)*10 )) ms"
done
$F rm -f benchdns-web benchdns-cli >/dev/null
$F network rm benchdns >/dev/null
