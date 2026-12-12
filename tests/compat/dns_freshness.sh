#!/bin/bash
# Embedded DNS answers must follow container changes immediately: every
# lookup runs right after the change, without sleeping. Prints one line per
# step with the addresses the local resolver returned (empty: not resolved).
# Compare the output of two binaries; names that are not local are forwarded
# upstream, so only local answers are printed.
#
# usage: tests/compat/dns_freshness.sh FAST_DOCKER FAST_DOCKER_ROOT   (store has `alpine`)
F=$1; export FAST_DOCKER_ROOT=$2
q() { echo "$1: $($F exec cli nslookup $2 2>&1 | grep -E '^Address: ' | sed 's/10\.[0-9]*\.0\./NET./' | tr '\n' ' ')"; }
$F rm -f web web2 cli db other >/dev/null 2>&1
$F network rm bnet bnet2 >/dev/null 2>&1
$F network create bnet >/dev/null; $F network create bnet2 >/dev/null
$F run -d --name cli --network bnet alpine sleep 1000 >/dev/null
$F run -d --name web --network bnet alpine sleep 1000 >/dev/null
q "1 web" web
$F rename web web2
q "2 old name" web; q "3 new name" web2
$F stop -t 0 web2 >/dev/null
q "4 stopped" web2
$F start web2 >/dev/null
q "5 restarted" web2
$F run -d --name db --network bnet --network-alias database alpine sleep 1000 >/dev/null
q "6 new" db; q "7 alias" database
$F run -d --name other --network bnet2 alpine sleep 1000 >/dev/null
q "8 other net" other
$F network connect bnet other
q "9 connected" other
$F network disconnect bnet other
q "10 disconnected" other
pid=$($F inspect -f '{{.State.Pid}}' db); kill -9 $pid; for i in 1 2 3 4 5 6 7 8 9 10; do [ -e /proc/$pid ] || break; sleep 0.05; done
q "11 killed" db
$F rm -f web2 cli db other >/dev/null 2>&1; $F network rm bnet bnet2 >/dev/null
