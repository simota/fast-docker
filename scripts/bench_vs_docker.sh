#!/bin/sh
# usage: [DOCKER_VERSION=X.Y.Z] scripts/bench_vs_docker.sh [--help | OPTIONS of scripts/bench_vs_docker.py]
set -e
cd "$(dirname "$0")/.."
docker build -q -t fast-docker-dev -f scripts/Dockerfile.dev scripts >/dev/null
docker build -q -t fast-docker-bench ${DOCKER_VERSION:+--build-arg DOCKER_VERSION="$DOCKER_VERSION"} \
  -f scripts/Dockerfile.bench scripts >/dev/null
exec docker run --rm -i --privileged --cgroupns=private \
  -v "$PWD":/src -w /src \
  -v fast-docker-cargo:/usr/local/cargo/registry \
  -v fast-docker-target:/src/target \
  -v /var/lib/docker -v /var/lib/fast-docker -v /bench \
  -e CARGO_TERM_COLOR=never -e PYTHONDONTWRITEBYTECODE=1 \
  fast-docker-bench sh -c 'cargo build --release --quiet && exec python3 scripts/bench_vs_docker.py "$@"' sh "$@"
