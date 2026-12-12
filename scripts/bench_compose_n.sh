#!/bin/bash
# compose up / ps / no-op up / down latency for a two-service project (one
# named volume) with the containers already in FAST_DOCKER_ROOT. Run once against an
# empty store and once against a store holding N containers (e.g. the fixture
# of scripts/bench_lifecycle.py) to see what N costs.
# Prints "<ms> <exit code> <command>" per step.
# usage: scripts/bench_compose_n.sh FAST_DOCKER FAST_DOCKER_ROOT [ROUNDS]   (store has `alpine`)
# Root, cgroup v2 at /sys/fs/cgroup.
F=$1; export FAST_DOCKER_ROOT=$2; R=${3:-3}
cd "$(mktemp -d)" && mkdir benchn && cd benchn
cat > compose.yaml <<'YAML'
services:
  web:
    image: alpine
    command: sleep 1000
  db:
    image: alpine
    command: sleep 1000
    volumes:
      - data:/data
volumes:
  data:
YAML
t(){ s=$(date +%s%N); "$@" >/dev/null 2>&1; rc=$?; e=$(date +%s%N); echo "$(( (e-s)/1000000 )) $rc $(echo $* | sed 's|.*/fast-docker[^ ]* ||')"; }
for r in $(seq $R); do
  t $F compose up -d
  t $F compose ps
  t $F compose up -d
  t $F compose down -v -t 0
done
