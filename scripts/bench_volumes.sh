#!/bin/bash
# Volume commands with the stored containers already in FAST_DOCKER_ROOT (needs the
# `alpine` image). Prints timings; writes comparable outputs to OUTPREFIX.out
# (diff two binaries; anonymous volume names are random).
# Root, cgroup v2 at /sys/fs/cgroup.
# usage: scripts/bench_volumes.sh FAST_DOCKER ROOT OUTPREFIX
F=$1; export FAST_DOCKER_ROOT=$2; O=$3
t(){ s=$(date +%s%N); "$@" >/dev/null 2>&1; e=$(date +%s%N); echo "$(( (e-s)/1000000 ))ms $(echo $* | sed 's|.*/fast-docker[^ ]* ||')"; }
for i in 1 2 3; do t $F run --rm -v benchvol:/data alpine true; done
for i in $(seq 20); do $F volume create pv$i >/dev/null; done
$F create --name vu1 -v pv1:/a alpine true >/dev/null
$F run -d --name vu2 -v pv2:/a alpine sleep 1000 >/dev/null
$F run -d --name vu3 -v /data alpine sleep 1000 >/dev/null   # anonymous, in use
$F run --name vu4 -v /data alpine true >/dev/null            # anonymous, stopped user
$F volume create --label k=v pv21 >/dev/null
t $F volume ls --filter dangling=true
t $F system df
{ $F volume ls --filter dangling=true; $F volume ls --filter dangling=false | sort; $F system df; $F network inspect bridge -f '{{len .Containers}}'; } > $O.out 2>&1
t $F volume prune -f
t $F volume prune -a -f --filter label=k=v
t $F volume prune -a -f
{ $F volume ls | sort; } >> $O.out 2>&1
$F rm -f vu1 vu2 vu3 vu4 >/dev/null; $F volume prune -a -f >/dev/null; $F volume rm benchvol >/dev/null 2>&1
