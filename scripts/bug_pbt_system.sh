#!/bin/sh
# Runs the system property tests (tests/bug_pbt_system): real fast-docker binary, real
# containers. Needs root. When /sys/fs/cgroup is not a cgroup2 mount (hybrid
# hierarchy), runs inside a private mount namespace with cgroup2 mounted there; the
# host's mounts are not changed.
#   scripts/bug_pbt_system.sh [TEST_FILTER] [extra libtest args]
set -eu
cd "$(dirname "$0")/.."
[ "$(id -u)" = 0 ] || { echo "bug_pbt_system: needs root" >&2; exit 2; }
cargo test --quiet --test bug_pbt_system --no-run
BIN=$(cargo test --quiet --test bug_pbt_system --no-run --message-format=json 2>/dev/null \
  | python3 -c 'import json,sys
for l in sys.stdin:
    x=json.loads(l)
    if x.get("reason")=="compiler-artifact" and x.get("executable") and x["target"]["name"]=="bug_pbt_system": print(x["executable"])')
FAST_DOCKER=$(cargo build --quiet --message-format=json 2>/dev/null | python3 -c 'import json,sys
for l in sys.stdin:
    x=json.loads(l)
    if x.get("reason")=="compiler-artifact" and x.get("executable") and x["target"]["name"]=="fast-docker": print(x["executable"])')
export FAST_DOCKER_PBT_BIN="$FAST_DOCKER"
# Bridges, iptables rules and cgroups are host-global: one system run at a time,
# across every checkout on this host.
run="flock /tmp/fast-docker-bug-pbt-system.lock $BIN --ignored --test-threads=1 $*"
if [ "$(stat -f -c %T /sys/fs/cgroup)" = cgroup2fs ]; then
  exec sh -c "$run"
fi
exec unshare -m sh -c "mount --make-rprivate / && mount -t cgroup2 none /sys/fs/cgroup && $run"
