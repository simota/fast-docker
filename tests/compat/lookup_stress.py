#!/usr/bin/env python3
"""Concurrent writers vs. the container lookup index, checked against a
binary that resolves containers by scanning (the baseline).

Runs WORKERS processes of the candidate fast-docker that create, rename and remove
containers at the same time (names drawn from a small set, so creates and
renames collide on purpose), then resolves every container by name, full ID
and short ID, plus every name and a few prefixes, with both binaries on the
same store and requires identical output.

  tests/compat/lookup_stress.py --baseline OLD_FAST_DOCKER --candidate NEW_FAST_DOCKER \
      --image IMAGE [--ops 60] [--workers 8]

IMAGE must already exist in the store at $FAST_DOCKER_ROOT (a fresh temporary root
is used if FAST_DOCKER_ROOT is unset; the image is then imported from --rootfs-tar).
"""
import argparse
import os
import random
import subprocess
import sys
import tempfile
from concurrent.futures import ThreadPoolExecutor

NAMES = [f"s{i}" for i in range(12)]


def main() -> int:
    ap = argparse.ArgumentParser()
    ap.add_argument("--baseline", required=True)
    ap.add_argument("--candidate", required=True)
    ap.add_argument("--image", default="benchimg")
    ap.add_argument("--rootfs-tar")
    ap.add_argument("--ops", type=int, default=60)
    ap.add_argument("--workers", type=int, default=8)
    ap.add_argument("--seed", type=int, default=1)
    a = ap.parse_args()
    env = dict(os.environ)
    if "FAST_DOCKER_ROOT" not in env:
        env["FAST_DOCKER_ROOT"] = tempfile.mkdtemp(prefix="fast-docker-stress-")
        subprocess.run([a.candidate, "import", a.rootfs_tar, a.image], env=env, check=True, capture_output=True)

    def fd(binary, *args):
        p = subprocess.run([binary, *args], env=env, capture_output=True, text=True)
        return p.returncode, p.stdout, p.stderr

    def worker(w: int):
        rng = random.Random(a.seed * 1000 + w)
        for _ in range(a.ops):
            r = rng.random()
            if r < 0.45:
                fd(a.candidate, "create", "--name", rng.choice(NAMES), a.image, "true")
            elif r < 0.55:
                fd(a.candidate, "create", a.image, "true")
            elif r < 0.8:
                fd(a.candidate, "rename", rng.choice(NAMES), rng.choice(NAMES))
            else:
                fd(a.candidate, "rm", "-f", rng.choice(NAMES))

    with ThreadPoolExecutor(a.workers) as ex:
        list(ex.map(worker, range(a.workers)))

    _, out, _ = fd(a.baseline, "ps", "-a", "--no-trunc", "--format", "{{.ID}} {{.Names}}")
    rows = [l.split() for l in out.splitlines() if l.strip()]
    keys = set(NAMES) | {"nonexistent", "s", "/s1"}
    for cid, name in rows:
        keys |= {cid, cid[:12], cid[:4], cid[:1], name, "/" + name}
    diffs = 0
    for k in sorted(keys):
        b = fd(a.baseline, "inspect", "--type", "container", "-f", "{{.Id}} {{.Name}}", k)
        c = fd(a.candidate, "inspect", "--type", "container", "-f", "{{.Id}} {{.Name}}", k)
        if b != c:
            diffs += 1
            print(f"DIFF {k!r}\n  baseline:  {b}\n  candidate: {c}")
    print(f"{len(rows)} containers after {a.workers}x{a.ops} concurrent ops, {len(keys)} keys, {diffs} differences")
    return 1 if diffs else 0


if __name__ == "__main__":
    sys.exit(main())
