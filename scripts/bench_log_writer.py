#!/usr/bin/env python3
"""Compare the real LogWriter with identical fixed-width stdin payloads.

Build both test executables with identical settings and the ignored driver
logs::tests::writer_benchmark, then run:
  python3 scripts/bench_log_writer.py --baseline /path/before-test \
      --candidate /path/after-test --output results/log-writer.json

This measures a stdin pipe feeding LogWriter, not container stdout end to end.
All input is consumed before completion; every record retained by the configured
rotation policy is independently verified after timing. No fsync is added.
"""

from __future__ import annotations

import argparse
import datetime as dt
import hashlib
import json
import os
from pathlib import Path
import re
import shutil
import signal
import statistics
import subprocess
import sys
import tempfile
import time
from typing import Any

sys.dont_write_bytecode = True
from bench_logs import command_output, host_info, sha_file, trial_order


TEST_NAME = "logs::tests::writer_benchmark"
RESULT_MARKER = "FAST_DOCKER_WRITER_RESULT "
LINE_BYTES = 128
CHUNK_BYTES = 64 * 1024
TIME_PATTERN = re.compile(r"\d{4}-\d{2}-\d{2}T\d{2}:\d{2}:\d{2}\.\d{9}Z\Z")


def integer_list(value: str) -> list[int]:
    try:
        return list(dict.fromkeys(int(item) for item in value.split(",")))
    except ValueError as error:
        raise argparse.ArgumentTypeError("expected comma-separated integers") from error


def input_line(index: int) -> bytes:
    message = "request completed ASCII" if index % 2 == 0 else "要求完了 日本語"
    body = f"row={index:09d} {message}".encode()
    if len(body) > LINE_BYTES - 1:
        raise ValueError("row cannot fit the fixed-width fixture")
    return body.ljust(LINE_BYTES - 1, b" ") + b"\n"


def json_record_bytes() -> int:
    def size(index: int) -> int:
        record = {"log": input_line(index).decode(), "stream": "stdout", "time": "2026-01-01T00:00:00.000000000Z"}
        return len((json.dumps(record, ensure_ascii=False, separators=(",", ":")) + "\n").encode())
    assert size(0) == size(1), "ASCII and Unicode records must have identical encoded size"
    return size(0)


def generate_input(path: Path, rows: int) -> dict[str, Any]:
    digest = hashlib.sha256()
    buffer = bytearray()
    with path.open("wb") as output:
        for index in range(rows):
            buffer.extend(input_line(index))
            if len(buffer) >= 1024 * 1024:
                output.write(buffer)
                digest.update(buffer)
                buffer.clear()
        if buffer:
            output.write(buffer)
            digest.update(buffer)
    return {"generator_version": 1, "rows": rows, "line_bytes": LINE_BYTES,
            "input_bytes": rows * LINE_BYTES, "input_sha256": digest.hexdigest(),
            "json_record_bytes": json_record_bytes(),
            "distribution": "alternating ASCII/Japanese; fixed-width nine-digit row index; ASCII space padding; one newline per record"}


def retained_ranges(rows: int, max_size: int, max_file: int, record_bytes: int) -> list[tuple[int, int, int]]:
    if max_size == 0:
        return [(0, 0, rows)]
    # LogWriter rotates after emitting the record that reaches/exceeds max_size.
    capacity = (max_size + record_bytes - 1) // record_bytes
    rotations, remaining = divmod(rows, capacity)
    old_count = min(rotations, max_file - 1)
    ranges = [(suffix, (rotations - suffix) * capacity, (rotations - suffix + 1) * capacity)
              for suffix in range(old_count, 0, -1)]
    ranges.append((0, rows - remaining, rows))
    return ranges


def verify_retained(log_path: Path, fixture: dict[str, Any], max_size: int, max_file: int) -> dict[str, Any]:
    ranges = retained_ranges(fixture["rows"], max_size, max_file, fixture["json_record_bytes"])
    expected_names = {log_path.name + (f".{suffix}" if suffix else "") for suffix, _, _ in ranges}
    actual_names = {path.name for path in log_path.parent.iterdir()}
    if actual_names != expected_names:
        raise AssertionError(f"wrong retained files or leftover temporary files: expected={sorted(expected_names)}, actual={sorted(actual_names)}")
    observed_hash = hashlib.sha256()
    expected_hash = hashlib.sha256()
    files = []
    retained_rows = 0
    for suffix, start, end in ranges:
        path = Path(f"{log_path}.{suffix}") if suffix else log_path
        expected_bytes = (end - start) * fixture["json_record_bytes"]
        if path.stat().st_size != expected_bytes:
            raise AssertionError(f"{path.name}: size={path.stat().st_size}, expected={expected_bytes}")
        observed_count = 0
        record_hash = hashlib.sha256()
        first_time = last_time = None
        with path.open("rb") as source:
            for index, encoded in enumerate(source, start):
                if index >= end or not encoded.endswith(b"\n"):
                    raise AssertionError(f"{path.name}: extra or incomplete JSON record")
                record = json.loads(encoded)
                if set(record) != {"log", "stream", "time"} or record["stream"] != "stdout":
                    raise AssertionError(f"{path.name}: unexpected json-file record shape or stream")
                timestamp = record["time"]
                if not isinstance(timestamp, str) or not TIME_PATTERN.fullmatch(timestamp):
                    raise AssertionError(f"{path.name}: invalid nanosecond RFC3339 timestamp")
                dt.datetime.fromisoformat(timestamp.replace("Z", "+00:00"))
                payload = record["log"].encode()
                expected = input_line(index)
                if payload != expected:
                    raise AssertionError(f"{path.name}: payload mismatch at logical row {index}")
                observed_hash.update(payload)
                expected_hash.update(expected)
                record_hash.update(encoded)
                observed_count += 1
                if first_time is None:
                    first_time = timestamp
                last_time = timestamp
        if observed_count != end - start:
            raise AssertionError(f"{path.name}: records={observed_count}, expected={end - start}")
        retained_rows += observed_count
        files.append({"name": path.name, "start_row_inclusive": start, "end_row_exclusive": end,
                      "rows": observed_count, "bytes": expected_bytes, "file_sha256": record_hash.hexdigest(),
                      "first_timestamp": first_time, "last_timestamp": last_time})
    if observed_hash.digest() != expected_hash.digest():
        raise AssertionError("retained payload SHA-256 mismatch")
    return {"success": True, "retained_rows": retained_rows,
            "discarded_rows_by_policy": fixture["rows"] - retained_rows,
            "retained_payload_bytes": retained_rows * LINE_BYTES,
            "retained_payload_sha256": observed_hash.hexdigest(), "files": files,
            "method": "every retained row checked against its exact logical index and payload; full JSON shape, timestamp parseability, file sizes, file set, ordering and payload digest checked"}


def io_fields(text: str | None) -> dict[str, int]:
    if text is None:
        return {}
    return {key: int(value.strip()) for line in text.splitlines() for key, _, value in [line.partition(":")]}


def vm_hwm_bytes(text: str | None) -> int | None:
    if text is not None:
        for line in text.splitlines():
            if line.startswith("VmHWM:"):
                fields = line.split()
                if len(fields) != 3 or fields[2] != "kB":
                    raise ValueError("unexpected VmHWM units in /proc/self/status")
                return int(fields[1]) * 1024
    return None


def timeout_handler(_signum: int, _frame: Any) -> None:
    raise TimeoutError("writer process exceeded the configured whole-trial timeout")


def run_writer(binary: Path, fixture_path: Path, fixture: dict[str, Any], trial_dir: Path,
               max_size: int, max_file: int, timeout: float) -> dict[str, Any]:
    log_dir = trial_dir / "logs"
    log_dir.mkdir(parents=True)
    log_path = log_dir / "output.log"
    driver_log = trial_dir / "driver.log"
    env = dict(os.environ,
               FAST_DOCKER_BENCH_WRITER_PATH=str(log_path),
               FAST_DOCKER_BENCH_WRITER_ROWS=str(fixture["rows"]),
               FAST_DOCKER_BENCH_WRITER_MAX_SIZE=str(max_size),
               FAST_DOCKER_BENCH_WRITER_MAX_FILE=str(max_file))
    command = [str(binary), "--exact", TEST_NAME, "--ignored", "--nocapture", "--test-threads=1"]
    # Warm the immutable input identically before each variant. Output files are
    # always new; there is no retained data from another trial.
    with fixture_path.open("rb") as source:
        while source.read(1024 * 1024):
            pass
    process = None
    usage = None
    status = None
    error = None
    input_sent = 0
    previous_handler = signal.signal(signal.SIGALRM, timeout_handler)
    started = time.perf_counter_ns()
    feeder_cpu_started = time.process_time_ns()
    signal.setitimer(signal.ITIMER_REAL, timeout)
    try:
        with driver_log.open("wb") as output:
            process = subprocess.Popen(command, stdin=subprocess.PIPE, stdout=output, stderr=subprocess.STDOUT,
                                       env=env, bufsize=0)
            assert process.stdin is not None
            with fixture_path.open("rb") as source:
                while chunk := source.read(CHUNK_BYTES):
                    view = memoryview(chunk)
                    while view:
                        count = os.write(process.stdin.fileno(), view)
                        input_sent += count
                        view = view[count:]
            process.stdin.close()
            _, status, usage = os.wait4(process.pid, 0)
            process.returncode = os.waitstatus_to_exitcode(status)
    except Exception as caught:
        error = f"{type(caught).__name__}: {caught}"
    finally:
        signal.setitimer(signal.ITIMER_REAL, 0)
        signal.signal(signal.SIGALRM, previous_handler)
        if process is not None:
            if process.stdin is not None and not process.stdin.closed:
                process.stdin.close()
            if process.returncode is None:
                # Popen.kill() first polls and can reap an already exited child,
                # which would lose the wait4 resource result on a failure path.
                try:
                    os.kill(process.pid, signal.SIGKILL)
                except ProcessLookupError:
                    pass
                _, status, usage = os.wait4(process.pid, 0)
                process.returncode = os.waitstatus_to_exitcode(status)
    finished = time.perf_counter_ns()
    result: dict[str, Any] = {
        "success": False, "wall_ms": (finished - started) / 1e6,
        "feeder_cpu_ms": (time.process_time_ns() - feeder_cpu_started) / 1e6,
        "input_sent_bytes": input_sent, "returncode": process.returncode if process else None,
        "cpu_ms": (usage.ru_utime + usage.ru_stime) * 1000 if usage else None,
        "user_cpu_ms": usage.ru_utime * 1000 if usage else None,
        "system_cpu_ms": usage.ru_stime * 1000 if usage else None,
        "peak_rss_bytes": usage.ru_maxrss * 1024 if usage else None,
        "filesystem_input_blocks": usage.ru_inblock if usage else None,
        "filesystem_output_blocks": usage.ru_oublock if usage else None,
    }
    text = driver_log.read_text(errors="replace") if driver_log.exists() else ""
    try:
        if error is not None or result["returncode"] != 0:
            raise RuntimeError(error or f"writer exited with code {result['returncode']}")
        records = [json.loads(line.split(RESULT_MARKER, 1)[1]) for line in text.splitlines() if RESULT_MARKER in line]
        if len(records) != 1:
            raise AssertionError(f"expected one writer result record, found {len(records)}")
        driver = records[0]
        if driver["input_rows"] != fixture["rows"] or driver["input_bytes"] != fixture["input_bytes"] or input_sent != fixture["input_bytes"]:
            raise AssertionError("writer did not consume exactly the full fixed input")
        before, after = io_fields(driver["io_before"]), io_fields(driver["io_after"])
        result["writer_ms"] = driver["writer_elapsed_ns"] / 1e6
        result["writer_status_after"] = driver.get("status_after")
        result["writer_vm_hwm_bytes"] = vm_hwm_bytes(driver.get("status_after"))
        result["io_before"], result["io_after"] = before, after
        result["io_delta"] = {key: after[key] - before[key] if key in before and key in after else None
                              for key in ("rchar", "wchar", "syscr", "syscw", "read_bytes", "write_bytes")}
        result["verification"] = verify_retained(log_path, fixture, max_size, max_file)
        result["success"] = True
        result["correct_input_rows_per_second"] = fixture["rows"] / (result["wall_ms"] / 1000)
    except Exception as caught:
        result["error"] = f"{type(caught).__name__}: {caught}"
        result["driver_output_tail"] = text[-4000:]
    return result


def summarize(results: list[dict[str, Any]]) -> list[dict[str, Any]]:
    groups: dict[tuple[Any, ...], list[dict[str, Any]]] = {}
    for result in results:
        groups.setdefault((result["variant"], result["max_size"], result["max_file"]), []).append(result)
    output = []
    for (variant, max_size, max_file), samples in groups.items():
        summary: dict[str, Any] = {"variant": variant, "max_size": max_size, "max_file": max_file,
                                   "trials": len(samples), "failed_trials": sum(not item["success"] for item in samples)}
        for key in ("wall_ms", "writer_ms", "cpu_ms", "writer_vm_hwm_bytes", "peak_rss_bytes", "feeder_cpu_ms"):
            values = [sample[key] for sample in samples if sample["success"] and sample.get(key) is not None]
            if values:
                summary[key] = {"median": statistics.median(values), "min": min(values), "max": max(values), "n": len(values)}
        output.append(summary)
    return output


def save_report(path: Path, report: dict[str, Any]) -> None:
    report["summary"] = summarize(report["results"])
    temporary = path.with_suffix(path.suffix + ".tmp")
    temporary.write_text(json.dumps(report, indent=2, ensure_ascii=False) + "\n")
    temporary.replace(path)


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    parser.add_argument("--baseline", type=Path, required=True)
    parser.add_argument("--candidate", type=Path)
    parser.add_argument("--rows", type=int, default=500_000)
    parser.add_argument("--max-sizes", type=integer_list, default=[0, 10 * 1024 * 1024])
    parser.add_argument("--max-files", type=integer_list, default=[1, 3])
    parser.add_argument("--trials", type=int, default=4, help="trials per binary/configuration; paired ABBA ordering")
    parser.add_argument("--timeout", type=float, default=180)
    parser.add_argument("--output", type=Path, required=True)
    parser.add_argument("--work-dir", type=Path, default=Path.cwd())
    parser.add_argument("--baseline-revision")
    parser.add_argument("--candidate-revision")
    parser.add_argument("--build-label", help="record identical build settings; user-supplied, not independently verified")
    args = parser.parse_args()
    if sys.platform != "linux":
        parser.error("Linux is required for wait4 resource units and /proc I/O counters")
    if not 1 <= args.rows <= 999_999_999 or args.trials < 1 or args.timeout <= 0:
        parser.error("rows must fit nine digits; rows/trials/timeout must be positive")
    if any(value < 0 for value in args.max_sizes) or any(value < 1 for value in args.max_files):
        parser.error("max sizes must be nonnegative and max files must be positive")
    binaries = {"baseline": args.baseline.resolve()}
    if args.candidate:
        binaries["candidate"] = args.candidate.resolve()
    for path in binaries.values():
        if not path.is_file() or not os.access(path, os.X_OK):
            parser.error(f"not an executable: {path}")
    args.output = args.output.resolve()
    if args.output.exists():
        parser.error(f"refusing to overwrite an existing report: {args.output}")
    args.output.parent.mkdir(parents=True, exist_ok=True)
    work = Path(tempfile.mkdtemp(prefix="flw-", dir=args.work_dir.resolve()))
    report: dict[str, Any] = {
        "schema_version": 1, "started_utc": dt.datetime.now(dt.timezone.utc).isoformat(),
        "command": sys.argv, "script_sha256": sha_file(Path(__file__)),
        "shared_helpers_sha256": sha_file(Path(__file__).with_name("bench_logs.py")),
        "git_head_at_execution": command_output(["git", "rev-parse", "HEAD"]),
        "git_status_at_execution": command_output(["git", "status", "--short"]),
        "environment": host_info(work),
        "configuration": {key: str(value) if isinstance(value, Path) else value for key, value in vars(args).items()},
        "binaries": {name: {"path": str(path), "sha256": sha_file(path), "bytes": path.stat().st_size,
                            "source_revision_user_supplied": getattr(args, f"{name}_revision")}
                     for name, path in binaries.items()},
        "scope": {
            "workload": "one sequential stdin pipe feeds the real LogWriter in deterministic 64 KiB calls, followed by flush/drop; not container stdout or logging end to end",
            "wall": "process spawn, full fixed input send, writer completion, and process exit; retained-output validation happens afterwards",
            "writer_time": "driver Instant from opening LogWriter through stdin drain, write, flush and drop; includes any input-pipe waiting",
            "cpu_rss": "wait4 process user/system CPU; peak_rss_bytes is lifetime ru_maxrss and may include inherited pre-exec memory; writer_vm_hwm_bytes is the driver's post-exec /proc/self/status VmHWM after writing; feeder CPU reported separately",
            "io": "driver /proc/self/io snapshots around writing; wait4 filesystem blocks also reported; no fsync is added",
            "cache": "same immutable generated input warmed before each trial; fresh empty output directory for every trial",
            "filesystem": "filesystem type and mount are measured in environment.filesystem and environment.mounts; writes are buffered and no fsync is added, so completion does not measure disk durability",
            "validation": "fixed encoded record size predicts exact rotation boundaries independently; every retained row/byte/order/file/timestamp is checked; discarded records follow the unchanged retention policy",
            "build_configuration": "user-supplied build label; retain matching build logs; not independently verified",
            "statistics": "all raw trials retained; ABBA order; median/min/max only, no tail percentile claims",
        },
        "results": [], "errors": [], "completed": False,
    }
    save_report(args.output, report)
    try:
        fixture_path = work / "input.txt"
        print(f"Generating {args.rows:,} fixed-width input lines", file=sys.stderr, flush=True)
        fixture = generate_input(fixture_path, args.rows)
        report["fixture"] = fixture
        save_report(args.output, report)
        serial = 0
        for max_size in args.max_sizes:
            for max_file in args.max_files:
                for order_index, variant in enumerate(trial_order(args.trials, bool(args.candidate))):
                    serial += 1
                    trial_dir = work / f"trial-{serial}"
                    print(f"{variant}: max_size={max_size} max_file={max_file} order={order_index}", file=sys.stderr, flush=True)
                    result = {"variant": variant, "max_size": max_size, "max_file": max_file, "order_index": order_index}
                    result.update(run_writer(binaries[variant], fixture_path, fixture, trial_dir, max_size, max_file, args.timeout))
                    report["results"].append(result)
                    save_report(args.output, report)
                    if not result["success"]:
                        raise RuntimeError("writer trial failed; incomplete or incorrect work is not counted as successful throughput")
                    shutil.rmtree(trial_dir)
        report["completed"] = True
        return 0
    except (Exception, KeyboardInterrupt) as error:
        report["errors"].append(f"{type(error).__name__}: {error}")
        print(report["errors"][-1], file=sys.stderr)
        return 1
    finally:
        report["finished_utc"] = dt.datetime.now(dt.timezone.utc).isoformat()
        save_report(args.output, report)
        shutil.rmtree(work)


if __name__ == "__main__":
    raise SystemExit(main())
