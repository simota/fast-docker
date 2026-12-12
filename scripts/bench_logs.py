#!/usr/bin/env python3
"""Measure the real Engine API log path against identical generated log files.

Example (production executables, on a host where fast-docker can start normally):
  python3 scripts/bench_logs.py --baseline /path/before/fast-docker \
      --candidate /path/after/fast-docker --output results/logs.json

Restricted-host alternative: build both revisions with the same
``cargo test --release --no-run`` settings, and pass the test executables with
``--test-server``. The ignored test calls api::serve, so HTTP routing, container
lookup, json-file reading and multiplexed output are real production code, but
main/CLI/rootless initialization is deliberately outside that measurement.
``--socketpair`` additionally uses preconnected anonymous Unix sockets and the
same serve_stream path as Compose. It excludes listener/connect setup.

The SHA-256 oracle is generated from logical records, not from either binary.
Matching the complete framed wire stream and its byte count verifies every
record's bytes, stream, order, newline count and completeness without making
Python parse millions of frames on the measured receive path. No throughput
sample is successful until that verification passes.
"""

from __future__ import annotations

import argparse
import datetime as dt
import hashlib
import json
import multiprocessing as mp
import os
from pathlib import Path
import platform
import resource
import shutil
import socket
import statistics
import struct
import subprocess
import sys
import tempfile
import time
from typing import Any


SCHEMA_VERSION = 1
FIXTURE_VERSION = 1
BASE_SECONDS = 1767225600  # 2026-01-01T00:00:00Z; 1,000 records per second.
TEST_NAME = "api::log_benchmark::serve_logs_benchmark"
RECV_SIZE = 256 * 1024


def comma_values(value: str, allow_all: bool = False) -> list[Any]:
    values: list[Any] = []
    for item in value.split(","):
        if allow_all and item == "all":
            parsed: Any = "all"
        else:
            try:
                parsed = int(item)
            except ValueError as error:
                raise argparse.ArgumentTypeError(f"invalid integer: {item}") from error
            if parsed < (0 if allow_all else 1):
                raise argparse.ArgumentTypeError("values must be positive (tail may be zero)")
        if parsed not in values:
            values.append(parsed)
    return values


def sha_file(path: Path) -> str:
    with path.open("rb") as source:
        return hashlib.file_digest(source, "sha256").hexdigest()


def command_output(argv: list[str]) -> str | None:
    try:
        result = subprocess.run(argv, check=True, capture_output=True, text=True, timeout=5)
        return result.stdout.strip()
    except (OSError, subprocess.SubprocessError):
        return None


def proc_metrics(pid: int) -> dict[str, Any]:
    proc = Path("/proc") / str(pid)
    fields = (proc / "stat").read_text().rsplit(")", 1)[1].split()
    ticks = os.sysconf("SC_CLK_TCK")
    out: dict[str, Any] = {
        "cpu_seconds": (int(fields[11]) + int(fields[12])) / ticks,
        "cpu_tick_seconds": 1 / ticks,
    }
    for name, wanted in (("status", ("VmRSS", "VmHWM", "Threads")),
                         ("io", ("rchar", "wchar", "read_bytes", "write_bytes", "syscr", "syscw"))):
        try:
            lines = (proc / name).read_text().splitlines()
        except OSError:
            out[f"{name}_unavailable"] = True
            continue
        for line in lines:
            key, _, value = line.partition(":")
            if key in wanted:
                number = int(value.split()[0])
                out[f"{key}_bytes" if key in ("VmRSS", "VmHWM") else key] = (
                    number * 1024 if key in ("VmRSS", "VmHWM") else number
                )
    return out


def metric_delta(before: dict[str, Any], after: dict[str, Any], name: str) -> int | None:
    return after[name] - before[name] if name in before and name in after else None


def read_optional(path: str) -> str | None:
    try:
        return Path(path).read_text().strip()
    except OSError:
        return None


def host_info(work: Path) -> dict[str, Any]:
    cpu_model = next((line.split(":", 1)[1].strip()
                      for line in (read_optional("/proc/cpuinfo") or "").splitlines()
                      if line.startswith("model name")), None)
    return {
        "platform": platform.platform(), "machine": platform.machine(),
        "python": sys.version, "cpu_model": cpu_model, "logical_cpus": os.cpu_count(),
        "cpu_affinity": sorted(os.sched_getaffinity(0)) if hasattr(os, "sched_getaffinity") else None,
        "cpu_max": read_optional("/sys/fs/cgroup/cpu.max"),
        "memory_max": read_optional("/sys/fs/cgroup/memory.max"),
        "rlimit_nofile": resource.getrlimit(resource.RLIMIT_NOFILE),
        "rlimit_as": resource.getrlimit(resource.RLIMIT_AS),
        "meminfo": read_optional("/proc/meminfo"),
        "filesystem": command_output(["stat", "-f", "-c", "%T", str(work)]),
        "mounts": read_optional("/proc/self/mountinfo"),
        "rustc_version": command_output(["rustc", "--version", "--verbose"]),
    }


def record_data(index: int, second_prefix: str) -> tuple[dict[str, Any], bytes, int, int]:
    # Every logical line ends in one newline, as normal LogWriter output does.
    messages = (
        "request completed status=200",
        "日本語 café 🙂 accepted",
        'quote="value" path=C:\\tmp\\logs tab=\t carriage=\r',
        "payload=" + "abcd0123" * 32,
        "worker started request_id=deterministic",
    )
    payload = f"row={index:09d} {messages[index % len(messages)]}\n".encode()
    stream = 2 if index % 5 == 0 else 1
    nanos = (BASE_SECONDS + index // 1000) * 1_000_000_000 + (index % 1000) * 1_000_000
    record: dict[str, Any] = {
        "log": payload.decode(), "stream": "stderr" if stream == 2 else "stdout",
        "time": f"{second_prefix}.{(index % 1000) * 1_000_000:09d}Z",
    }
    if index % 7 == 0:
        record["attrs"] = {"app": "bench", "worker": f"worker-{index % 11}"}
    return record, payload, stream, nanos


def oracle_state() -> dict[str, Any]:
    return {"digest": hashlib.sha256(), "wire_bytes": 0, "records": 0,
            "payload_bytes": 0, "newlines": 0, "stdout_records": 0, "stderr_records": 0}


def make_fixture(root: Path, rows: int, args: argparse.Namespace) -> dict[str, Any]:
    container_id = hashlib.sha256(f"fast-docker-log-fixture-v{FIXTURE_VERSION}:{rows}".encode()).hexdigest()
    container_dir = root / "containers" / container_id
    container_dir.mkdir(parents=True)
    config = {"id": container_id, "name": f"bench-logs-{rows}", "created": BASE_SECONDS * 10**9,
              "spec": {"tty": False, "log_driver": "json-file", "network": "none"}}
    (container_dir / "config.json").write_text(json.dumps(config) + "\n")
    (container_dir / "state.json").write_text(json.dumps({"status": "exited", "exit_code": 0}) + "\n")
    log_path = container_dir / f"{container_id}-json.log"
    states = {str(tail): oracle_state() for tail in args.tails}
    files = []
    file_count = min(rows, args.rotations + 1)
    since = int(args.since * 1e9) if args.since is not None and args.since > 0 else None
    until = int(args.until * 1e9) if args.until is not None and args.until > 0 else None
    previous_second = -1
    second_prefix = ""
    for part in range(file_count):
        rotation = file_count - part - 1
        path = Path(f"{log_path}.{rotation}") if rotation else log_path
        start, end = rows * part // file_count, rows * (part + 1) // file_count
        content_hash = hashlib.sha256()
        file_bytes = 0
        with path.open("wb", buffering=1024 * 1024) as output:
            for index in range(start, end):
                second = index // 1000
                if second != previous_second:
                    second_prefix = dt.datetime.fromtimestamp(BASE_SECONDS + second, dt.timezone.utc).strftime("%Y-%m-%dT%H:%M:%S")
                    previous_second = second
                record, payload, stream, nanos = record_data(index, second_prefix)
                line = (json.dumps(record, ensure_ascii=False, separators=(",", ":")) + "\n").encode()
                output.write(line)
                content_hash.update(line)
                file_bytes += len(line)
                # Reference semantics: tail counts physical complete records first;
                # time and stdout/stderr filters operate on that selected suffix.
                if (since is not None and nanos < since) or (until is not None and nanos > until):
                    continue
                if args.stream == "stdout" and stream == 2 or args.stream == "stderr" and stream == 1:
                    continue
                prefix = b""
                if args.timestamps:
                    prefix += record["time"].encode() + b" "
                if args.details:
                    prefix += ",".join(f"{key}={value}" for key, value in sorted(record.get("attrs", {}).items())).encode() + b" "
                rendered = prefix + payload
                frame = struct.pack(">B3xI", stream, len(rendered)) + rendered
                for tail in args.tails:
                    if tail != "all" and index < max(0, rows - tail):
                        continue
                    state = states[str(tail)]
                    state["digest"].update(frame)
                    state["wire_bytes"] += len(frame)
                    state["records"] += 1
                    state["payload_bytes"] += len(rendered)
                    state["newlines"] += rendered.count(b"\n")
                    state["stderr_records" if stream == 2 else "stdout_records"] += 1
        files.append({"path": str(path.relative_to(root)), "records": end - start,
                      "bytes": file_bytes, "sha256": content_hash.hexdigest()})
    for state in states.values():
        state["wire_sha256"] = state.pop("digest").hexdigest()
    return {"version": FIXTURE_VERSION, "rows": rows, "root": str(root), "container_id": container_id,
            "rotated_files": file_count - 1, "files": files, "oracles": states,
            "config_sha256": sha_file(container_dir / "config.json"),
            "state_sha256": sha_file(container_dir / "state.json")}


def condition_cache(fixture: dict[str, Any], mode: str) -> None:
    for item in fixture["files"]:
        path = Path(fixture["root"]) / item["path"]
        if mode == "warm":
            with path.open("rb") as source:
                while source.read(1024 * 1024):
                    pass
        elif mode == "evict-advisory":
            if not hasattr(os, "posix_fadvise"):
                raise RuntimeError("posix_fadvise is not available; cannot apply requested cache condition")
            with path.open("rb") as source:
                # Dirty generated pages cannot be discarded reliably. Sync only
                # this owned fixture, outside the timed request, before asking
                # the kernel to evict it. The request's read_bytes counter still
                # decides whether storage reads actually occurred.
                os.fsync(source.fileno())
                os.posix_fadvise(source.fileno(), 0, 0, os.POSIX_FADV_DONTNEED)


def request_path(fixture: dict[str, Any], tail: Any, args: argparse.Namespace) -> str:
    query = [f"tail={tail}", f"stdout={int(args.stream != 'stderr')}",
             f"stderr={int(args.stream != 'stdout')}", "follow=0",
             f"timestamps={int(args.timestamps)}", f"details={int(args.details)}"]
    if args.since is not None:
        query.append(f"since={args.since}")
    if args.until is not None:
        query.append(f"until={args.until}")
    return f"/containers/{fixture['container_id']}/logs?{'&'.join(query)}"


def receive_logs(sock_path: str, target: str, expected: dict[str, Any], timeout: float,
                 barrier: Any, pipe: Any, inherited_fd: int | None = None,
                 inherited_socket_fds: tuple[int, ...] = ()) -> None:
    inherited_client = None
    try:
        # Processes are ready before the shared start barrier. This avoids both
        # process-start latency and Python's GIL serializing concurrent readers.
        read_buffer = bytearray(RECV_SIZE)
        view = memoryview(read_buffer)
        digest = hashlib.sha256()
        header_buffer = bytearray()
        header_done = False
        wire_bytes = 0
        receive_calls = 0
        headers_ms = first_payload_ms = last_payload_ms = None
        request = f"GET {target} HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n".encode()
        if inherited_fd is not None:
            duplicated = os.dup(inherited_fd)
            try:
                inherited_client = socket.socket(fileno=duplicated)
            except BaseException:
                os.close(duplicated)
                raise
            # fork inherits all the parent's client ends. Retain only our own
            # duplicate, so another reader cannot keep an unrelated endpoint live.
            for fd in inherited_socket_fds:
                os.close(fd)
        pipe.send({"ready": True})
        barrier.wait(timeout=timeout)
        cpu_start = time.process_time_ns()
        started = time.perf_counter_ns()
        with inherited_client if inherited_client is not None else socket.socket(socket.AF_UNIX, socket.SOCK_STREAM) as client:
            client.settimeout(timeout)
            if inherited_fd is None:
                client.connect(sock_path)
            client.sendall(request)
            while True:
                count = client.recv_into(read_buffer)
                received_at = time.perf_counter_ns()
                receive_calls += 1
                if not count:
                    break
                data: Any = view[:count]
                if not header_done:
                    header_buffer.extend(data)
                    end = header_buffer.find(b"\r\n\r\n")
                    if end < 0:
                        if len(header_buffer) > 64 * 1024:
                            raise RuntimeError("oversized or missing HTTP response headers")
                        continue
                    headers = bytes(header_buffer[:end])
                    status = headers.split(b"\r\n", 1)[0]
                    if status != b"HTTP/1.1 200 OK":
                        raise RuntimeError(f"API failed: {status!r}; prefix={bytes(header_buffer[-1024:])!r}")
                    if b"application/vnd.docker.multiplexed-stream" not in headers.lower():
                        raise RuntimeError(f"unexpected content type: {headers!r}")
                    if b"transfer-encoding:" in headers.lower():
                        raise RuntimeError("benchmark expects connection-close framing, not chunked HTTP")
                    headers_ms = (received_at - started) / 1e6
                    data = bytes(header_buffer[end + 4:])
                    header_buffer.clear()
                    header_done = True
                if data:
                    digest.update(data)
                    wire_bytes += len(data)
                    last_payload_ms = (received_at - started) / 1e6
                    # Ignore the HTTP header and the first 8-byte multiplex frame
                    # header. This is time to actual log content, not HTTP TTFB.
                    if first_payload_ms is None and wire_bytes > 8:
                        first_payload_ms = last_payload_ms
        finished = time.perf_counter_ns()
        observed_hash = digest.hexdigest()
        success = header_done and wire_bytes == expected["wire_bytes"] and observed_hash == expected["wire_sha256"]
        result = {
            "success": success, "start_monotonic_ns": started, "finish_monotonic_ns": finished,
            "headers_ms": headers_ms, "first_log_payload_ms": first_payload_ms,
            "last_payload_ms": last_payload_ms, "complete_ms": (finished - started) / 1e6,
            "client_cpu_ms": (time.process_time_ns() - cpu_start) / 1e6,
            "received_wire_bytes": wire_bytes, "received_wire_sha256": observed_hash,
            "receive_calls": receive_calls,
            "verification": "exact complete multiplex stream SHA-256 and byte count against independent oracle",
        }
        if success:
            result["verified"] = {key: value for key, value in expected.items() if key not in ("wire_sha256", "wire_bytes")}
        else:
            result["error"] = "response differs from independently generated complete wire stream"
            result["expected"] = expected
        pipe.send(result)
    except BaseException as error:
        pipe.send({"success": False, "error": f"{type(error).__name__}: {error}"})
    finally:
        if inherited_client is not None:
            inherited_client.close()
        pipe.close()


def start_server(binary: Path, root: Path, sock: Path, log: Path,
                 args: argparse.Namespace, inherited_fds: tuple[int, ...] = (),
                 readiness: socket.socket | None = None) -> tuple[subprocess.Popen[Any], float, Any]:
    env = dict(os.environ, FAST_DOCKER_ROOT=str(root))
    env.pop("FAST_DOCKER_BENCH_FDS", None)
    env.pop("FAST_DOCKER_BENCH_SOCKET", None)
    if args.test_server:
        if args.socketpair:
            env["FAST_DOCKER_BENCH_FDS"] = ",".join(str(fd) for fd in inherited_fds)
        else:
            env["FAST_DOCKER_BENCH_SOCKET"] = str(sock)
        command = [str(binary), "--exact", TEST_NAME, "--ignored", "--nocapture", "--test-threads=1"]
    else:
        command = [str(binary), "system", "service", "--socket", str(sock)]
    log_handle = log.open("wb")
    started = time.perf_counter_ns()
    process = None
    deadline = time.monotonic() + args.timeout
    def server_limits() -> None:
        # Only the new server process is changed; clients and the harness keep
        # their original limit. Popen runs before client worker processes start.
        _, hard = resource.getrlimit(resource.RLIMIT_NOFILE)
        resource.setrlimit(resource.RLIMIT_NOFILE, (args.server_nofile, hard))
    try:
        process = subprocess.Popen(command, env=env, stdout=log_handle, stderr=subprocess.STDOUT,
                                   pass_fds=inherited_fds,
                                   preexec_fn=server_limits if args.server_nofile is not None else None)
        if readiness is not None:
            readiness.settimeout(0.25)
            readiness.sendall(b"GET /_ping HTTP/1.1\r\nHost: localhost\r\n\r\n")
        while time.monotonic() < deadline:
            if process.poll() is not None:
                raise RuntimeError(f"server exited with {process.returncode}: {log.read_text(errors='replace')[-4000:]}")
            try:
                if readiness is not None:
                    response = readiness.recv(4096)
                    if response.startswith(b"HTTP/1.1 200"):
                        return process, (time.perf_counter_ns() - started) / 1e6, log_handle
                    if not response:
                        raise RuntimeError("socketpair readiness connection closed before a successful ping")
                    raise RuntimeError(f"unexpected readiness response: {response[:512]!r}")
                with socket.socket(socket.AF_UNIX, socket.SOCK_STREAM) as ping:
                    ping.settimeout(0.25)
                    ping.connect(str(sock))
                    ping.sendall(b"GET /_ping HTTP/1.1\r\nHost: localhost\r\n\r\n")
                    if ping.recv(4096).startswith(b"HTTP/1.1 200"):
                        return process, (time.perf_counter_ns() - started) / 1e6, log_handle
            except (FileNotFoundError, ConnectionRefusedError, socket.timeout):
                pass
            time.sleep(0.005)
        raise RuntimeError("server readiness timeout")
    except BaseException:
        if process is not None:
            stop_server(process)
        log_handle.close()
        raise


def stop_server(process: subprocess.Popen[Any]) -> None:
    if process.poll() is None:
        process.terminate()
        try:
            process.wait(timeout=3)
        except subprocess.TimeoutExpired:
            process.kill()
            process.wait(timeout=3)


def run_trial(binary: Path, fixture: dict[str, Any], tail: Any, concurrency: int,
              work: Path, args: argparse.Namespace) -> dict[str, Any]:
    sock = work / "api.sock"
    if not args.socketpair and len(os.fsencode(sock)) >= 108:
        raise RuntimeError("Unix socket path is too long; use a shorter --work-dir")
    log = work / "server.log"
    condition_cache(fixture, args.cache)
    process = None
    log_handle = None
    socket_pairs: list[tuple[socket.socket, socket.socket]] = []
    clients: list[Any] = []
    pipes: list[Any] = []
    context = mp.get_context("fork")
    barrier = context.Barrier(concurrency + 1)
    try:
        if args.socketpair:
            for _ in range(concurrency + 1):
                socket_pairs.append(socket.socketpair())
        server_fds = tuple(pair[1].fileno() for pair in socket_pairs)
        process, startup_ms, log_handle = start_server(
            binary, Path(fixture["root"]), sock, log, args,
            inherited_fds=server_fds, readiness=socket_pairs[0][0] if socket_pairs else None)
        # Only the server process may retain the server ends. Keeping a parent's
        # copy would prevent client EOF after a production connection completes.
        for _, server_end in socket_pairs:
            server_end.close()
        if socket_pairs:
            socket_pairs[0][0].close()
        client_fds = tuple(pair[0].fileno() for pair in socket_pairs[1:])
        for index in range(concurrency):
            parent_pipe, child_pipe = context.Pipe(duplex=False)
            inherited_args = (client_fds[index], client_fds) if socket_pairs else ()
            client = context.Process(target=receive_logs,
                                     args=(str(sock), request_path(fixture, tail, args),
                                           fixture["oracles"][str(tail)], args.timeout, barrier, child_pipe,
                                           *inherited_args))
            try:
                client.start()
            except BaseException:
                parent_pipe.close()
                child_pipe.close()
                raise
            child_pipe.close()
            clients.append(client)
            pipes.append(parent_pipe)
        for client_end, _ in socket_pairs[1:]:
            client_end.close()
        for pipe in pipes:
            if not pipe.poll(args.timeout) or pipe.recv() != {"ready": True}:
                raise RuntimeError("client initialization failed")
        before = proc_metrics(process.pid)
        barrier.wait(timeout=args.timeout)
        responses = []
        for pipe in pipes:
            if not pipe.poll(args.timeout):
                raise RuntimeError("client response timeout")
            responses.append(pipe.recv())
        after = proc_metrics(process.pid)
        success = all(response.get("success") for response in responses)
        result: dict[str, Any] = {
            "success": success, "startup_ms": startup_ms, "server_before": before, "server_after": after,
            "server_cpu_ms": (after["cpu_seconds"] - before["cpu_seconds"]) * 1000,
            "server_peak_rss_bytes": after.get("VmHWM_bytes"),
            "server_rchar_delta": metric_delta(before, after, "rchar"),
            "server_read_bytes_delta": metric_delta(before, after, "read_bytes"),
            "server_write_bytes_delta": metric_delta(before, after, "write_bytes"),
            "responses": responses,
        }
        if success:
            wave_ns = max(r["finish_monotonic_ns"] for r in responses) - min(r["start_monotonic_ns"] for r in responses)
            result["wave_ms"] = wave_ns / 1e6
            result["correct_requests_per_second"] = concurrency / (wave_ns / 1e9)
            result["correct_log_records_per_second"] = concurrency * fixture["oracles"][str(tail)]["records"] / (wave_ns / 1e9)
        return result
    finally:
        for client in clients:
            client.join(timeout=1)
            if client.is_alive():
                client.terminate()
                client.join(timeout=3)
            client.close()
        for pipe in pipes:
            pipe.close()
        if process is not None:
            stop_server(process)
        if log_handle is not None:
            log_handle.close()
        for pair in socket_pairs:
            for endpoint in pair:
                endpoint.close()


def trial_order(trials: int, candidate: bool) -> list[str]:
    if not candidate:
        return ["baseline"] * trials
    # Each block ABBA yields two samples per binary; an odd final pair is AB.
    order = []
    for index in range(trials):
        order.extend(("baseline", "candidate") if index % 2 == 0 else ("candidate", "baseline"))
    return order


def summarize(results: list[dict[str, Any]]) -> list[dict[str, Any]]:
    groups: dict[tuple[Any, ...], list[dict[str, Any]]] = {}
    for result in results:
        key = (result["variant"], result["rows"], result["tail"], result["concurrency"])
        groups.setdefault(key, []).append(result)
    summaries = []
    for (variant, rows, tail, concurrency), samples in groups.items():
        summary: dict[str, Any] = {"variant": variant, "rows": rows, "tail": tail, "concurrency": concurrency,
                                   "trials": len(samples), "failed_trials": sum(not r.get("success") for r in samples)}
        for metric in ("startup_ms", "server_cpu_ms", "server_peak_rss_bytes", "server_rchar_delta", "wave_ms"):
            values = [r[metric] for r in samples if r.get("success") and r.get(metric) is not None]
            if values:
                summary[metric] = {"median": statistics.median(values), "min": min(values), "max": max(values), "n": len(values)}
        for metric in ("first_log_payload_ms", "complete_ms", "client_cpu_ms"):
            values = [response[metric] for r in samples if r.get("success") for response in r["responses"] if response.get(metric) is not None]
            if values:
                summary[metric] = {"median": statistics.median(values), "min": min(values), "max": max(values), "n": len(values)}
        summaries.append(summary)
    return summaries


def save_report(path: Path, report: dict[str, Any]) -> None:
    report["summary"] = summarize(report["results"])
    temporary = path.with_suffix(path.suffix + ".tmp")
    temporary.write_text(json.dumps(report, indent=2, ensure_ascii=False) + "\n")
    temporary.replace(path)


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    parser.add_argument("--baseline", type=Path, required=True)
    parser.add_argument("--candidate", type=Path)
    parser.add_argument("--test-server", action="store_true", help="use ignored api::serve test driver instead of production CLI startup")
    parser.add_argument("--socketpair", action="store_true", help="with --test-server, use preconnected anonymous sockets and Compose's production serve_stream path; excludes listen/connect")
    parser.add_argument("--rows", type=comma_values, default=[10_000, 500_000, 2_000_000])
    parser.add_argument("--tails", type=lambda x: comma_values(x, True), default=[100, "all"])
    parser.add_argument("--concurrency", type=comma_values, default=[1], help="comma-separated simultaneous readers; use 1,4 for saturation comparison")
    parser.add_argument("--trials", type=int, default=2, help="trials per binary/scenario; paired order is ABBA, repeated")
    parser.add_argument("--rotations", type=int, default=3, help="rotated files in addition to the active file (0..99)")
    parser.add_argument("--cache", choices=("warm", "as-is", "evict-advisory"), default="warm")
    parser.add_argument("--stream", choices=("both", "stdout", "stderr"), default="both")
    parser.add_argument("--since", type=float, help="Engine API seconds since epoch; applied after tail")
    parser.add_argument("--until", type=float, help="Engine API seconds since epoch; applied after tail")
    parser.add_argument("--timestamps", action="store_true")
    parser.add_argument("--details", action="store_true")
    parser.add_argument("--timeout", type=float, default=180.0)
    parser.add_argument("--server-nofile", type=int, help="set only the server's soft RLIMIT_NOFILE for descriptor-pressure validation")
    parser.add_argument("--output", type=Path, required=True, help="raw JSON report, atomically updated after every trial")
    parser.add_argument("--work-dir", type=Path, default=Path.cwd(), help="parent for a new isolated temporary fixture directory")
    parser.add_argument("--keep-fixtures", action="store_true")
    parser.add_argument("--baseline-revision", default=None)
    parser.add_argument("--candidate-revision", default=None)
    parser.add_argument("--build-label", default=None, help="record the exact shared build command/settings; not independently verified")
    args = parser.parse_args()
    if sys.platform != "linux":
        parser.error("Linux is required for the actual Engine API and /proc resource measurements")
    if args.socketpair and not args.test_server:
        parser.error("--socketpair requires --test-server")
    if args.trials < 1 or not 0 <= args.rotations <= 99 or args.timeout <= 0:
        parser.error("trials/timeout must be positive and rotations must be in 0..99")
    if args.server_nofile is not None and args.server_nofile < 16:
        parser.error("server-nofile must be at least 16 for the API transport and test harness")
    binaries = {"baseline": args.baseline.resolve()}
    if args.candidate:
        binaries["candidate"] = args.candidate.resolve()
    for path in binaries.values():
        if not path.is_file() or not os.access(path, os.X_OK):
            parser.error(f"not an executable: {path}")
    args.output = args.output.resolve()
    args.output.parent.mkdir(parents=True, exist_ok=True)
    if args.output.exists():
        parser.error(f"refusing to overwrite an existing report: {args.output}")
    work = Path(tempfile.mkdtemp(prefix="flb-", dir=args.work_dir.resolve()))
    (work / "benchmark-owned").write_text("scripts/bench_logs.py fixture directory\n")
    report: dict[str, Any] = {
        "schema_version": SCHEMA_VERSION, "started_utc": dt.datetime.now(dt.timezone.utc).isoformat(),
        "command": sys.argv, "script_sha256": sha_file(Path(__file__)),
        "git_head_at_execution": command_output(["git", "rev-parse", "HEAD"]),
        "git_status_at_execution": command_output(["git", "status", "--short"]),
        "environment": host_info(work),
        "configuration": {key: str(value) if isinstance(value, Path) else value for key, value in vars(args).items()},
        "binaries": {variant: {"path": str(path), "sha256": sha_file(path), "bytes": path.stat().st_size,
                                 "source_revision_user_supplied": getattr(args, f"{variant}_revision")}
                     for variant, path in binaries.items()},
        "scope": {
            "request": "request send on preconnected socketpair through production HTTP routing, container metadata, all requested log payload, and EOF" if args.socketpair else "client connect through HTTP routing, container metadata, all requested log payload, and EOF",
            "first_log_payload": "first received byte after HTTP headers and the first 8-byte multiplex header",
            "server": "production serve_stream/server_state through preconnected socketpairs, the same path as Compose; excludes listen/connect and main/CLI/rootless initialization" if args.socketpair else "production api::serve via ignored Rust test; excludes main/CLI/rootless setup" if args.test_server else "production fast-docker system service",
            "startup": "separately measured process spawn to successful API ping; includes readiness polling resolution up to 5 ms",
            "resource": "fresh server process per trial; /proc process CPU and I/O deltas; lifetime VmHWM after verified responses",
            "load": "closed batch: all readers ready before shared barrier; one preconnected anonymous Unix socketpair per request" if args.socketpair else "closed batch: all readers ready before shared barrier; fresh Unix connection per request",
            "validation": "whole-wire SHA-256 and exact wire size prove all generated frame/stream/order/content/count expectations",
            "build_configuration": "user-supplied shared label, not independently verified" if args.build_label else "unverified: supply --build-label and retain build logs",
            "warmup": "no log-request warmup; readiness ping only; process/code-cache effects not equivalent to machine cold startup",
            "cache": {"warm": "each log file fully read before each trial; page-cache warm; equal conditioning for both variants",
                      "as-is": "no conditioning; generated files initially cached; OS page cache uncontrolled",
                      "evict-advisory": "fsync then POSIX_FADV_DONTNEED per owned file before each trial, outside request timing; advisory only, check server read_bytes for observed storage reads"}[args.cache],
            "filesystem_limit": "filesystem type and mount recorded in environment; warm-cache results do not establish cold-storage latency; read_bytes is guest/kernel accounting, not a guarantee about host or device caches",
            "statistics": "all raw samples retained; median/min/max only; concurrent response samples share a trial and are not independent",
        },
        "work_directory": str(work), "fixtures": [], "results": [], "errors": [], "completed": False,
    }
    save_report(args.output, report)
    try:
        for rows in args.rows:
            print(f"Generating {rows:,} deterministic log records", file=sys.stderr, flush=True)
            fixture = make_fixture(work / f"root-{rows}", rows, args)
            report["fixtures"].append(fixture)
            save_report(args.output, report)
            for tail in args.tails:
                for concurrency in args.concurrency:
                    for order_index, variant in enumerate(trial_order(args.trials, bool(args.candidate))):
                        result = {"variant": variant, "rows": rows, "tail": tail, "concurrency": concurrency,
                                  "order_index": order_index, "cache": args.cache}
                        print(f"{variant}: rows={rows} tail={tail} readers={concurrency} order={order_index}", file=sys.stderr, flush=True)
                        try:
                            result.update(run_trial(binaries[variant], fixture, tail, concurrency, work, args))
                        except Exception as error:
                            result.update(success=False, error=f"{type(error).__name__}: {error}")
                            server_log = work / "server.log"
                            if server_log.exists():
                                result["server_log"] = server_log.read_text(errors="replace")[-8000:]
                        report["results"].append(result)
                        save_report(args.output, report)
                        if not result["success"]:
                            raise RuntimeError("trial failed; no failed or incomplete request is counted as successful throughput")
            if not args.keep_fixtures:
                # This directory was created by this invocation; never operate on
                # the user's existing FAST_DOCKER_ROOT or arbitrary supplied roots.
                shutil.rmtree(fixture["root"])
        report["completed"] = True
        return 0
    except (Exception, KeyboardInterrupt) as error:
        report["errors"].append(f"{type(error).__name__}: {error}")
        print(report["errors"][-1], file=sys.stderr)
        return 1
    finally:
        report["finished_utc"] = dt.datetime.now(dt.timezone.utc).isoformat()
        report["fixtures_retained"] = args.keep_fixtures
        save_report(args.output, report)
        if not args.keep_fixtures:
            shutil.rmtree(work)


if __name__ == "__main__":
    raise SystemExit(main())
