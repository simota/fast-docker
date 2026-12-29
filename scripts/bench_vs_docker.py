#!/usr/bin/env python3
"""End-to-end latency and engine memory: Docker Engine vs fast-docker.

scripts/bench_vs_docker.sh runs this in a disposable privileged container that
holds a private dockerd and fast-docker on the same kernel, CPUs and
filesystem, so no container or image of the host's engine is touched.

Each command is timed from process spawn to exit through the CLI of its engine
(docker CLI + dockerd, or fast-docker without a daemon). Every round runs each
operation once per engine in random engine order, after a sync. Setup and
cleanup are not timed. A command that fails or prints the wrong result aborts
the benchmark. Speedup is docker median / fast-docker median, with a bootstrap
95% interval. Memory is the PSS of the engine's processes, without the
processes inside the containers.
"""

import argparse
import json
import os
import platform
import random
import subprocess
import sys
import tarfile
import time
from concurrent.futures import ThreadPoolExecutor
from pathlib import Path

from bench_lifecycle import ratio_ci, summary

WORK = Path("/bench")
DOCKERD_LOG = WORK / "dockerd.log"
IMAGE = "alpine:3.20"
MIB = 1 << 20
LOG_LINES = 200_000
PARALLEL = 8
DOCKER_PROCESSES = {"dockerd", "containerd", "containerd-shim-runc-v2", "docker-proxy"}
DOCKERFILE = f"""FROM {IMAGE}
RUN echo a > /a
RUN echo b > /b
COPY payload /payload
RUN cat /payload > /copy
CMD ["cat", "/a"]
"""
COMPOSE = f"""services:
  web: {{image: "{IMAGE}", command: sleep 1000, depends_on: [db]}}
  db: {{image: "{IMAGE}", command: sleep 1000, volumes: ["data:/data"]}}
volumes: {{data: {{}}}}
"""


class Engine:
    def __init__(self, name, binary):
        self.name, self.binary = name, binary
        self.dir = WORK / name
        self.dir.mkdir()
        self.image_tar = self.dir / "saved.tar"
        self.copied = self.dir / "copied"
        self.project = self.dir / "project"
        self.project.mkdir()
        (self.project / "compose.yaml").write_text(COMPOSE)

    def run(self, *args):
        p = subprocess.run([self.binary, *args], capture_output=True, text=True, stdin=subprocess.DEVNULL)
        if p.returncode:
            raise SystemExit(f"{self.name} {' '.join(args)}: exit {p.returncode}\n{p.stderr}")
        return p.stdout

    def compose(self, *args):
        return self.run("compose", "-f", str(self.project / "compose.yaml"), *args)

    def owns(self, exe):
        if self.name == "docker":
            return os.path.basename(exe) in DOCKER_PROCESSES
        return exe == self.binary

    def pss_kib(self):
        total = 0
        for proc in Path("/proc").glob("[0-9]*"):
            try:
                if self.owns(os.readlink(proc / "exe")):
                    rollup = (proc / "smaps_rollup").read_text()
                    total += next(int(line.split()[1]) for line in rollup.splitlines() if line.startswith("Pss:"))
            except (FileNotFoundError, ProcessLookupError):
                continue
        return total


def expect(actual, wanted, what):
    if actual != wanted:
        raise SystemExit(f"{what}: expected {wanted!r}, got {actual!r}")


def timed(action):
    os.sync()
    start = time.perf_counter()
    out = action()
    return time.perf_counter() - start, out


def bench_run_rm(e):
    seconds, out = timed(lambda: e.run("run", "--rm", IMAGE, "echo", "ok"))
    expect(out, "ok\n", "run --rm")
    return seconds


def bench_run_parallel(e):
    def burst():
        with ThreadPoolExecutor(PARALLEL) as pool:
            return list(pool.map(lambda _: e.run("run", "--rm", IMAGE, "echo", "ok"), range(PARALLEL)))
    seconds, out = timed(burst)
    expect(out, ["ok\n"] * PARALLEL, "parallel run --rm")
    return seconds


def bench_run_detached(e):
    seconds, _ = timed(lambda: e.run("run", "-d", "--name", "fresh", IMAGE, "sleep", "1000"))
    expect(e.run("inspect", "-f", "{{.State.Running}}", "fresh"), "true\n", "run -d")
    e.run("rm", "-f", "fresh")
    return seconds


def bench_stop(e):
    e.run("run", "-d", "--name", "victim", IMAGE, "sleep", "1000")
    seconds, _ = timed(lambda: e.run("stop", "-t", "0", "victim"))
    expect(e.run("inspect", "-f", "{{.State.Running}}", "victim"), "false\n", "stop")
    e.run("rm", "victim")
    return seconds


def bench_rm_force(e):
    e.run("run", "-d", "--name", "victim", IMAGE, "sleep", "1000")
    seconds, _ = timed(lambda: e.run("rm", "-f", "victim"))
    expect(e.run("ps", "-aq", "--filter", "name=victim"), "", "rm -f")
    return seconds


def bench_exec(e):
    seconds, out = timed(lambda: e.run("exec", "idle", "echo", "ok"))
    expect(out, "ok\n", "exec")
    return seconds


def bench_ps(e):
    seconds, out = timed(lambda: e.run("ps", "--format", "{{.Names}}"))
    expect(out, "idle\n", "ps")
    return seconds


def bench_inspect(e):
    seconds, out = timed(lambda: e.run("inspect", "idle"))
    expect(json.loads(out)[0]["Name"], "/idle", "inspect")
    return seconds


def bench_logs(e):
    seconds, out = timed(lambda: e.run("logs", "logger"))
    expect(out.count("\n"), LOG_LINES, "logs")
    return seconds


def bench_cp_in(e):
    seconds, _ = timed(lambda: e.run("cp", str(WORK / "blob"), "idle:/received"))
    expect(e.run("exec", "idle", "cmp", "/received", "/blob"), "", "cp in")
    e.run("exec", "idle", "rm", "/received")
    return seconds


def bench_cp_out(e):
    seconds, _ = timed(lambda: e.run("cp", "idle:/blob", str(e.copied)))
    subprocess.run(["cmp", e.copied, WORK / "blob"], check=True)
    e.copied.unlink()
    return seconds


def build(e, *options):
    seconds, _ = timed(lambda: e.run("build", "-q", *options, "-t", "built", str(WORK / "context")))
    expect(e.run("run", "--rm", "built"), "a\n", "build")
    return seconds


def bench_build(e):
    return build(e, "--no-cache")


def bench_build_cached(e):
    e.run("build", "-q", "-t", "built", str(WORK / "context"))
    return build(e)


def bench_save(e):
    seconds, _ = timed(lambda: e.run("save", "-o", str(e.image_tar), "big"))
    with tarfile.open(e.image_tar) as tar:
        expect("manifest.json" in tar.getnames(), True, "save")
    e.image_tar.unlink()
    return seconds


def bench_load(e):
    e.run("rmi", "-f", "big")
    seconds, _ = timed(lambda: e.run("load", "-q", "-i", str(WORK / "big.tar")))
    e.run("image", "inspect", "big")
    return seconds


def bench_compose_up(e):
    seconds, _ = timed(lambda: e.compose("up", "-d"))
    expect(len(e.compose("ps", "-q").split()), 2, "compose up")
    e.compose("down", "-v", "-t", "0")
    return seconds


def bench_compose_down(e):
    e.compose("up", "-d")
    seconds, _ = timed(lambda: e.compose("down", "-v", "-t", "0"))
    expect(e.compose("ps", "-aq"), "", "compose down")
    return seconds


OPERATIONS = {
    "run --rm": bench_run_rm,
    f"run --rm, {PARALLEL} in parallel": bench_run_parallel,
    "run -d": bench_run_detached,
    "stop -t 0": bench_stop,
    "rm -f": bench_rm_force,
    "exec": bench_exec,
    "ps": bench_ps,
    "inspect": bench_inspect,
    f"logs, {LOG_LINES} lines": bench_logs,
    "cp in, 64 MiB": bench_cp_in,
    "cp out, 64 MiB": bench_cp_out,
    "build --no-cache": bench_build,
    "build, cached": bench_build_cached,
    "save, 64 MiB": bench_save,
    "load, 64 MiB": bench_load,
    "compose up -d": bench_compose_up,
    "compose down": bench_compose_down,
}


def delegate_cgroup_controllers():
    root = Path("/sys/fs/cgroup")
    (root / "init").mkdir(exist_ok=True)
    for pid in (root / "cgroup.procs").read_text().split():
        (root / "init/cgroup.procs").write_text(pid)
    controllers = (root / "cgroup.controllers").read_text().split()
    (root / "cgroup.subtree_control").write_text(" ".join(f"+{c}" for c in controllers))


def start_dockerd():
    dockerd = subprocess.Popen(
        ["dockerd", "--bip", "10.201.0.1/24", "--default-address-pool", "base=10.202.0.0/16,size=24"],
        stdout=DOCKERD_LOG.open("w"), stderr=subprocess.STDOUT)
    deadline = time.monotonic() + 60
    while subprocess.run(["docker", "info"], capture_output=True).returncode:
        if dockerd.poll() is not None or time.monotonic() > deadline:
            raise SystemExit(f"dockerd did not start:\n{DOCKERD_LOG.read_text()}")
        time.sleep(0.2)
    return dockerd


def prepare(docker, fast):
    blob = os.urandom(64 * MIB)
    (WORK / "blob").write_bytes(blob)
    context = WORK / "context"
    context.mkdir()
    (context / "Dockerfile").write_text(DOCKERFILE)
    (context / "payload").write_bytes(blob[:MIB])
    with tarfile.open(WORK / "rootfs.tar", "w") as tar:
        tar.add(WORK / "blob", "blob")
    fast.run("pull", "-q", IMAGE)
    fast.run("save", "-o", str(WORK / "alpine.tar"), IMAGE)
    docker.run("load", "-i", str(WORK / "alpine.tar"))
    fast.run("import", str(WORK / "rootfs.tar"), "big")
    fast.run("save", "-o", str(WORK / "big.tar"), "big")
    docker.run("load", "-i", str(WORK / "big.tar"))
    for e in (docker, fast):
        e.run("run", "-d", "--name", "idle", IMAGE, "sleep", "100000")
        e.run("cp", str(WORK / "blob"), "idle:/blob")
        e.run("run", "--name", "logger", IMAGE, "sh", "-c", f"yes 0123456789abcdef0123456789abcdef | head -n {LOG_LINES}")


def measure_latency(engines, names, rounds, rng):
    samples = {name: {e.name: [] for e in engines} for name in names}
    for round_no in range(rounds + 1):
        for name in names:
            for e in rng.sample(engines, len(engines)):
                seconds = OPERATIONS[name](e)
                if round_no:
                    samples[name][e.name].append(seconds)
        print(f"round {round_no}/{rounds}" + ("" if round_no else " (warm-up, discarded)"), file=sys.stderr, flush=True)
    return samples


def measure_memory(engines, containers):
    result = {}
    for e in engines:
        e.run("rm", "-f", "idle", "logger")
        idle = e.pss_kib()
        names = [f"mem{i}" for i in range(containers)]
        for name in names:
            e.run("run", "-d", "--name", name, IMAGE, "sleep", "1000")
        time.sleep(2)
        result[e.name] = {"idle_kib": idle, "loaded_kib": e.pss_kib()}
        e.run("rm", "-f", *names)
    return result


def report(result):
    lines = [
        f"Docker {result['docker_version']}, {result['fast_docker_version']}; "
        f"Linux {result['kernel']} {result['arch']}, {result['cpus']} CPUs; {result['rounds']} rounds",
        "",
        "| Operation | Docker median (p90) | fast-docker median (p90) | Speedup (95% CI) |",
        "|---|---:|---:|---:|",
    ]
    for name, op in result["operations"].items():
        d, f = op["docker"], op["fast-docker"]
        low, high = op["speedup_ci95"]
        lines.append(f"| `{name}` | {d['median_ms']:.1f} ms ({d['p90_ms']:.1f}) | {f['median_ms']:.1f} ms ({f['p90_ms']:.1f}) "
                     f"| {op['speedup']:.2f}x ({low:.2f}–{high:.2f}) |")
    d, f = result["memory"]["docker"], result["memory"]["fast-docker"]
    lines += ["", "| Engine memory (PSS) | Docker | fast-docker |", "|---|---:|---:|"]
    for label, key in (("No containers", "idle_kib"), (f"{result['memory_containers']} running containers", "loaded_kib")):
        lines.append(f"| {label} | {d[key] / 1024:.1f} MiB | {f[key] / 1024:.1f} MiB |")
    return "\n".join(lines)


def main():
    ap = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    ap.add_argument("--rounds", type=int, default=10, help="measured rounds after one discarded warm-up (default 10)")
    ap.add_argument("--memory-containers", type=int, default=20, help="running containers for the memory figure (default 20)")
    ap.add_argument("--only", action="append", choices=OPERATIONS, metavar="OPERATION",
                    help=f"measure only this operation; repeatable: {'; '.join(OPERATIONS)}")
    ap.add_argument("--seed", type=int, default=1, help="seed of the engine order and the bootstrap")
    ap.add_argument("--output", help="also write every sample and the summary as JSON")
    a = ap.parse_args()
    if a.rounds < 1 or a.memory_containers < 1:
        ap.error("--rounds and --memory-containers must be at least 1")
    if not WORK.is_dir():
        ap.error(f"{WORK} does not exist; run scripts/bench_vs_docker.sh")

    rng = random.Random(a.seed)
    names = a.only or list(OPERATIONS)
    docker, fast = engines = [Engine("docker", "/usr/local/bin/docker"),
                              Engine("fast-docker", os.path.abspath("target/release/fast-docker"))]
    delegate_cgroup_controllers()
    dockerd = start_dockerd()
    try:
        prepare(docker, fast)
        samples = measure_latency(engines, names, a.rounds, rng)
        memory = measure_memory(engines, a.memory_containers)
        result = {
            "docker_version": docker.run("version", "-f", "{{.Server.Version}}").strip(),
            "fast_docker_version": fast.run("--version").strip(),
            "kernel": platform.release(), "arch": platform.machine(), "cpus": os.cpu_count(),
            "rounds": a.rounds, "seed": a.seed,
            "operations": {}, "memory_containers": a.memory_containers, "memory": memory,
        }
        for name in names:
            d, f = samples[name]["docker"], samples[name]["fast-docker"]
            result["operations"][name] = {
                "docker": summary(d), "fast-docker": summary(f),
                "speedup": summary(d)["median_ms"] / summary(f)["median_ms"],
                "speedup_ci95": ratio_ci(d, f, rng),
                "samples_s": samples[name],
            }
        print(report(result))
        if a.output:
            Path(a.output).write_text(json.dumps(result, indent=2) + "\n")
    finally:
        for e in engines:
            subprocess.run([e.binary, "rm", "-f", *e.run("ps", "-aq").split()], capture_output=True)
        dockerd.terminate()
        dockerd.wait()


if __name__ == "__main__":
    main()
