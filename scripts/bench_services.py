#!/usr/bin/env python3
"""Compare the real GET /services path using identical, isolated Swarm stores.

Both arguments must be test executables built with identical settings, normally
``cargo test --release --locked --no-run``. This reuses the existing ignored
``api::log_benchmark::serve_logs_benchmark`` test: its production HTTP router
serves all API routes, not only logs. Anonymous Unix socket pairs avoid a
privileged/rootless startup, listener binding and network dependencies.

Example:
  python3 scripts/bench_services.py --baseline before-test --candidate after-test \
      --output services.json --tmpdir /path/to/writable/scratch

Measurements cover warmed HTTP requests, not main/CLI startup, Docker workload
execution, cold physical I/O or distributed Swarm correctness. API response
bytes are checked against an independent fixture oracle on every request.
Throughput includes client verification; individual request latencies stop
before verification. ABBA blocks alternate order on successive rounds.
"""

from __future__ import annotations

import argparse
from concurrent.futures import ThreadPoolExecutor
from contextlib import ExitStack, contextmanager
import ctypes
from dataclasses import dataclass
import hashlib
import json
import math
import os
from pathlib import Path
import platform
import random
import shutil
import socket
import statistics
import subprocess
import sys
import tempfile
import threading
import time
from typing import Any
from urllib.parse import urlencode


SCHEMA_VERSION = 2
FIXTURE_VERSION = 1
TEST_NAME = "api::log_benchmark::serve_logs_benchmark"
EXECUTABLE_COPY_METHOD = "64 KiB read/write copy, flush, fsync, SHA-256 check, chmod 0700; common basename and distinct live file per server (within each round)"
SIZES = {"small": (1, 0, 0), "normal": (20, 1000, 10), "large": (100, 10000, 100)}
NOT_MANAGER = ('This node is not a swarm manager. Use "docker swarm init" or '
               '"docker swarm join" to connect this node to swarm and try again.')
WORKER = ("This node is not a swarm manager. Worker nodes can't be used to view or modify cluster state. "
          "Please run this command on a manager node or promote the current node to a manager.")
LOCKED = ('Swarm is encrypted and needs to be unlocked before it can be used. '
          'Please use "docker swarm unlock" to unlock it.')
NO_LEADER = ("rpc error: code = Unknown desc = The swarm does not have a leader. "
             "It's possible that too few managers are online. Make sure more than half of the managers are online.")


def process_cpu_clock(pid: int) -> tuple[float, float] | None:
    """Read the server's POSIX process CPU clock, including its worker threads.

    libc is used through the standard-library ctypes interface because Python
    exposes clock_gettime but not clock_getcpuclockid. Unsupported hosts fall
    back to /proc/stat and explicitly retain its coarse tick resolution.
    """
    try:
        library = ctypes.CDLL(None)
        get_clock = library.clock_getcpuclockid
        get_clock.argtypes = [ctypes.c_int, ctypes.POINTER(ctypes.c_int)]
        get_clock.restype = ctypes.c_int
        clock_id = ctypes.c_int()
        if get_clock(pid, ctypes.byref(clock_id)) != 0:
            return None
        return time.clock_gettime_ns(clock_id.value) / 1e9, time.clock_getres(clock_id.value)
    except (AttributeError, OSError, ValueError):
        return None


def wire_json(value: Any) -> bytes:
    return (json.dumps(value, ensure_ascii=False, sort_keys=True, separators=(",", ":")) + "\n").encode()


def write_json(path: Path, value: Any) -> None:
    path.parent.mkdir(parents=True, exist_ok=True)
    path.write_bytes(wire_json(value))


def sha_file(path: Path) -> str:
    digest = hashlib.sha256()
    with path.open("rb") as stream:
        for block in iter(lambda: stream.read(1024 * 1024), b""):
            digest.update(block)
    return digest.hexdigest()


def optional_text(path: str) -> str | None:
    try:
        return Path(path).read_text().strip()
    except OSError:
        return None


def host_info() -> dict[str, Any]:
    return {
        "platform": platform.platform(), "machine": platform.machine(),
        "python": sys.version, "logical_cpus": os.cpu_count(),
        "affinity": sorted(os.sched_getaffinity(0)) if hasattr(os, "sched_getaffinity") else None,
        "cpu_max": optional_text("/sys/fs/cgroup/cpu.max"),
        "memory_max": optional_text("/sys/fs/cgroup/memory.max"),
        "cpu_model": next((line.split(":", 1)[1].strip() for line in
                           (optional_text("/proc/cpuinfo") or "").splitlines()
                           if line.startswith("model name")), None),
        "clock_resolution_seconds": time.get_clock_info("perf_counter").resolution,
    }


def proc_metrics(pid: int) -> dict[str, Any]:
    result: dict[str, Any] = {}
    try:
        fields = (Path("/proc") / str(pid) / "stat").read_text().rsplit(")", 1)[1].split()
        ticks = os.sysconf("SC_CLK_TCK")
        result["cpu_seconds"] = (int(fields[11]) + int(fields[12])) / ticks
        result["minflt"] = int(fields[7])
        result["majflt"] = int(fields[9])
        result["cpu_tick_seconds"] = 1 / ticks
        result["cpu_resolution_seconds"] = 1 / ticks
        result["cpu_source"] = "/proc/stat utime+stime"
    except (OSError, ValueError, IndexError):
        result["cpu_unavailable"] = True
    precise_cpu = process_cpu_clock(pid)
    if precise_cpu is not None:
        result["cpu_seconds"], result["cpu_resolution_seconds"] = precise_cpu
        result["cpu_source"] = "POSIX process CPU clock"
        result.pop("cpu_unavailable", None)
    for filename, wanted in (("status", {"VmRSS", "VmHWM", "Threads"}),
                             ("io", {"rchar", "wchar", "syscr", "syscw", "read_bytes", "write_bytes"})):
        try:
            lines = (Path("/proc") / str(pid) / filename).read_text().splitlines()
        except OSError:
            result[filename + "_unavailable"] = True
            continue
        for line in lines:
            key, _, value = line.partition(":")
            if key in wanted:
                result[key + "_bytes" if key in {"VmRSS", "VmHWM"} else key] = (
                    int(value.split()[0]) * (1024 if key in {"VmRSS", "VmHWM"} else 1)
                )
    return result


@dataclass
class Fixture:
    root: Path
    services: list[dict[str, Any]]
    tasks: list[dict[str, Any]]
    nodes: list[dict[str, Any]]
    state: dict[str, Any]
    raft: dict[str, Any]
    manifest: dict[str, Any]


def make_fixture(parent: Path, name: str, sizes: tuple[int, int, int]) -> Fixture:
    root = parent / name
    root.mkdir()
    swarm = root / "swarm"
    for kind in ("services", "tasks", "nodes"):
        (swarm / kind).mkdir(parents=True)
    state = {"Role": "manager", "NodeID": "local-manager"}
    raft = {"Leader": "local-manager", "Term": 1}
    write_json(swarm / "state.json", state)
    write_json(swarm / "raft.json", raft)
    service_count, task_count, node_count = sizes
    services: list[dict[str, Any]] = []
    tasks: list[dict[str, Any]] = []
    nodes: list[dict[str, Any]] = []
    for index in range(service_count):
        mode = (
            {"Replicated": {"Replicas": 3}}, {"Global": {}},
            {"ReplicatedJob": {"MaxConcurrent": 4, "TotalCompletions": 12}}, {"GlobalJob": {}},
        )[index % 4]
        item = {
            "ID": f"service-{index:06d}", "Version": {"Index": index + 1},
            "CreatedAt": f"2026-01-{1 + index % 20:02d}T00:00:00Z",
            "UpdatedAt": "2026-01-21T00:00:00Z", "_private": {"must_not_appear": True},
            "Spec": {
                "Name": f"app-{index:06d}", "Mode": mode,
                "Labels": {"environment": "production" if index % 2 == 0 else "staging",
                           "team": "日本語-café", "com.docker.stack.namespace": f"stack-{index % 3}"},
                "TaskTemplate": {
                    "ContainerSpec": {"Image": "example.test/app:fixed", "Args": ["serve", "--port", "8080"],
                                      "Env": [f"SETTING_{number}=value-{number}" for number in range(8)]},
                    "Placement": {"Constraints": ["node.labels.zone==east"] if index % 3 == 1 else []},
                },
            },
            "Endpoint": {"Ports": [{"Protocol": "tcp", "TargetPort": 8080, "PublishedPort": 30000 + index}]},
            "Extension": {"_nested_field_is_public": "preserve me", "nullable": None},
        }
        # status=false must preserve a ServiceStatus field already stored on disk.
        if index == 0:
            item["ServiceStatus"] = {"StoredExtension": "preserve when status=false"}
        services.append(item)
        write_json(swarm / "services" / f"{item['ID']}.json", item)
    for index in range(task_count):
        service = services[index % service_count]
        phase = ("running", "complete", "failed", "pending", "running")[index % 5]
        item = {
            "ID": f"task-{index:08d}", "ServiceID": service["ID"],
            "NodeID": f"node-{index % max(node_count, 1):06d}", "Slot": index // service_count + 1,
            "CreatedAt": f"2026-01-{1 + index % 20:02d}T00:00:00Z",
            "DesiredState": "shutdown" if index % 7 == 0 else "running",
            "Status": {"State": phase, "Timestamp": "2026-01-21T00:00:00Z",
                       "ContainerStatus": {"ContainerID": f"container-{index:08d}", "ExitCode": 0}},
            "Spec": service["Spec"]["TaskTemplate"],
        }
        tasks.append(item)
        write_json(swarm / "tasks" / f"{item['ID']}.json", item)
    for index in range(node_count):
        item = {
            "ID": f"node-{index:06d}", "CreatedAt": "2026-01-01T00:00:00Z",
            "Spec": {"Role": "manager" if index == 0 else "worker",
                     "Availability": "drain" if index % 7 == 6 else "active",
                     "Labels": {"zone": "east" if index % 2 == 0 else "west"}},
            "Status": {"State": "down" if index % 5 == 4 else "ready", "Addr": "127.0.0.1"},
            "Description": {"Hostname": f"host-{index:06d}",
                            "Platform": {"OS": "linux", "Architecture": "x86_64"}},
        }
        nodes.append(item)
        write_json(swarm / "nodes" / f"{item['ID']}.json", item)
    files = sorted(root.rglob("*.json"))
    digest = hashlib.sha256()
    total_bytes = 0
    for path in files:
        content = path.read_bytes()
        relative = str(path.relative_to(root))
        digest.update(relative.encode() + b"\0" + content)
        total_bytes += len(content)
    manifest = {"version": FIXTURE_VERSION, "name": name, "services": service_count,
                "tasks": task_count, "nodes": node_count, "files": len(files),
                "bytes": total_bytes, "sha256_of_sorted_paths_and_contents": digest.hexdigest()}
    return Fixture(root, services, tasks, nodes, state, raft, manifest)


def service_mode(service: dict[str, Any]) -> str:
    mode = service["Spec"]["Mode"]
    for key, name in (("Global", "global"), ("ReplicatedJob", "replicated-job"), ("GlobalJob", "global-job")):
        if key in mode:
            return name
    return "replicated"


def oracle(fixture: Fixture, status: bool, filters: dict[str, list[str]] | None = None,
           tasks: list[dict[str, Any]] | None = None, nodes: list[dict[str, Any]] | None = None,
           services: list[dict[str, Any]] | None = None) -> bytes:
    """Expected public records from the fixture model, not either executable."""
    filters = filters or {}
    tasks = fixture.tasks if tasks is None else tasks
    nodes = fixture.nodes if nodes is None else nodes
    services = fixture.services if services is None else services
    output = []
    for service in sorted(services, key=lambda item: (item["CreatedAt"], item["ID"])):
        checks = {
            "id": lambda value: service["ID"].startswith(value),
            "name": lambda value: service["Spec"]["Name"].startswith(value),
            "mode": lambda value: service_mode(service) == value,
        }
        if any(values and not any(checks[key](value) for value in values)
               for key, values in filters.items() if key in checks):
            continue
        labels = service["Spec"]["Labels"]
        if any((labels.get(value.partition("=")[0]) != value.partition("=")[2]) if "=" in value
               else value not in labels for value in filters.get("label", [])):
            continue
        public = {key: value for key, value in service.items() if not key.startswith("_")}
        if status:
            mine = [task for task in tasks if task["ServiceID"] == service["ID"]]
            running = sum(task["DesiredState"] == "running" and task["Status"]["State"] == "running" for task in mine)
            completed = sum(task["Status"]["State"] == "complete" for task in mine)
            constraints = service["Spec"]["TaskTemplate"]["Placement"]["Constraints"]
            eligible = sum(node["Status"]["State"] == "ready" and node["Spec"]["Availability"] == "active"
                           and (not constraints or node["Spec"]["Labels"]["zone"] == "east") for node in nodes)
            mode = service_mode(service)
            if mode == "replicated":
                desired = service["Spec"]["Mode"]["Replicated"]["Replicas"]
            elif mode == "replicated-job":
                job = service["Spec"]["Mode"]["ReplicatedJob"]
                desired = min(job["MaxConcurrent"], max(0, job["TotalCompletions"] - completed))
            else:
                desired = eligible
            public["ServiceStatus"] = {"RunningTasks": running, "DesiredTasks": desired, "CompletedTasks": completed}
        output.append(public)
    return wire_json(output)


def request_path(status: str | None, filters: Any = None) -> str:
    query = []
    if status is not None:
        query.append(("status", status))
    if filters is not None:
        query.append(("filters", json.dumps(filters, ensure_ascii=False, separators=(",", ":"))))
    return "/services" + ("?" + urlencode(query) if query else "")


class Connection:
    def __init__(self, stream: socket.socket, timeout: float):
        self.stream = stream
        stream.settimeout(timeout)
        self.reader = stream.makefile("rb")

    def request(self, path: str) -> dict[str, Any]:
        request = f"GET {path} HTTP/1.1\r\nHost: localhost\r\n\r\n".encode("ascii")
        started = time.perf_counter_ns()
        self.stream.sendall(request)
        status_line = self.reader.readline(16384)
        if not status_line.startswith(b"HTTP/1.1 "):
            raise RuntimeError(f"invalid HTTP response status: {status_line!r}")
        headers = []
        header_bytes = len(status_line)
        while True:
            line = self.reader.readline(16384)
            header_bytes += len(line)
            if line == b"\r\n":
                break
            if not line.endswith(b"\r\n") or b":" not in line:
                raise RuntimeError(f"invalid HTTP header: {line!r}")
            key, value = line[:-2].split(b":", 1)
            headers.append((key.decode("ascii").lower(), value.strip().decode("ascii")))
            if len(headers) > 100:
                raise RuntimeError("too many HTTP response headers")
        header_map = dict(headers)
        size = int(header_map["content-length"])
        body = self.reader.read(size)
        ended = time.perf_counter_ns()
        if len(body) != size:
            raise RuntimeError(f"truncated response body: {len(body)} of {size}")
        return {"status": int(status_line.split()[1]), "headers": headers, "body": body,
                "latency_ms": (ended - started) / 1e6, "request_wire_bytes": len(request),
                "response_wire_bytes": header_bytes + len(body)}

    def close(self) -> None:
        self.reader.close()
        self.stream.close()


@contextmanager
def prepared_executable(binary: Path, root: Path):
    """Own one verified executable copy; cleanup also covers preparation errors."""
    started = time.perf_counter_ns()
    directory = Path(tempfile.mkdtemp(prefix="fast-docker-executable-", dir=root.parent)).resolve()
    try:
        destination = directory / "fast-docker-test"
        with binary.open("rb") as source, destination.open("xb") as output:
            for block in iter(lambda: source.read(64 * 1024), b""):
                output.write(block)
            output.flush()
            os.fsync(output.fileno())
        source_sha256 = sha_file(binary)
        destination_sha256 = sha_file(destination)
        if destination_sha256 != source_sha256:
            raise OSError("prepared executable SHA-256 does not match source")
        destination.chmod(0o700)
        metadata: dict[str, Any] = {"fresh_copy": True, "copy_method": EXECUTABLE_COPY_METHOD}
        for name, path, digest in (("source", binary, source_sha256),
                                   ("destination", destination, destination_sha256)):
            info = path.stat()
            metadata[name] = {"path": str(path), "sha256": digest, "size_bytes": info.st_size,
                              "st_dev": info.st_dev, "st_ino": info.st_ino}
        metadata["wall_ms_excluded"] = (time.perf_counter_ns() - started) / 1e6
        yield metadata
    finally:
        shutil.rmtree(directory)


@contextmanager
def prepared_round_executables(binaries: list[Path], root: Path, enabled: bool, seed: int):
    """Keep every round's inode alive until all launches finish, including failures.

    A separate fixed-seed shuffle decouples creation order from execution order.
    The whole round remains the bootstrap unit, including its copy replicates.
    """
    copies: list[dict[str, Any] | None] = [None] * len(binaries)
    with ExitStack() as stack:
        if enabled:
            order = list(range(len(binaries)))
            random.Random(f"executable-copy-order:{seed}").shuffle(order)
            for rank, position in enumerate(order):
                metadata = stack.enter_context(prepared_executable(binaries[position], root))
                metadata["round_preparation_rank"] = rank
                metadata["retained_until_round_end"] = True
                copies[position] = metadata
            identities = {(item["destination"]["st_dev"], item["destination"]["st_ino"])
                          for item in copies if item is not None}
            if len(identities) != len(binaries):
                raise RuntimeError("executable copies must have distinct inodes within a round")
        yield copies


class Server:
    def __init__(self, binary: Path, root: Path, clients: int, timeout: float, fresh_executable: bool = False,
                 executable_copy: dict[str, Any] | None = None):
        self.process: subprocess.Popen[Any] | None = None
        self.connections: list[Connection] = []
        self.log = tempfile.TemporaryFile()
        self.executable_path = binary
        self.executable_sha256: str | None = None
        self.executable_preparation: dict[str, Any] = {"fresh_copy": False, "source_path": str(binary)}
        self._executable_context = ExitStack()
        pairs: list[tuple[socket.socket, socket.socket]] = []
        try:
            # A round-owned copy takes precedence; correctness/calibration own a per-server copy.
            if executable_copy is None and fresh_executable:
                executable_copy = self._executable_context.enter_context(prepared_executable(binary, root))
            if executable_copy is not None:
                if executable_copy["source"]["path"] != str(binary):
                    raise ValueError("prepared executable source does not match requested binary")
                self.executable_preparation = executable_copy
                self.executable_path = Path(executable_copy["destination"]["path"])
                self.executable_sha256 = executable_copy["destination"]["sha256"]
            # Preparation is parent-side work, outside startup and request measurements.
            started = time.perf_counter_ns()
            pairs = [socket.socketpair() for _ in range(clients + 1)]
            env = dict(os.environ, FAST_DOCKER_ROOT=str(root), FAST_DOCKER_BENCH_FDS=",".join(str(child.fileno()) for _, child in pairs))
            env.pop("FAST_DOCKER_BENCH_SOCKET", None)
            self.process = subprocess.Popen(
                [str(self.executable_path), "--exact", TEST_NAME, "--ignored", "--nocapture", "--test-threads=1"],
                env=env, pass_fds=tuple(child.fileno() for _, child in pairs),
                stdout=self.log, stderr=subprocess.STDOUT,
            )
            for parent, child in pairs:
                child.close()
                self.connections.append(Connection(parent, timeout))
            response = self.connections[0].request("/_ping")
            if response["status"] != 200 or response["body"] != b"OK":
                raise RuntimeError("API readiness ping failed")
            self.startup_ms = (time.perf_counter_ns() - started) / 1e6
            self.clients = self.connections[1:]
        except BaseException:
            for parent, child in pairs:
                parent.close()
                child.close()
            self.close()
            raise

    @property
    def pid(self) -> int:
        assert self.process is not None
        return self.process.pid

    def close(self) -> None:
        try:
            for connection in self.connections:
                try:
                    connection.close()
                except OSError:
                    pass
            if self.process is not None:
                if self.process.poll() is None:
                    self.process.terminate()
                    try:
                        self.process.wait(timeout=5)
                    except subprocess.TimeoutExpired:
                        self.process.kill()
                        self.process.wait(timeout=5)
                self.exit_code = self.process.returncode
            if not self.log.closed:
                self.log.seek(0)
                self.log_tail = self.log.read()[-8000:].decode(errors="replace")
                self.log.close()
        finally:
            self._executable_context.close()

    def __enter__(self) -> "Server":
        return self

    def __exit__(self, *_: Any) -> None:
        self.close()


def completion_barrier(server: Server, before: dict[str, Any] | None = None) -> dict[str, Any]:
    """Complete a ping on every measured connection after its prior API request.

    The preceding route must return before that same connection handles /_ping.
    This includes the preceding response's JSON/object destruction. The returned
    process deltas include that completion work and the additional ping work;
    they are observed counters, not an estimate of ping-only syscall overhead.
    """
    before = proc_metrics(server.pid) if before is None else before
    started = time.perf_counter_ns()
    responses = []
    for index, connection in enumerate(server.clients):
        response = connection.request("/_ping")
        if response["status"] != 200 or response["body"] != b"OK":
            raise AssertionError("API completion-barrier ping failed")
        responses.append({"connection": index, "latency_ms": response["latency_ms"],
                          "request_wire_bytes": response["request_wire_bytes"],
                          "response_wire_bytes": response["response_wire_bytes"]})
    wall_seconds = (time.perf_counter_ns() - started) / 1e9
    after = proc_metrics(server.pid)
    counters = ("cpu_seconds", "minflt", "majflt", "rchar", "wchar", "syscr", "syscw", "read_bytes", "write_bytes")
    return {
        "ping_requests": len(responses), "responses": responses, "wall_seconds": wall_seconds,
        "request_wire_bytes": sum(item["request_wire_bytes"] for item in responses),
        "response_wire_bytes": sum(item["response_wire_bytes"] for item in responses),
        "server_before": before, "server_after": after,
        "observed_process_deltas": {key: after[key] - before[key] if key in before and key in after else None
                                    for key in counters},
    }


def verify(response: dict[str, Any], expected: bytes, status: int = 200) -> None:
    if response["status"] != status or response["body"] != expected:
        raise AssertionError(
            f"API mismatch: status={response['status']} expected={status}; "
            f"actual={response['body'][:500]!r}; expected={expected[:500]!r}"
        )
    if dict(response["headers"]).get("content-type") != "application/json":
        raise AssertionError("unexpected response Content-Type")


@contextmanager
def replaced_directory(path: Path, as_file: bool = False):
    saved = path.with_name(path.name + ".fixture-saved")
    path.rename(saved)
    try:
        if as_file:
            path.write_text("not a directory\n")
        yield
    finally:
        if path.is_file():
            path.unlink()
        saved.rename(path)


def correctness(binary: Path, fixture: Fixture, timeout: float, no_leader: bool,
                fresh_executable: bool = False) -> list[dict[str, Any]]:
    swarm = fixture.root / "swarm"
    results = []
    # These records are intentionally ignored by the production directory reader.
    for kind in ("services", "tasks", "nodes"):
        (swarm / kind / "malformed.json").write_text("{broken JSON\n")
        (swarm / kind / "ignored.txt").write_text("{}\n")
        (swarm / kind / "directory.json").mkdir(exist_ok=True)
    with Server(binary, fixture.root, 1, timeout, fresh_executable=fresh_executable) as server:
        connection = server.clients[0]

        def check(name: str, path: str, expected: bytes, status: int = 200) -> None:
            response = connection.request(path)
            verify(response, expected, status)
            results.append({"name": name, "path": path, "status": response["status"],
                            "headers": response["headers"], "body_bytes": len(response["body"]),
                            "body_sha256": hashlib.sha256(response["body"]).hexdigest(),
                            "latency_ms": response["latency_ms"], "independent_oracle": True})

        for value in (None, "false", "0", "TRUE", "true", "1", "True"):
            check("status-" + str(value), request_path(value), oracle(fixture, value in ("true", "1", "True")))
        filter_cases = [
            {"id": ["service-000002"]}, {"id": ["service-00000"]},
            {"name": ["app-000001", "app-000006"]}, {"name": ["absent"]},
            {"label": ["team", "environment=production"]},
            {"label": ["environment=production", "environment=staging"]},
            {"label": ["team=日本語-café"]}, {"mode": ["global"]},
            {"mode": ["replicated-job", "global-job"]},
            {"name": ["app-"], "label": ["environment=production"], "mode": ["replicated"]},
            {"name": []}, {"unknown-existing-behavior": ["unchanged"]},
        ]
        for index, filters in enumerate(filter_cases):
            for status in (False, True):
                check(f"filter-{index}-status-{status}", request_path(str(status).lower(), filters), oracle(fixture, status, filters))
        legacy = {"name": {"app-000001": True, "app-000002": False}}
        check("legacy-filter", request_path("false", legacy), oracle(fixture, False, {"name": ["app-000001"]}))
        check("invalid-filter-object", request_path(None, []), wire_json({"message": "invalid filter: expected a JSON object"}), 400)
        check("invalid-filter-values", request_path(None, {"name": 1}),
              wire_json({"message": "invalid filter: values of 'name' must be a list"}), 400)
        check("invalid-filter-json", "/services?filters=%7B", wire_json({"message": "invalid filter: EOF while parsing an object at line 1 column 1"}), 400)
        for kind in ("tasks", "nodes"):
            for as_file in (False, True):
                with replaced_directory(swarm / kind, as_file):
                    for status in (False, True):
                        check(f"{kind}-{'file' if as_file else 'missing'}-status-{status}", request_path(str(status).lower()),
                              oracle(fixture, status, **{kind: []}))
        with replaced_directory(swarm / "services"):
            for status in (False, True):
                check(f"services-missing-status-{status}", request_path(str(status).lower()), wire_json([]))
        try:
            (swarm / "state.json").unlink()
            check("missing-manager-state", request_path(None), wire_json({"message": NOT_MANAGER}), 503)
            write_json(swarm / "state.json", dict(fixture.state, Role="worker"))
            check("worker-state", request_path(None), wire_json({"message": WORKER}), 503)
            write_json(swarm / "state.json", dict(fixture.state, _autolock=True))
            check("locked-state", request_path(None), wire_json({"message": LOCKED}), 503)
            write_json(swarm / "state.json", fixture.state)
            if no_leader:
                write_json(swarm / "raft.json", {"Term": 1})
                check("no-leader", request_path(None), wire_json({"message": NO_LEADER}), 503)
        finally:
            write_json(swarm / "state.json", fixture.state)
            write_json(swarm / "raft.json", fixture.raft)
    return results


def percentile(values: list[float], fraction: float) -> float | None:
    if not values:
        return None
    ordered = sorted(values)
    position = (len(ordered) - 1) * fraction
    low = math.floor(position)
    high = math.ceil(position)
    return ordered[low] + (ordered[high] - ordered[low]) * (position - low)


def distribution(values: list[float]) -> dict[str, Any]:
    return {"count": len(values), "mean": statistics.mean(values) if values else None,
            "p50": percentile(values, .5), "p95": percentile(values, .95),
            "p99": percentile(values, .99), "min": min(values) if values else None,
            "max": max(values) if values else None,
            "stdev": statistics.stdev(values) if len(values) > 1 else None}


def calibrate(binary: Path, fixture: Fixture, status: bool, args: argparse.Namespace) -> int:
    expected = oracle(fixture, status)
    latencies = []
    with Server(binary, fixture.root, 1, args.timeout, fresh_executable=args.fresh_executable) as server:
        for _ in range(max(3, args.warmup)):
            response = server.clients[0].request(request_path(str(status).lower()))
            verify(response, expected)
            latencies.append(response["latency_ms"])
    estimated = math.ceil(args.target_batch_ms / max(statistics.median(latencies), .001))
    return max(args.min_requests, min(args.max_requests, estimated))


def trial(binary: Path, fixture: Fixture, status: bool, concurrency: int,
          iterations: int, args: argparse.Namespace, executable_copy: dict[str, Any] | None = None) -> dict[str, Any]:
    expected = oracle(fixture, status)
    path = request_path(str(status).lower())
    with Server(binary, fixture.root, concurrency, args.timeout, fresh_executable=args.fresh_executable,
                executable_copy=executable_copy) as server:
        for connection in server.clients:
            for _ in range(args.warmup):
                verify(connection.request(path), expected)
        warmup_barrier = completion_barrier(server)
        barrier = threading.Barrier(concurrency + 1, timeout=args.timeout)
        start = threading.Event()

        def worker(connection: Connection) -> list[dict[str, Any]]:
            samples = []
            barrier.wait()
            if not start.wait(timeout=args.timeout):
                raise TimeoutError("measurement start was not signaled")
            for _ in range(iterations):
                response = connection.request(path)
                verify(response, expected)
                samples.append({key: response[key] for key in ("latency_ms", "request_wire_bytes", "response_wire_bytes")})
            return samples

        with ThreadPoolExecutor(max_workers=concurrency) as pool:
            futures = [pool.submit(worker, connection) for connection in server.clients]
            barrier.wait()
            before = proc_metrics(server.pid)
            client_before = time.process_time_ns()
            began = time.perf_counter_ns()
            start.set()
            workers = [future.result() for future in futures]
            ended = time.perf_counter_ns()
            client_after = time.process_time_ns()
            after = proc_metrics(server.pid)
        measured_barrier = completion_barrier(server, after)
        after_completion = measured_barrier["server_after"]
        samples = [sample for values in workers for sample in values]
        count = len(samples)
        elapsed = (ended - began) / 1e9
        latencies = [sample["latency_ms"] for sample in samples]
        result: dict[str, Any] = {
            "success": True, "fixture": fixture.manifest["name"], "status_requested": status,
            "concurrency": concurrency, "iterations_per_client": iterations, "request_count": count,
            "warmup_requests_excluded": args.warmup * concurrency,
            "server_startup_ms_excluded": server.startup_ms,
            "server_executable_preparation": server.executable_preparation,
            "validated_batch_wall_seconds": elapsed, "validated_batch_requests_per_second": count / elapsed,
            "request_latency_ms": distribution(latencies), "samples": samples,
            "client_cpu_seconds": (client_after - client_before) / 1e9,
            "server_before": before, "server_after": after,
            "response_body_sha256": hashlib.sha256(expected).hexdigest(),
            "response_body_bytes": len(expected), "oracle_verified_responses": count,
            "peak_rss_bytes": after.get("VmHWM_bytes"), "retained_rss_bytes": after.get("VmRSS_bytes"),
        }
        result.update({
            "warmup_completion_barrier": warmup_barrier,
            "measured_completion_barrier": measured_barrier,
            "server_after_completion_barrier": after_completion,
            "rss_after_completion_barrier_bytes": after_completion.get("VmRSS_bytes"),
            "hwm_after_completion_barrier_bytes": after_completion.get("VmHWM_bytes"),
        })
        for metric in ("cpu_seconds", "minflt", "majflt", "rchar", "wchar", "syscr", "syscw", "read_bytes", "write_bytes"):
            delta = after[metric] - before[metric] if metric in before and metric in after else None
            result[metric + "_delta"] = delta
            result[metric + "_per_request"] = delta / count if delta is not None else None
            inclusive = after_completion[metric] - before[metric] if metric in before and metric in after_completion else None
            result[metric + "_including_completion_barrier_delta"] = inclusive
            result[metric + "_including_completion_barrier_per_request"] = inclusive / count if inclusive is not None else None
        return result


def paired_comparison(rounds: list[tuple[float, float]], seed: int) -> dict[str, Any]:
    before = statistics.mean(pair[0] for pair in rounds)
    after = statistics.mean(pair[1] for pair in rounds)
    result: dict[str, Any] = {"baseline_mean": before, "candidate_mean": after,
                              "delta_percent": 100 * (after / before - 1) if before else None,
                              "round_pairs": rounds, "bootstrap_unit": "ABBA round, not individual request"}
    if before and len(rounds) > 1:
        rng = random.Random(seed)
        deltas = []
        for _ in range(5000):
            selected = [rounds[rng.randrange(len(rounds))] for _ in rounds]
            old = statistics.mean(pair[0] for pair in selected)
            new = statistics.mean(pair[1] for pair in selected)
            if old:
                deltas.append(100 * (new / old - 1))
        result["delta_percent_ci95"] = [percentile(deltas, .025), percentile(deltas, .975)]
    else:
        result["delta_percent_ci95"] = None
    return result


def summarize(trials: list[dict[str, Any]], seed: int) -> dict[str, Any]:
    cases: dict[str, list[dict[str, Any]]] = {}
    for item in trials:
        cases.setdefault(item["case"], []).append(item)
    output = {}
    metrics = {
        "request_mean_latency_ms": lambda item: item["request_latency_ms"]["mean"],
        "request_p50_latency_ms": lambda item: item["request_latency_ms"]["p50"],
        "request_p95_latency_ms": lambda item: item["request_latency_ms"]["p95"],
        "request_p99_latency_ms": lambda item: item["request_latency_ms"]["p99"],
        "validated_batch_requests_per_second": lambda item: item["validated_batch_requests_per_second"],
        "cpu_seconds_per_request": lambda item: item["cpu_seconds_per_request"],
        "minflt_per_request": lambda item: item.get("minflt_per_request"),
        "majflt_per_request": lambda item: item.get("majflt_per_request"),
        "peak_rss_bytes": lambda item: item["peak_rss_bytes"],
        "retained_rss_bytes": lambda item: item["retained_rss_bytes"],
        "rchar_per_request": lambda item: item["rchar_per_request"],
        "syscr_per_request": lambda item: item["syscr_per_request"],
        "read_bytes_per_request": lambda item: item["read_bytes_per_request"],
        "write_bytes_per_request": lambda item: item["write_bytes_per_request"],
        "cpu_seconds_including_completion_barrier_per_request": lambda item: item.get("cpu_seconds_including_completion_barrier_per_request"),
        "minflt_including_completion_barrier_per_request": lambda item: item.get("minflt_including_completion_barrier_per_request"),
        "majflt_including_completion_barrier_per_request": lambda item: item.get("majflt_including_completion_barrier_per_request"),
        "rss_after_completion_barrier_bytes": lambda item: item.get("rss_after_completion_barrier_bytes"),
        "hwm_after_completion_barrier_bytes": lambda item: item.get("hwm_after_completion_barrier_bytes"),
        "rchar_including_completion_barrier_per_request": lambda item: item.get("rchar_including_completion_barrier_per_request"),
        "syscr_including_completion_barrier_per_request": lambda item: item.get("syscr_including_completion_barrier_per_request"),
        "read_bytes_including_completion_barrier_per_request": lambda item: item.get("read_bytes_including_completion_barrier_per_request"),
        "write_bytes_including_completion_barrier_per_request": lambda item: item.get("write_bytes_including_completion_barrier_per_request"),
    }
    for case, items in cases.items():
        result = {"baseline": {}, "candidate": {}, "paired_metrics": {}}
        for role in ("baseline", "candidate"):
            own = [item for item in items if item["role"] == role]
            result[role] = {
                "trials": len(own), "requests": sum(item["request_count"] for item in own),
                "pooled_request_latency_ms": distribution([sample["latency_ms"] for item in own for sample in item["samples"]]),
            }
        for name, get in metrics.items():
            pairs = []
            for round_index in sorted({item["round"] for item in items}):
                old = [get(item) for item in items if item["round"] == round_index and item["role"] == "baseline"]
                new = [get(item) for item in items if item["round"] == round_index and item["role"] == "candidate"]
                if len(old) == len(new) == 2 and all(value is not None for value in old + new):
                    pairs.append((statistics.mean(old), statistics.mean(new)))
            if pairs:
                result["paired_metrics"][name] = paired_comparison(pairs, seed)
            else:
                result["paired_metrics"][name] = {"unverified": "metric unavailable or no complete ABBA round"}
        output[case] = result
    return output


def checkpoint(path: Path, report: dict[str, Any]) -> None:
    path.parent.mkdir(parents=True, exist_ok=True)
    handle, temporary = tempfile.mkstemp(prefix=path.name + ".", suffix=".tmp", dir=path.parent)
    try:
        with os.fdopen(handle, "w") as stream:
            json.dump(report, stream, ensure_ascii=False, separators=(",", ":"), allow_nan=False)
            stream.write("\n")
        os.replace(temporary, path)
    finally:
        if os.path.exists(temporary):
            os.unlink(temporary)


def arguments() -> argparse.Namespace:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--baseline", type=Path, required=True)
    parser.add_argument("--candidate", type=Path, required=True)
    parser.add_argument("--output", type=Path, required=True)
    location = parser.add_mutually_exclusive_group()
    location.add_argument("--fixture-root", type=Path, help="Parent for a newly created unique fixture directory; existing data is untouched")
    location.add_argument("--tmpdir", type=Path, help="Writable parent for temporary fixtures")
    parser.add_argument("--keep-fixtures", action="store_true")
    parser.add_argument("--fresh-executable", action="store_true", help="Use a verified private executable copy for every server; preparation is outside measurements")
    parser.add_argument("--sizes", default="small,normal,large", help="Comma-separated small,normal,large")
    parser.add_argument("--statuses", default="false,true", help="Comma-separated false,true; true is the unchanged-path control")
    parser.add_argument("--concurrency", default="1", help="Comma-separated positive client counts; e.g. 1,4")
    parser.add_argument("--rounds", type=int, default=6, help="Each round has two baseline and two candidate trials")
    parser.add_argument("--warmup", type=int, default=3, help="Excluded warmup requests per client and trial")
    parser.add_argument("--requests", type=int, help="Fixed requests/client/trial; otherwise calibrate once on baseline and share the count")
    parser.add_argument("--target-batch-ms", type=float, default=250)
    parser.add_argument("--min-requests", type=int, default=5)
    parser.add_argument("--max-requests", type=int, default=1000)
    parser.add_argument("--timeout", type=float, default=30)
    parser.add_argument("--seed", type=int, default=731921)
    parser.add_argument("--skip-correctness", action="store_true", help="Only for additional performance repeats after a complete correctness run")
    parser.add_argument("--skip-no-leader", action="store_true", help="Skip the one 3-second no-leader correctness request per binary")
    parser.add_argument("--correctness-only", action="store_true")
    parser.add_argument("--baseline-revision")
    parser.add_argument("--candidate-revision")
    args = parser.parse_args()
    args.sizes = list(dict.fromkeys(args.sizes.split(",")))
    if not args.sizes or any(size not in SIZES for size in args.sizes):
        parser.error("--sizes must contain only small,normal,large")
    raw_statuses = list(dict.fromkeys(args.statuses.split(",")))
    if any(value not in {"false", "true"} for value in raw_statuses):
        parser.error("--statuses must contain only false,true")
    args.statuses = [value == "true" for value in raw_statuses]
    try:
        args.concurrency = list(dict.fromkeys(int(value) for value in args.concurrency.split(",")))
    except ValueError:
        parser.error("--concurrency must be comma-separated integers")
    if any(value < 1 or value > 32 for value in args.concurrency):
        parser.error("--concurrency must be in the range 1..32")
    if args.rounds < 1 or args.warmup < 1 or args.min_requests < 1 or args.max_requests < args.min_requests:
        parser.error("rounds, warmup and request limits must be positive and min <= max")
    if args.requests is not None and args.requests < 1:
        parser.error("--requests must be positive")
    if not math.isfinite(args.target_batch_ms) or not math.isfinite(args.timeout) or args.target_batch_ms <= 0 or args.timeout <= 5:
        parser.error("target batch must be positive and timeout must exceed 5 seconds")
    args.baseline = args.baseline.resolve(strict=True)
    args.candidate = args.candidate.resolve(strict=True)
    args.output = args.output.resolve()
    return args


def main() -> int:
    args = arguments()
    parent = args.fixture_root or args.tmpdir
    if parent is not None:
        parent.mkdir(parents=True, exist_ok=True)
        parent = parent.resolve()
    work = Path(tempfile.mkdtemp(prefix="fast-docker-services-", dir=parent))
    report: dict[str, Any] = {
        "schema_version": SCHEMA_VERSION, "started_utc": time.strftime("%Y-%m-%dT%H:%M:%SZ", time.gmtime()),
        "host": host_info(), "fixture_directory": str(work), "fixture_cleanup_requested": not args.keep_fixtures,
        "settings": {key: str(value) if isinstance(value, Path) else value for key, value in vars(args).items()},
        "binaries": {role: {"path": str(binary), "sha256": sha_file(binary)}
                     for role, binary in (("baseline", args.baseline), ("candidate", args.candidate))},
        "harness": {"path": str(Path(__file__).resolve()), "sha256": sha_file(Path(__file__))},
        "method": {"order": "ABBA in even rounds, BAAB in odd rounds", "cache": "warm, per-trial warmup excluded",
                   "transport": "persistent anonymous Unix socket pairs, production HTTP route",
                   "server_process": "fresh test executable process for every trial",
                   "executable_preparation": (EXECUTABLE_COPY_METHOD + "; parent-side copy/hash/fsync excluded from startup and all request measurements; four copies prepared in independent seeded order and retained through each ABBA round"
                                              if args.fresh_executable else "original supplied executable inode; no per-server preparation"),
                   "latency": "send request through complete Content-Length response, before oracle comparison",
                   "throughput": "all completed, oracle-verified requests divided by measured batch wall time",
                   "cpu": "server POSIX process CPU-clock deltas; /proc/stat fallback; source and resolution recorded",
                   "memory": "server VmRSS and lifetime VmHWM sampled after response receipt and again after completion pings; startup and warmup included",
                   "completion_barrier": "one /_ping on each measured connection after warmup and after the measured batch; preceding API route cleanup completes before its ping",
                   "completion_barrier_accounting": "latency/throughput exclude pings; additional CPU/I/O fields include final pings; exact ping wire bytes and observed interval counters are retained without subtraction",
                   "io": "server /proc/io deltas; rchar/syscr are logical I/O, read_bytes/write_bytes are storage I/O",
                   "statistics": "raw requests retained; 95% paired bootstrap over complete ABBA rounds, including both launch/copy replicates per role; 5000 resamples",
                   "limits": ["No cold-storage claim", "No main/CLI startup claim", "No privileged container execution",
                              "No multi-node Swarm E2E claim", "No allocator count or GC metric", "No automatic non-regression verdict"]},
        "correctness": {}, "fixtures": [], "trials": [], "complete": False,
    }
    exit_code = 0
    try:
        if not args.skip_correctness:
            fixture = make_fixture(work, "correctness", (8, 64, 8))
            reference_signatures = None
            for role, binary in (("baseline", args.baseline), ("candidate", args.candidate)):
                checks = correctness(binary, fixture, args.timeout, not args.skip_no_leader, args.fresh_executable)
                report["correctness"][role] = {"passed": len(checks), "failed": 0, "checks": checks}
                signatures = [{key: value for key, value in item.items() if key != "latency_ms"} for item in checks]
                if reference_signatures is None:
                    reference_signatures = signatures
                elif signatures != reference_signatures:
                    raise AssertionError("baseline/candidate correctness status, headers or body signatures differ")
                checkpoint(args.output, report)
        if not args.correctness_only:
            for size in args.sizes:
                fixture = make_fixture(work, size, SIZES[size])
                report["fixtures"].append(fixture.manifest)
                for status in args.statuses:
                    iterations = args.requests or calibrate(args.baseline, fixture, status, args)
                    for concurrency in args.concurrency:
                        case = f"{size}/status={str(status).lower()}/clients={concurrency}"
                        for round_index in range(args.rounds):
                            order = ("baseline", "candidate", "candidate", "baseline") if round_index % 2 == 0 else ("candidate", "baseline", "baseline", "candidate")
                            binaries = [getattr(args, role) for role in order]
                            with prepared_round_executables(binaries, fixture.root, args.fresh_executable, args.seed + round_index) as copies:
                                for position, role in enumerate(order):
                                    result = trial(getattr(args, role), fixture, status, concurrency, iterations, args, copies[position])
                                    result.update({"role": role, "case": case, "round": round_index, "position": position})
                                    report["trials"].append(result)
                            # Persist each complete statistical unit, outside request measurements.
                            checkpoint(args.output, report)
                            print(f"{case}: completed round {round_index + 1}/{args.rounds}", flush=True)
            report["summary"] = summarize(report["trials"], args.seed)
        report["complete"] = True
    except BaseException as error:
        report["error"] = f"{type(error).__name__}: {error}"
        report["summary"] = summarize(report["trials"], args.seed)
        print(report["error"], file=sys.stderr)
        exit_code = 130 if isinstance(error, KeyboardInterrupt) else 1
    finally:
        report["finished_utc"] = time.strftime("%Y-%m-%dT%H:%M:%SZ", time.gmtime())
        if not args.keep_fixtures:
            try:
                shutil.rmtree(work)
                report["fixture_cleanup_completed"] = True
            except OSError as error:
                report["fixture_cleanup_completed"] = False
                report["fixture_cleanup_error"] = str(error)
                exit_code = 1
        else:
            report["fixture_cleanup_completed"] = False
        checkpoint(args.output, report)
    return exit_code


if __name__ == "__main__":
    raise SystemExit(main())
