#!/usr/bin/env python3
"""Container lookup latency with many containers: baseline vs candidate fast-docker.

Measures the two user-facing ways to address one container among N:

  cli  `fast-docker inspect KEY` (a new process per call, like any CLI use)
  api  `GET /containers/KEY/json` against `fast-docker system service`

for KEY = the container's name, full ID and 12-character short ID, plus a
name that does not exist (reported separately: misses still scan).

Both binaries run against the same isolated FAST_DOCKER_ROOT. Fixture: one real
container made with the baseline binary's `create` (image imported from
--rootfs-tar), then N-1 copies of its config/state with fresh IDs, names
fx0..fxN-2 and distinct creation times. The target ("target") is created
last and is therefore the newest.

Every timed key is first checked for identical output from both binaries
(CLI stdout bytes; API status and body), so no sample is counted for a
binary that answers differently. Runs alternate between binaries.

Example (root, cgroup v2 mounted at /sys/fs/cgroup):
  scripts/bench_lookup.py --baseline /tmp/fast-docker.base --candidate target/release/fast-docker \
      --rootfs-tar /tmp/mini.tar --containers 10000 --output lookup.json
"""

from __future__ import annotations

import argparse
import http.client
import json
import os
import random
import secrets
import shutil
import socket
import statistics
import subprocess
import sys
import tempfile
import time


class UnixHTTP(http.client.HTTPConnection):
    def __init__(self, path: str):
        super().__init__("localhost", timeout=120)
        self.path = path

    def connect(self):
        s = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
        s.settimeout(120)
        s.connect(self.path)
        self.sock = s


def api_get(sock: str, url: str) -> tuple[int, bytes]:
    c = UnixHTTP(sock)
    c.request("GET", url)
    r = c.getresponse()
    body = r.read()
    c.close()
    return r.status, body


def make_fixture(root: str, base: str, tar: str, n: int, env: dict) -> dict:
    run = lambda *a: subprocess.run([base, *a], env=env, check=True, capture_output=True, text=True).stdout.strip()
    run("import", tar, "benchimg:latest")
    tmpl = run("create", "--name", "template", "benchimg", "sleep", "1")
    cdir = os.path.join(root, "containers")
    cfg = json.load(open(os.path.join(cdir, tmpl, "config.json")))
    state = open(os.path.join(cdir, tmpl, "state.json")).read()
    shutil.rmtree(os.path.join(cdir, tmpl))
    names = [f"fx{i}" for i in range(n - 1)] + ["target"]
    t0 = cfg["created"]
    target_id = ""
    for i, name in enumerate(names):
        cid = secrets.token_hex(32)
        d = os.path.join(cdir, cid)
        os.makedirs(d)
        c = dict(cfg, id=cid, name=name, created=t0 - (n - i) * 1_000_000)
        with open(os.path.join(d, "config.json"), "w") as f:
            json.dump(c, f, indent=2)
        with open(os.path.join(d, "state.json"), "w") as f:
            f.write(state)
        open(os.path.join(d, ".lock"), "w").close()
        target_id = cid
    return {"target_id": target_id}


def cli_once(binary: str, key: str, env: dict) -> tuple[float, bytes, int]:
    t = time.perf_counter()
    p = subprocess.run([binary, "inspect", key], env=env, stdout=subprocess.PIPE, stderr=subprocess.PIPE)
    return time.perf_counter() - t, p.stdout + b"\0" + p.stderr, p.returncode


def api_once(sock: str, key: str) -> tuple[float, bytes, int]:
    t = time.perf_counter()
    st, body = api_get(sock, f"/containers/{key}/json")
    return time.perf_counter() - t, body, st


def summary(xs: list[float]) -> dict:
    s = sorted(xs)
    q = lambda p: s[min(len(s) - 1, int(p * len(s)))]
    return {"n": len(s), "median_ms": statistics.median(s) * 1e3, "p10_ms": q(0.10) * 1e3, "p90_ms": q(0.90) * 1e3,
            "min_ms": s[0] * 1e3, "max_ms": s[-1] * 1e3}


def ratio_ci(base: list[float], cand: list[float], rng: random.Random, reps: int = 2000) -> tuple[float, float]:
    rs = []
    for _ in range(reps):
        b = statistics.median(rng.choices(base, k=len(base)))
        c = statistics.median(rng.choices(cand, k=len(cand)))
        rs.append(b / c)
    rs.sort()
    return rs[int(0.025 * reps)], rs[int(0.975 * reps)]


def start_service(binary: str, sock: str, env: dict) -> subprocess.Popen:
    if os.path.exists(sock):
        os.unlink(sock)
    p = subprocess.Popen([binary, "system", "service", "--socket", sock], env=env,
                         stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
    for _ in range(200):
        if os.path.exists(sock):
            try:
                api_get(sock, "/_ping")
                return p
            except OSError:
                pass
        time.sleep(0.05)
    p.kill()
    raise SystemExit(f"{binary} system service did not come up")


def main() -> int:
    ap = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    ap.add_argument("--baseline", required=True)
    ap.add_argument("--candidate", required=True)
    ap.add_argument("--rootfs-tar", required=True, help="tar of a root filesystem to import as the image")
    ap.add_argument("--containers", type=int, default=10000)
    ap.add_argument("--base-runs", type=int, default=30)
    ap.add_argument("--cand-runs", type=int, default=200)
    ap.add_argument("--modes", default="cli,api")
    ap.add_argument("--seed", type=int, default=1)
    ap.add_argument("--output")
    ap.add_argument("--keep-root", action="store_true")
    a = ap.parse_args()
    rng = random.Random(a.seed)
    root = tempfile.mkdtemp(prefix="fast-docker-lookup-")
    env = dict(os.environ, FAST_DOCKER_ROOT=root)
    procs = []
    try:
        fx = make_fixture(root, a.baseline, a.rootfs_tar, a.containers, env)
        tid = fx["target_id"]
        keys = {"name": "target", "full_id": tid, "short_id": tid[:12]}
        miss = {"miss": "no-such-container"}
        # First candidate call on this store builds the name index (one-time).
        t = time.perf_counter()
        subprocess.run([a.candidate, "inspect", "target"], env=env, check=True, capture_output=True)
        migration_ms = (time.perf_counter() - t) * 1e3
        bins = {"baseline": a.baseline, "candidate": a.candidate}
        result = {"containers": a.containers, "baseline": a.baseline, "candidate": a.candidate,
                  "first_candidate_call_ms_including_index_build": migration_ms, "modes": {}}
        socks = {}
        if "api" in a.modes:
            for k, b in bins.items():
                socks[k] = os.path.join(root, f"{k}.sock")
                procs.append(start_service(b, socks[k], env))

        def once(mode: str, who: str, key: str):
            if mode == "cli":
                return cli_once(bins[who], key, env)
            return api_once(socks[who], key)

        if "cli" in a.modes:
            # Process-spawn floor of this harness: no binary can go below it.
            floor = {}
            for label, cmd in (("true", ["true"]), ("candidate --version", [a.candidate, "--version"])):
                ts = []
                for _ in range(a.cand_runs):
                    t = time.perf_counter()
                    subprocess.run(cmd, env=env, stdout=subprocess.PIPE, stderr=subprocess.PIPE)
                    ts.append(time.perf_counter() - t)
                floor[label] = summary(ts)
                print(f"cli floor {label:20} {floor[label]['median_ms']:.3f}ms", flush=True)
            result["cli_floor"] = floor
        for mode in a.modes.split(","):
            out = {}
            for kind, key in {**keys, **miss}.items():
                rb, rc = once(mode, "baseline", key), once(mode, "candidate", key)
                if (rb[1], rb[2]) != (rc[1], rc[2]):
                    raise SystemExit(f"{mode} {kind}: outputs differ\nbaseline: {rb[1][:400]!r}\ncandidate: {rc[1][:400]!r}")
                runs_b = a.base_runs if kind != "miss" else max(5, a.base_runs // 3)
                runs_c = a.cand_runs if kind != "miss" else max(5, a.base_runs // 3)
                order = ["baseline"] * runs_b + ["candidate"] * runs_c
                rng.shuffle(order)
                samples = {"baseline": [], "candidate": []}
                for who in order:
                    dt, body, status = once(mode, who, key)
                    if (body, status) != (rc[1], rc[2]):
                        raise SystemExit(f"{mode} {kind} {who}: output changed during the run")
                    samples[who].append(dt)
                b, c = summary(samples["baseline"]), summary(samples["candidate"])
                lo, hi = ratio_ci(samples["baseline"], samples["candidate"], rng)
                out[kind] = {"key": key, "baseline": b, "candidate": c,
                             "speedup_median": b["median_ms"] / c["median_ms"], "speedup_ci95": [lo, hi]}
                print(f"{mode:3} {kind:8} base {b['median_ms']:8.2f}ms  cand {c['median_ms']:7.3f}ms "
                      f"(p90 {c['p90_ms']:.3f})  x{b['median_ms'] / c['median_ms']:.1f}  CI95 [{lo:.1f}, {hi:.1f}]", flush=True)
            result["modes"][mode] = out
        print(f"first candidate call (builds index for {a.containers} containers): {migration_ms:.1f}ms")
        if a.output:
            with open(a.output, "w") as f:
                json.dump(result, f, indent=2)
    finally:
        for p in procs:
            p.kill()
            p.wait()
        if not a.keep_root:
            shutil.rmtree(root, ignore_errors=True)
    return 0


if __name__ == "__main__":
    sys.exit(main())
