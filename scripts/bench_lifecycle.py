#!/usr/bin/env python3
"""Container lifecycle latency with many stored containers: baseline vs candidate.

What a user pays per CLI command when the store already holds N containers
(stopped containers accumulate on CI hosts and dev machines):

  run_rm      fast-docker run --rm IMG true          (default bridge network)
  run_d       fast-docker run -d --name X IMG sleep  (default bridge network)
  create      fast-docker create IMG true            (generated name)
  create_n    fast-docker create --name X IMG true
  start       fast-docker start X                    (the container from create_n)
  rename      fast-docker rename X Y
  stop        fast-docker stop -t 0 X                (the container from run_d)
  rm          fast-docker rm X
  ps          fast-docker ps
  ps_a        fast-docker ps -a

Each command is timed end to end (process spawn to exit, like a user's
shell). One "cycle" runs every command once with one binary and then removes
what it made, so the store size stays at the fixture size. Cycles alternate
between binaries in random order on the same store.

Fixture: N-R cloned `exited` containers (config/state of a real container
made with the baseline binary, fresh IDs, names fx0.., distinct creation
times) plus R real running containers (`run -d ... sleep`) on the default
bridge. Both binaries must agree on every exit status; `ps`/`ps -a` output
is compared between binaries (CREATED/STATUS columns removed).

Run as root with cgroup v2 at /sys/fs/cgroup, e.g. in a private mount
namespace:
  unshare -m sh -c 'mount --make-rprivate /; umount -l /sys/fs/cgroup;
    mount -t cgroup2 none /sys/fs/cgroup; exec scripts/bench_lifecycle.py ...'
"""

from __future__ import annotations

import argparse
import json
import os
import platform
import random
import re
import secrets
import shutil
import statistics
import subprocess
import sys
import tempfile
import time

OPS = ["run_rm", "run_d", "create", "create_n", "start", "rename", "stop", "rm", "ps", "ps_a"]


def make_fixture(root: str, base: str, tar: str, n: int, running: int, env: dict) -> None:
    run = lambda *a: subprocess.run([base, *a], env=env, check=True, capture_output=True, text=True).stdout.strip()
    run("import", tar, "benchimg:latest")
    tmpl = run("create", "--name", "template", "benchimg", "sleep", "1")
    cdir = os.path.join(root, "containers")
    cfg = json.load(open(os.path.join(cdir, tmpl, "config.json")))
    state = json.load(open(os.path.join(cdir, tmpl, "state.json")))
    run("rm", tmpl)
    state.update(status="exited", exit_code=0)
    t0 = cfg["created"]
    clones = n - running
    for i in range(clones):
        cid = secrets.token_hex(32)
        d = os.path.join(cdir, cid)
        os.makedirs(d)
        c = dict(cfg, id=cid, name=f"fx{i}", created=t0 - (clones - i) * 1_000_000)
        with open(os.path.join(d, "config.json"), "w") as f:
            json.dump(c, f, indent=2)
        with open(os.path.join(d, "state.json"), "w") as f:
            json.dump(state, f)
        open(os.path.join(d, ".lock"), "w").close()
    # Clones bypass the store writers: drop the index so the next lookup rebuilds it.
    shutil.rmtree(os.path.join(cdir, ".idx"), ignore_errors=True)
    if clones:
        run("inspect", "fx0")  # builds the lookup index
    for i in range(running):
        run("run", "-d", "--name", f"live{i}", "benchimg", "sleep", "100000")


def timed(binary: str, args: list[str], env: dict) -> tuple[float, int, str]:
    t = time.perf_counter()
    p = subprocess.run([binary, *args], env=env, stdout=subprocess.PIPE, stderr=subprocess.PIPE, text=True)
    return time.perf_counter() - t, p.returncode, p.stdout


def cycle(binary: str, env: dict, tag: str) -> dict:
    """One pass over every operation; returns {op: (seconds, rc)}."""
    r = {}
    r["run_rm"] = timed(binary, ["run", "--rm", "benchimg", "true"], env)
    r["run_d"] = timed(binary, ["run", "-d", "--name", f"d{tag}", "benchimg", "sleep", "600"], env)
    r["create"] = timed(binary, ["create", "benchimg", "true"], env)
    anon = r["create"][2].strip()
    r["create_n"] = timed(binary, ["create", "--name", f"c{tag}", "benchimg", "true"], env)
    r["start"] = timed(binary, ["start", f"c{tag}"], env)
    r["rename"] = timed(binary, ["rename", f"c{tag}", f"r{tag}"], env)
    r["stop"] = timed(binary, ["stop", "-t", "0", f"d{tag}"], env)
    r["ps"] = timed(binary, ["ps"], env)
    r["ps_a"] = timed(binary, ["ps", "-a"], env)
    r["rm"] = timed(binary, ["rm", f"d{tag}"], env)
    # cleanup (untimed)
    for ref in (anon, f"r{tag}"):
        if ref:
            subprocess.run([binary, "rm", "-f", ref], env=env, capture_output=True)
    return {k: (v[0], v[1]) for k, v in r.items()}


def norm_ps(out: str) -> str:
    # Drop the CREATED and STATUS columns (time-dependent).
    lines = []
    for ln in out.splitlines():
        cols = re.split(r"\s{2,}", ln.strip())
        lines.append("|".join(c for i, c in enumerate(cols) if i not in (3, 4)))
    return "\n".join(lines)


def summary(xs: list[float]) -> dict:
    s = sorted(xs)
    q = lambda p: s[min(len(s) - 1, int(p * len(s)))]
    return {"n": len(s), "median_ms": statistics.median(s) * 1e3, "p10_ms": q(0.10) * 1e3,
            "p90_ms": q(0.90) * 1e3, "min_ms": s[0] * 1e3, "max_ms": s[-1] * 1e3}


def ratio_ci(base: list[float], cand: list[float], rng: random.Random, reps: int = 2000) -> tuple[float, float]:
    rs = []
    for _ in range(reps):
        b = statistics.median(rng.choices(base, k=len(base)))
        c = statistics.median(rng.choices(cand, k=len(cand)))
        rs.append(b / c)
    rs.sort()
    return rs[int(0.025 * reps)], rs[int(0.975 * reps)]


def main() -> int:
    ap = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    ap.add_argument("--baseline", required=True)
    ap.add_argument("--candidate", required=True)
    ap.add_argument("--rootfs-tar", required=True)
    ap.add_argument("--containers", type=int, default=10000, help="stored containers N (including running)")
    ap.add_argument("--running", type=int, default=10, help="real running containers among N")
    ap.add_argument("--cycles", type=int, default=20, help="cycles per binary")
    ap.add_argument("--seed", type=int, default=1)
    ap.add_argument("--output")
    a = ap.parse_args()
    rng = random.Random(a.seed)
    root = tempfile.mkdtemp(prefix="fast-docker-lifecycle-")
    env = dict(os.environ, FAST_DOCKER_ROOT=root)
    bins = {"baseline": a.baseline, "candidate": a.candidate}
    try:
        make_fixture(root, a.baseline, a.rootfs_tar, a.containers, a.running, env)
        # Warm-up and output agreement.
        outs = {}
        for who, b in bins.items():
            cycle(b, env, f"w{who[0]}")
            outs[who] = norm_ps(timed(b, ["ps", "-a"], env)[2])
        if outs["baseline"] != outs["candidate"]:
            raise SystemExit("ps -a output differs between binaries")
        order = ["baseline", "candidate"] * a.cycles
        rng.shuffle(order)
        samples = {w: {op: [] for op in OPS} for w in bins}
        rcs = {w: {op: set() for op in OPS} for w in bins}
        for i, who in enumerate(order):
            r = cycle(bins[who], env, f"{i}")
            for op, (dt, rc) in r.items():
                samples[who][op].append(dt)
                rcs[who][op].add(rc)
        result = {"containers": a.containers, "running": a.running, "cycles": a.cycles,
                  "baseline": a.baseline, "candidate": a.candidate,
                  "host": {"kernel": platform.release(), "cpus": os.cpu_count()}, "ops": {}}
        for op in OPS:
            if rcs["baseline"][op] != rcs["candidate"][op] or rcs["candidate"][op] != {0}:
                raise SystemExit(f"{op}: exit codes differ or fail: {rcs}")
            b, c = summary(samples["baseline"][op]), summary(samples["candidate"][op])
            lo, hi = ratio_ci(samples["baseline"][op], samples["candidate"][op], rng)
            result["ops"][op] = {"baseline": b, "candidate": c, "speedup_median": b["median_ms"] / c["median_ms"],
                                 "speedup_ci95": [lo, hi]}
            print(f"N={a.containers:<6} {op:9} base {b['median_ms']:8.2f}ms (p90 {b['p90_ms']:8.2f})  "
                  f"cand {c['median_ms']:8.2f}ms (p90 {c['p90_ms']:8.2f})  x{b['median_ms'] / c['median_ms']:.2f} "
                  f"CI95 [{lo:.2f}, {hi:.2f}]", flush=True)
        if a.output:
            with open(a.output, "w") as f:
                json.dump(result, f, indent=2)
    finally:
        subprocess.run([a.candidate, "rm", "-f", *subprocess.run([a.candidate, "ps", "-aq", "--filter", "status=running"],
                       env=env, capture_output=True, text=True).stdout.split()], env=env, capture_output=True)
        shutil.rmtree(root, ignore_errors=True)
    return 0


if __name__ == "__main__":
    sys.exit(main())
