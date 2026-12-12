#!/bin/bash
# Times `compose stop/restart/down` (default 10 s stop timeout) for a project
# whose services ignore SIGTERM (sleep as PID 1): a chain web -> api -> db and
# three independent services. Prints the order in which containers finished
# stopping (dependents must finish before their dependencies).
# usage: scripts/bench_compose_stop.sh FAST_DOCKER FAST_DOCKER_ROOT   (store has `alpine`)
# Root, cgroup v2 at /sys/fs/cgroup.
F=$1; export FAST_DOCKER_ROOT=$2
cd "$(mktemp -d)" && mkdir proj2 && cd proj2
cat > compose.yaml <<'YAML'
services:
  db:    {image: alpine, command: sleep 1000}
  cache: {image: alpine, command: sleep 1000}
  w1:    {image: alpine, command: sleep 1000}
  w2:    {image: alpine, command: sleep 1000}
  api:   {image: alpine, command: sleep 1000, depends_on: [db]}
  web:   {image: alpine, command: sleep 1000, depends_on: [api]}
YAML
t(){ s=$(date +%s%N); "$@" >/dev/null 2>&1; rc=$?; e=$(date +%s%N); echo "$(( (e-s)/1000000 ))ms rc=$rc $(echo $* | sed 's|.*/fast-docker[^ ]* ||')"; }
order() { for s in web api db cache w1 w2; do echo "$s $($F inspect -f '{{.State.FinishedAt}}' proj2-$s-1)"; done | sort -k2 | awk '{printf "%s ", $1}'; echo; }
t $F compose up -d
t $F compose stop; echo "stop finish order: $(order)"
t $F compose up -d
t $F compose restart
t $F compose down
