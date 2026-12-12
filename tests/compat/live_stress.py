#!/usr/bin/env python3
"""Concurrent container lifecycles vs. the live index (containers/.idx/r).

Runs WORKERS threads that drive the candidate fast-docker through run -d, stop,
start, kill, rm -f and run --rm on short-lived containers, next to FLAPPING
containers with --restart always that cycle through running and restarting,
while a checker takes each container's lock (the stable lock every current state writer
holds) and requires: state.json status running/restarting => .idx/r/<id>.
After the workload stops, `ps` from the candidate (live index) and the
baseline (scans every container) must list the same containers.

  tests/compat/live_stress.py --baseline OLD_FAST_DOCKER --candidate NEW_FAST_DOCKER \
      --root-parent /var/lib/fast-docker [--image alpine] [--seconds 60]

Root, cgroup v2; --root-parent must support overlay mounts.
"""
import argparse
import fcntl
import json
import os
import random
import shutil
import subprocess
import sys
import tempfile
import threading
import time


def main() -> int:
    ap = argparse.ArgumentParser()
    ap.add_argument("--baseline", required=True)
    ap.add_argument("--candidate", required=True)
    ap.add_argument("--root-parent", required=True)
    ap.add_argument("--image", default="alpine")
    ap.add_argument("--seconds", type=float, default=60)
    ap.add_argument("--workers", type=int, default=6)
    ap.add_argument("--flapping", type=int, default=4)
    ap.add_argument("--seed", type=int, default=1)
    a = ap.parse_args()
    root = tempfile.mkdtemp(prefix="fast-docker-live-stress-", dir=a.root_parent)
    env = dict(os.environ, FAST_DOCKER_ROOT=root)
    cdir = os.path.join(root, "containers")
    F = a.candidate

    def fd(*args, binary=F):
        return subprocess.run([binary, *args], env=env, capture_output=True, text=True)

    stop = threading.Event()
    stats = {"checks": 0, "live_seen": 0, "violations": [], "ops": 0}
    try:
        if fd("pull", "-q", a.image).returncode != 0:
            raise SystemExit("pull failed")
        for i in range(a.flapping):
            fd("run", "-d", "--restart", "always", "--name", f"flap{i}", a.image, "sh", "-c", f"sleep 0.{i + 1}; exit 1")

        def worker(k: int):
            rng = random.Random(a.seed * 1000 + k)
            mine: list[str] = []
            while not stop.is_set():
                r = rng.random()
                if r < 0.3 or not mine:
                    p = fd("run", "-d", a.image, "sleep", str(rng.choice([0, 0.2, 1, 3, 30])))
                    if p.returncode == 0:
                        mine.append(p.stdout.strip())
                elif r < 0.4:
                    fd("run", "--rm", a.image, "true")
                else:
                    c = rng.choice(mine)
                    act = rng.choice(["stop", "start", "kill", "rm", "restart"])
                    if act == "stop":
                        fd("stop", "-t", "0", c)
                    elif act == "rm":
                        fd("rm", "-f", c)
                        mine.remove(c)
                    else:
                        fd(act, c)
                stats["ops"] += 1

        def checker():
            while not stop.is_set():
                try:
                    ids = [d for d in os.listdir(cdir) if len(d) == 64]
                except FileNotFoundError:
                    ids = []
                for cid in ids:
                    try:
                        lk = os.open(os.path.join(cdir, ".locks", cid), os.O_RDONLY)
                    except FileNotFoundError:
                        continue
                    try:
                        fcntl.flock(lk, fcntl.LOCK_EX)
                        try:
                            st = json.load(open(os.path.join(cdir, cid, "state.json")))
                        except (FileNotFoundError, json.JSONDecodeError):
                            continue
                        stats["checks"] += 1
                        if st.get("status") in ("running", "restarting"):
                            stats["live_seen"] += 1
                            if not os.path.exists(os.path.join(cdir, ".idx", "r", cid)):
                                stats["violations"].append((cid, st.get("status")))
                    finally:
                        os.close(lk)

        fd("ps")
        threads = [threading.Thread(target=worker, args=(k,)) for k in range(a.workers)] + [threading.Thread(target=checker)]
        for t in threads:
            t.start()
        time.sleep(a.seconds)
        stop.set()
        for t in threads:
            t.join()
        for i in range(a.flapping):
            fd("stop", "-t", "0", f"flap{i}")
        time.sleep(1)

        def ps(binary):
            return sorted(fd("ps", "--no-trunc", "--format", "{{.ID}} {{.State}}", binary=binary).stdout.split("\n"))

        for _ in range(20):
            base, cand, again = ps(a.baseline), ps(a.candidate), ps(a.baseline)
            if base == again:
                break
        else:
            raise SystemExit("store never held still for one baseline/candidate/baseline ps sequence")
        print(f"ops={stats['ops']} checks={stats['checks']} live_seen={stats['live_seen']} "
              f"violations={len(stats['violations'])} ps_rows={len([x for x in cand if x])}")
        ok = True
        if stats["violations"]:
            print("violations:", stats["violations"][:10])
            ok = False
        if base != cand:
            print(f"ps differs\nbaseline: {base}\ncandidate: {cand}")
            ok = False
        if stats["live_seen"] == 0:
            print("no running/restarting state was observed: the check did not exercise the invariant")
            ok = False
        return 0 if ok else 1
    finally:
        stop.set()
        ids = fd("ps", "-aq").stdout.split()
        if ids:
            fd("rm", "-f", *ids)
        shutil.rmtree(root, ignore_errors=True)


if __name__ == "__main__":
    sys.exit(main())
