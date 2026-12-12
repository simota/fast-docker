#!/usr/bin/env python3
"""Listing running containers among many stopped ones: baseline vs candidate fast-docker.

Store: N containers, R of them running on one user network (half started by
each binary), the rest exited. Measures the three paths that only need the
running containers:

  cli  `fast-docker ps` (a new process per call)
  api  `GET /containers/json` against `fast-docker system service`
  dns  an A query for a running peer's name, sent to 127.0.0.11 from inside a
       running container (each binary's DNS server runs in the containers
       that binary started)

Every key is first checked for identical output from both binaries (ps and
API rows minus the clock-dependent RunningFor/Status; the DNS answer bytes),
so no sample is counted for a binary that answers differently. Runs are
shuffled between binaries.

Example (root, cgroup v2, ROOT_PARENT on a filesystem that supports overlay):
  scripts/bench_live.py --baseline OLD --candidate NEW --image alpine \
      --root-parent /var/lib/fast-docker --containers 10000 --running 10 --output live.json
"""

from __future__ import annotations

import argparse
import json
import os
import random
import secrets
import shutil
import subprocess
import sys
import tempfile
import time

sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))
from bench_lookup import api_get, ratio_ci, start_service, summary  # noqa: E402

NET = "benchnet"

DNS_CLIENT = r"""
import socket, struct, sys, time
name = sys.argv[1]
q = struct.pack(">HHHHHH", 0x4242, 0x0100, 1, 0, 0, 0)
for label in name.split("."):
    q += bytes([len(label)]) + label.encode()
q += b"\0" + struct.pack(">HH", 1, 1)
s = socket.socket(socket.AF_INET, socket.SOCK_DGRAM)
s.settimeout(30)
for line in sys.stdin:
    t = time.perf_counter()
    s.sendto(q, ("127.0.0.11", 53))
    a = s.recv(4096)
    dt = time.perf_counter() - t
    sys.stdout.write(f"{dt!r} {a.hex()}\n")
    sys.stdout.flush()
"""


def run(binary: str, env: dict, *args: str) -> str:
    return subprocess.run([binary, *args], env=env, check=True, capture_output=True, text=True).stdout.strip()


def make_fixture(root: str, base: str, cand: str, image: str, n: int, r: int, env: dict) -> dict:
    run(base, env, "pull", "-q", image)
    run(base, env, "network", "create", NET)
    started = {"baseline": [], "candidate": []}
    for i in range(r // 2):
        started["baseline"].append(run(base, env, "run", "-d", "--network", NET, "--name", f"rb{i}", image, "sleep", "86400"))
    tmpl = run(base, env, "create", "--name", "template", image, "true")
    cdir = os.path.join(root, "containers")
    cfg = json.load(open(os.path.join(cdir, tmpl, "config.json")))
    run(base, env, "rm", tmpl)
    t0 = cfg["created"]
    for i in range(n - r):
        cid = secrets.token_hex(32)
        d = os.path.join(cdir, cid)
        os.makedirs(d)
        created = t0 - (n - i) * 1_000_000_000
        with open(os.path.join(d, "config.json"), "w") as f:
            json.dump(dict(cfg, id=cid, name=f"fx{i}", created=created), f, indent=2)
        with open(os.path.join(d, "state.json"), "w") as f:
            json.dump({"status": "exited", "exit_code": 0, "started_at": created, "finished_at": created + 1_000_000_000}, f)
        open(os.path.join(d, ".lock"), "w").close()
    t = time.perf_counter()
    run(cand, env, "ps")
    first_ps_ms = (time.perf_counter() - t) * 1e3
    for i in range(r - r // 2):
        started["candidate"].append(run(cand, env, "run", "-d", "--network", NET, "--name", f"rc{i}", image, "sleep", "86400"))
    return {"started": started, "first_candidate_ps_ms_including_index_build": first_ps_ms}


def ps_rows(binary: str, env: dict) -> bytes:
    out = run(binary, env, "ps", "--no-trunc", "--format", "{{json .}}")
    rows = [json.loads(line) for line in out.splitlines()]
    for row in rows:
        assert row.pop("Status").startswith("Up "), row
        row.pop("RunningFor")
    return json.dumps(rows, sort_keys=True).encode()


def api_rows(body: bytes) -> bytes:
    rows = json.loads(body)
    for row in rows:
        assert row.pop("Status").startswith("Up "), row
    return json.dumps(rows, sort_keys=True).encode()


class DnsClient:
    def __init__(self, pid: int, name: str):
        self.p = subprocess.Popen(["nsenter", f"--net=/proc/{pid}/ns/net", sys.executable, "-c", DNS_CLIENT, name],
                                  stdin=subprocess.PIPE, stdout=subprocess.PIPE, text=True)

    def query(self) -> tuple[float, bytes, int]:
        self.p.stdin.write("q\n")
        self.p.stdin.flush()
        dt, answer = self.p.stdout.readline().split()
        return float(dt), bytes.fromhex(answer), 0

    def close(self):
        self.p.kill()
        self.p.wait()


def main() -> int:
    ap = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    ap.add_argument("--baseline", required=True)
    ap.add_argument("--candidate", required=True)
    ap.add_argument("--image", default="alpine", help="image with a `sleep` binary, pulled by the baseline")
    ap.add_argument("--root-parent", required=True, help="directory for the isolated FAST_DOCKER_ROOT (overlay-capable)")
    ap.add_argument("--containers", type=int, default=10000)
    ap.add_argument("--running", type=int, default=10)
    ap.add_argument("--base-runs", type=int, default=30)
    ap.add_argument("--cand-runs", type=int, default=200)
    ap.add_argument("--modes", default="cli,api,dns")
    ap.add_argument("--seed", type=int, default=1)
    ap.add_argument("--output")
    ap.add_argument("--keep-root", action="store_true")
    a = ap.parse_args()
    if a.running < 2:
        raise SystemExit("--running must be at least 2 (one container per binary)")
    rng = random.Random(a.seed)
    root = tempfile.mkdtemp(prefix="fast-docker-live-", dir=a.root_parent)
    env = dict(os.environ, FAST_DOCKER_ROOT=root)
    bins = {"baseline": a.baseline, "candidate": a.candidate}
    procs, dns = [], {}
    fx = {"started": {"baseline": [], "candidate": []}}
    try:
        fx = make_fixture(root, a.baseline, a.candidate, a.image, a.containers, a.running, env)
        result = {"containers": a.containers, "running": a.running, "baseline": a.baseline, "candidate": a.candidate,
                  "first_candidate_ps_ms_including_index_build": fx["first_candidate_ps_ms_including_index_build"],
                  "modes": {}}
        modes = a.modes.split(",")
        socks = {}
        if "api" in modes:
            for k, b in bins.items():
                socks[k] = os.path.join(root, f"{k}.sock")
                procs.append(start_service(b, socks[k], env))
        if "dns" in modes:
            peer = "rb0"
            for who, ids in fx["started"].items():
                pid = int(run(bins[who], env, "inspect", "-f", "{{.State.Pid}}", ids[-1]))
                dns[who] = DnsClient(pid, peer)
        if "cli" in modes:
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

        def once(mode: str, who: str) -> tuple[float, bytes, int]:
            if mode == "cli":
                t = time.perf_counter()
                p = subprocess.run([bins[who], "ps"], env=env, stdout=subprocess.PIPE, stderr=subprocess.PIPE)
                return time.perf_counter() - t, b"", p.returncode
            if mode == "api":
                t = time.perf_counter()
                st, body = api_get(socks[who], "/containers/json")
                return time.perf_counter() - t, api_rows(body) if st == 200 else body, st
            return dns[who].query()

        def check(mode: str, who: str) -> tuple[bytes, int]:
            if mode == "cli":
                return ps_rows(bins[who], env), 0
            _, body, st = once(mode, who)
            return body, st

        for mode in modes:
            want = check(mode, "baseline")
            if mode == "cli":
                rows = json.loads(want[0])
                if sorted(r["Names"] for r in rows) != sorted([f"rb{i}" for i in range(a.running // 2)] + [f"rc{i}" for i in range(a.running - a.running // 2)]):
                    raise SystemExit(f"baseline ps does not list exactly the running containers: {rows}")
            got = check(mode, "candidate")
            if got != want:
                raise SystemExit(f"{mode}: outputs differ\nbaseline: {want[0][:400]!r}\ncandidate: {got[0][:400]!r}")
            order = ["baseline"] * a.base_runs + ["candidate"] * a.cand_runs
            rng.shuffle(order)
            samples = {"baseline": [], "candidate": []}
            for who in order:
                dt, body, status = once(mode, who)
                if status != want[1] or (mode != "cli" and body != want[0]):
                    raise SystemExit(f"{mode} {who}: output changed during the run")
                samples[who].append(dt)
            for who in bins:
                if check(mode, who) != want:
                    raise SystemExit(f"{mode} {who}: output changed during the run")
            b, c = summary(samples["baseline"]), summary(samples["candidate"])
            lo, hi = ratio_ci(samples["baseline"], samples["candidate"], rng)
            result["modes"][mode] = {"baseline": b, "candidate": c, "speedup_median": b["median_ms"] / c["median_ms"],
                                     "speedup_ci95": [lo, hi]}
            print(f"{mode:3} base {b['median_ms']:8.2f}ms  cand {c['median_ms']:7.3f}ms (p90 {c['p90_ms']:.3f})  "
                  f"x{b['median_ms'] / c['median_ms']:.1f}  CI95 [{lo:.1f}, {hi:.1f}]", flush=True)
        print(f"first candidate ps (builds live index for {a.containers} containers): "
              f"{result['first_candidate_ps_ms_including_index_build']:.1f}ms")
        if a.output:
            with open(a.output, "w") as f:
                json.dump(result, f, indent=2)
    finally:
        for c in dns.values():
            c.close()
        for p in procs:
            p.kill()
            p.wait()
        for who, ids in fx["started"].items():
            for cid in ids:
                subprocess.run([bins[who], "rm", "-f", cid], env=env, capture_output=True)
        if not a.keep_root:
            subprocess.run([a.baseline, "network", "rm", NET], env=env, capture_output=True)
            shutil.rmtree(root, ignore_errors=True)
    return 0


if __name__ == "__main__":
    sys.exit(main())
