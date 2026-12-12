#!/bin/sh
set -e
cd "$(dirname "$0")/.."
docker build -q -t fast-docker-dev -f scripts/Dockerfile.dev scripts >/dev/null
docker volume create fast-docker-cargo >/dev/null
docker volume create fast-docker-target >/dev/null
docker volume create fast-docker-data >/dev/null
exec docker run --rm -i --privileged --cgroupns=private \
  -v "$PWD":/src -w /src \
  -v fast-docker-cargo:/usr/local/cargo/registry \
  -v fast-docker-target:/src/target \
  -v fast-docker-data:/var/lib/fast-docker \
  -e CARGO_TERM_COLOR=never \
  fast-docker-dev "$@"
