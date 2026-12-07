#!/bin/sh
set -e
cd "$(dirname "$0")/.."
docker build -q -t fdock-dev -f scripts/Dockerfile.dev scripts >/dev/null
docker volume create fdock-cargo >/dev/null
docker volume create fdock-target >/dev/null
docker volume create fdock-data >/dev/null
exec docker run --rm -i --privileged --cgroupns=private \
  -v "$PWD":/src -w /src \
  -v fdock-cargo:/usr/local/cargo/registry \
  -v fdock-target:/src/target \
  -v fdock-data:/var/lib/fdock \
  -e CARGO_TERM_COLOR=never \
  fdock-dev "$@"
