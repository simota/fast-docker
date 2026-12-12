#!/usr/bin/env python3
"""Run paired component benchmarks without mixing allocator instrumentation into timing.

The driver must implement ``--list`` and ``CASE ITERATIONS``. Its wall_ns and
cpu_ns cover the measured loop only; fixture setup and its two warmup operations
remain outside that loop. Reported percentiles describe repeated batch averages,
not the latency distribution of individual requests.
"""

from __future__ import annotations

import argparse
from contextlib import contextmanager
from datetime import datetime, timezone
import hashlib
import json
import math
import os
from pathlib import Path
import platform
import random
import shutil
import statistics
import subprocess
import sys
import tempfile
import time


BOOTSTRAP_DRAWS = 5000
MAX_ITERATIONS = 1_000_000
ALLOCATOR_METRICS = ("allocation_calls", "allocated_bytes", "peak_live_bytes", "end_live_bytes")
IO_COUNTERS = ("bytes_written", "write_all_calls", "write_calls", "flush_calls")
RESULT_COUNTERS = ("output_bytes", "errors", *IO_COUNTERS)


def utc_now():
    return datetime.now(timezone.utc).isoformat()


def sha256_file(path):
    digest = hashlib.sha256()
    with Path(path).open("rb") as stream:
        for block in iter(lambda: stream.read(1 << 20), b""):
            digest.update(block)
    return digest.hexdigest()


def percentile(values, quantile):
    ordered = sorted(values)
    position = (len(ordered) - 1) * quantile
    lower = math.floor(position)
    upper = math.ceil(position)
    return ordered[lower] + (ordered[upper] - ordered[lower]) * (position - lower)


def summarize(values):
    return {
        "n": len(values), "mean": statistics.fmean(values),
        "p50": percentile(values, 0.50), "p95": percentile(values, 0.95),
        "p99": percentile(values, 0.99), "min": min(values), "max": max(values),
    }


def paired_ratio(baseline, candidate, seed):
    """Bootstrap pairs, estimating candidate mean / baseline mean (lower is better)."""
    total_baseline = sum(baseline)
    result = {
        "estimator": "candidate arithmetic mean / baseline arithmetic mean",
        "resampling": "paired indices with replacement",
        "bootstrap_draws": BOOTSTRAP_DRAWS, "seed": seed,
        "estimate": None, "ci95": None, "status": "undefined_zero_denominator",
    }
    if total_baseline <= 0:
        return result
    result["estimate"] = sum(candidate) / total_baseline
    rng = random.Random(seed)
    count = len(baseline)
    samples = []
    for _ in range(BOOTSTRAP_DRAWS):
        indices = [rng.randrange(count) for _ in range(count)]
        denominator = sum(baseline[i] for i in indices)
        if denominator <= 0:
            result["status"] = "undefined_bootstrap_zero_denominator"
            return result
        samples.append(sum(candidate[i] for i in indices) / denominator)
    lower, upper = percentile(samples, 0.025), percentile(samples, 0.975)
    result["ci95"] = [lower, upper]
    if upper < 1:
        result["status"] = "improvement"
    elif lower > 1:
        result["status"] = "regression"
    else:
        result["status"] = "unresolved-no-detected-change"
    return result


def command_record(command, timeout):
    started = time.perf_counter_ns()
    argv = [str(arg) for arg in command]
    try:
        completed = subprocess.run(
            argv, stdin=subprocess.DEVNULL,
            capture_output=True, text=True, timeout=timeout, check=False,
        )
        record = {"returncode": completed.returncode, "stdout": completed.stdout, "stderr": completed.stderr}
    except subprocess.TimeoutExpired as error:
        text = lambda value: value.decode("utf-8", errors="replace") if isinstance(value, bytes) else value or ""
        record = {"returncode": None, "timed_out": True, "timeout_seconds": timeout, "stdout": text(error.stdout), "stderr": text(error.stderr)}
    record.update(command=argv, process_wall_ns=time.perf_counter_ns() - started)
    return record


def successful_json(record):
    if record.get("timed_out"):
        raise ValueError(f"driver timed out after {record['timeout_seconds']} seconds: {record['command']}")
    if record["returncode"] != 0:
        raise ValueError(f"driver failed ({record['returncode']}): {record['command']}")
    lines = record["stdout"].strip().splitlines()
    if len(lines) != 1:
        raise ValueError(f"expected one JSON line: {record['command']}")
    return json.loads(lines[0])


def list_cases(binary, timeout, records, executable_copy=None):
    record = command_record([binary, "--list"], timeout)
    if executable_copy is not None:
        record["executable_preparation"] = executable_copy
    records.append(record)
    cases = successful_json(record)
    if not isinstance(cases, list) or not cases or not all(isinstance(case, str) and case for case in cases):
        raise ValueError(f"invalid case list from {binary}")
    if len(set(cases)) != len(cases):
        raise ValueError(f"duplicate case names from {binary}")
    return cases


def run_sample(binary, case, iterations, timeout, instrumented, records, executable_copy=None):
    record = command_record([binary, case, iterations], timeout)
    if executable_copy is not None:
        record["executable_preparation"] = executable_copy
    records.append(record)
    value = successful_json(record)
    record["result"] = value
    if not isinstance(value, dict) or value.get("case") != case or value.get("iterations") != iterations:
        raise ValueError(f"driver returned a different case or iteration count: {record['command']}")
    for field in ("iterations", "wall_ns", "cpu_ns", "units", "checksum", "rss_kib", "hwm_kib"):
        if not isinstance(value.get(field), int) or isinstance(value[field], bool) or value[field] < 0:
            raise ValueError(f"invalid {field} in {record['command']}")
    if value["wall_ns"] <= 0:
        raise ValueError(f"zero wall clock sample in {record['command']}")
    if value.get("allocator_instrumented") is not instrumented:
        raise ValueError(f"incorrect allocator instrumentation flag in {record['command']}")
    if value.get("warmup_iterations") != 2:
        raise ValueError(f"unexpected warmup count in {record['command']}")
    if instrumented:
        for field in ALLOCATOR_METRICS:
            if not isinstance(value.get(field), int) or isinstance(value[field], bool) or value[field] < 0:
                raise ValueError(f"invalid allocator metric {field} in {record['command']}")
        if value["end_live_bytes"] != 0:
            raise ValueError(f"measured allocations remain live in {record['command']}")
    elif any(field in value for field in ALLOCATOR_METRICS):
        raise ValueError(f"timing driver unexpectedly includes allocator instrumentation: {binary}")
    for field in RESULT_COUNTERS:
        if not isinstance(value.get(field), int) or isinstance(value[field], bool) or value[field] < 0:
            raise ValueError(f"invalid result counter {field} in {record['command']}")
    return value


def check_equivalent(baseline, candidate):
    for field in ("case", "iterations", "units", "checksum", *RESULT_COUNTERS):
        if baseline.get(field) != candidate.get(field):
            raise ValueError(f"baseline/candidate mismatch for {baseline['case']}: {field}")


@contextmanager
def prepared_drivers(paths, expected_hashes, work, seed, scope):
    """Own one discovery/pilot copy or both copies of a timing/allocator pair."""
    if work is None:
        yield [(path, None) for path in paths]
        return
    from bench_services import prepared_round_executables

    copy_seed = int.from_bytes(hashlib.sha256(f"{seed}:{scope}".encode()).digest()[:8], "big")
    with prepared_round_executables(paths, work / "copies", True, copy_seed) as copies:
        for path, metadata in zip(paths, copies):
            if (metadata["source"]["path"] != str(path) or
                    any(metadata[name]["sha256"] != expected_hashes[path] for name in ("source", "destination"))):
                raise ValueError(f"prepared executable differs from recorded original: {path}")
            metadata.update(copy_scope=scope, copy_order_seed=copy_seed)
        yield [(Path(metadata["destination"]["path"]), metadata) for metadata in copies]


def choose_iterations(pilots, target_ns):
    per_operation = statistics.median(value["wall_ns"] / value["iterations"] for value in pilots)
    return min(MAX_ITERATIONS, max(1, round(target_ns / per_operation)))


def timing_metrics(sample):
    operations = sample["iterations"]
    return {
        "wall_ns_per_operation": sample["wall_ns"] / operations,
        "cpu_ns_per_operation": sample["cpu_ns"] / operations,
        "throughput_operations_per_second": operations * 1e9 / sample["wall_ns"],
        "driver_units_per_second": sample["units"] * 1e9 / sample["wall_ns"],
        "rss_kib": sample["rss_kib"], "hwm_kib": sample["hwm_kib"],
    }


def case_summary(case, seed):
    values = {side: [timing_metrics(pair[side]) for pair in case["timing_pairs"]] for side in ("baseline", "candidate")}
    metrics = values["baseline"][0].keys()
    case["timing_summary"] = {
        side: {metric: summarize([value[metric] for value in samples]) for metric in metrics}
        for side, samples in values.items()
    }
    ratios = {}
    for metric in ("wall_ns_per_operation", "cpu_ns_per_operation", "rss_kib", "hwm_kib"):
        case_seed = int.from_bytes(hashlib.sha256(f"{seed}:{case['case']}:{metric}".encode()).digest()[:8], "big")
        ratios[metric] = paired_ratio(
            [value[metric] for value in values["baseline"]],
            [value[metric] for value in values["candidate"]], case_seed,
        )
    case["paired_ratios_lower_is_better"] = ratios
    case["allocator_summary"] = {
        side: {metric: summarize([pair[side][metric] for pair in case["allocator_pairs"]]) for metric in ALLOCATOR_METRICS}
        for side in ("baseline", "candidate")
    }
    comparisons = {}
    for metric in ALLOCATOR_METRICS:
        before = [pair["baseline"][metric] for pair in case["allocator_pairs"]]
        after = [pair["candidate"][metric] for pair in case["allocator_pairs"]]
        consistent = len(set(before)) == 1 and len(set(after)) == 1
        comparisons[metric] = {
            "deterministic_across_three_samples": consistent,
            "candidate_minus_baseline": after[0] - before[0] if consistent else None,
            "status": ("improvement" if after[0] < before[0] else "regression" if after[0] > before[0] else "equal") if consistent else "variable-unresolved",
        }
    case["allocator_comparison"] = comparisons
    case["validation"] = {"checksum_and_units_match": True, "io_counters_match": True, "allocator_end_live_bytes_zero": True}


@contextmanager
def pinned_cpu(requested):
    info = {"requested_cpu": requested, "applied": False, "restored": False}
    if not hasattr(os, "sched_getaffinity") or not hasattr(os, "sched_setaffinity"):
        if requested is not None:
            raise ValueError("explicit CPU affinity is unsupported on this platform")
        info["reason"] = "CPU affinity unsupported on this platform"
        yield info
        return
    original = os.sched_getaffinity(0)
    selected = min(original) if requested is None else requested
    if selected not in original:
        raise ValueError(f"CPU {selected} is outside the permitted affinity {sorted(original)}")
    info.update(original_cpus=sorted(original), selected_cpu=selected)
    os.sched_setaffinity(0, {selected})
    info["applied"] = True
    try:
        yield info
    finally:
        os.sched_setaffinity(0, original)
        info["restored"] = True


def optional_text(path):
    try:
        return Path(path).read_text().strip()
    except (OSError, UnicodeError):
        return None


def environment_info(affinity):
    cpuinfo = optional_text("/proc/cpuinfo") or ""
    cpu_model = next((line.split(":", 1)[1].strip() for line in cpuinfo.splitlines() if line.startswith("model name")), None)
    rustc = shutil.which("rustc")
    info = {
        "platform": platform.platform(), "machine": platform.machine(),
        "python": sys.version, "logical_cpu_count": os.cpu_count(),
        "cpu_model": cpu_model, "affinity": affinity,
        "load_average_at_start": list(os.getloadavg()) if hasattr(os, "getloadavg") else None,
        "cpu_max": optional_text("/sys/fs/cgroup/cpu.max"),
        "memory_max": optional_text("/sys/fs/cgroup/memory.max"),
        "observed_rustc_in_path": None,
    }
    if rustc:
        try:
            info["observed_rustc_in_path"] = command_record([rustc, "--version", "--verbose"], 10)
        except (OSError, subprocess.TimeoutExpired) as error:
            info["observed_rustc_in_path"] = {"error": str(error)}
    cpu = affinity.get("selected_cpu")
    if cpu is not None:
        base = Path(f"/sys/devices/system/cpu/cpu{cpu}/cpufreq")
        info["cpu_scaling_governor"] = optional_text(base / "scaling_governor")
        info["cpu_scaling_cur_freq_khz_at_start"] = optional_text(base / "scaling_cur_freq")
    return info


def source_manifest(root):
    if root is None:
        return {"status": "not_provided"}
    root = root.resolve(strict=True)
    names = {"Cargo.toml", "Cargo.lock", "build.rs", ".cargo/config.toml"}
    for directory in ("src", "init"):
        names.update(str(path.relative_to(root)) for path in (root / directory).rglob("*.rs"))
    files = {name: sha256_file(root / name) for name in sorted(names) if (root / name).is_file()}
    info = {"root": str(root), "files_sha256": files}
    if shutil.which("git"):
        for key, args in (("git_head", ["rev-parse", "HEAD"]), ("git_status", ["status", "--porcelain=v1"])):
            record = command_record(["git", "-C", root, *args], 10)
            info[key] = record["stdout"].strip() if record["returncode"] == 0 else None
    return info


def write_json(path, value):
    path.parent.mkdir(parents=True, exist_ok=True)
    temporary = None
    try:
        with tempfile.NamedTemporaryFile("w", dir=path.parent, prefix=f".{path.name}.", delete=False) as stream:
            temporary = Path(stream.name)
            json.dump(value, stream, indent=2, allow_nan=False)
            stream.write("\n")
        os.replace(temporary, path)
    finally:
        if temporary is not None:
            temporary.unlink(missing_ok=True)


def arguments():
    parser = argparse.ArgumentParser(description=__doc__)
    for flag in ("baseline", "candidate", "baseline-alloc", "candidate-alloc"):
        parser.add_argument(f"--{flag}", type=Path, required=True)
    parser.add_argument("--output", type=Path, required=True)
    parser.add_argument("--fresh-executable", action="store_true", help="Use verified private executable copies; both copies survive each AB/BA pair")
    parser.add_argument("--tmpdir", type=Path, help="Parent for executable copies when --fresh-executable is enabled")
    parser.add_argument("--trials", type=int, default=30, help="paired timing trials per case (default: 30)")
    parser.add_argument("--target-ms", type=float, default=50, help="target batch time selected using three baseline pilots")
    parser.add_argument("--cases", help="optional comma-separated case names; empty-input cases are not filtered")
    parser.add_argument("--cpu", type=int, help="pin this runner and its child drivers to one permitted CPU; defaults to the lowest allowed CPU")
    parser.add_argument("--seed", type=int, default=20261209)
    parser.add_argument("--timeout", type=float, default=30, help="timeout in seconds for each driver subprocess")
    parser.add_argument("--baseline-source", type=Path, help="optional source root whose Rust inputs will be hashed")
    parser.add_argument("--candidate-source", type=Path, help="optional source root whose Rust inputs will be hashed")
    args = parser.parse_args()
    if args.trials < 2 or not math.isfinite(args.target_ms) or args.target_ms <= 0 or not math.isfinite(args.timeout) or args.timeout <= 0:
        parser.error("trials must be at least 2; target-ms and timeout must be finite and positive")
    return args


def main():
    args = arguments()
    result = {
        "schema_version": 1, "status": "running", "started_at_utc": utc_now(),
        "invocation": sys.argv, "runner_sha256": sha256_file(__file__),
        "methodology": {
            "timing_pairs_per_case": args.trials, "target_ms": args.target_ms,
            "pilot_runs": 3, "pilot_source": "baseline only; median per-operation cost chooses a common iteration count",
            "maximum_iterations": MAX_ITERATIONS, "driver_warmup_operations": 2,
            "trial_order": "alternating AB / BA", "case_order_seed": args.seed,
            "allocator_runs_per_side": 3, "allocator_iterations": 1,
            "allocator_timing_used_in_comparison": False,
            "fresh_executable": args.fresh_executable,
            "executable_preparation": ("List calls and each baseline pilot use one fresh copy; each timing/allocator AB/BA pair uses two distinct live copies retained through both launches. Copy/hash/fsync are parent-side work outside driver timing and allocator tracking; only timing-binary samples enter timing comparisons."
                                       if args.fresh_executable else "Original supplied executable inodes; no preparation"),
            "percentile_definition": "linear interpolation at (n - 1) * quantile",
            "percentile_scope": "distribution of repeated batch-average operation costs, not individual-request P50/P95/P99",
            "operation_definition": "one driver iteration; raw units also retained",
            "memory_scope": "rss_kib/hwm_kib include process setup, fixtures, expected-wire data, preflight, warmup and measured work; allocator live bytes cover only the measured operation",
            "allocator_scope": "requested allocation sizes; excludes allocator bookkeeping, size-class rounding and temporary old/new coexistence inside System.realloc",
            "decision": "95% paired ratio CI entirely below 1: improvement; entirely above 1: regression; otherwise unresolved-no-detected-change",
            "limitations": "A CI crossing 1 does not establish non-inferiority. Multiple metrics/cases are exploratory; no family-wise correction is applied. CPU affinity does not isolate this process from other host workloads.",
        },
        "binaries": {}, "list_records": [], "cases": [],
    }
    exit_code = 0
    copy_work = None
    try:
        binaries = {key: getattr(args, key).resolve(strict=True) for key in ("baseline", "candidate", "baseline_alloc", "candidate_alloc")}
        for key, binary in binaries.items():
            if not binary.is_file() or not os.access(binary, os.X_OK):
                raise ValueError(f"driver is not executable: {binary}")
            result["binaries"][key] = {"path": str(binary), "sha256": sha256_file(binary), "size_bytes": binary.stat().st_size}
        expected_hashes = {binary: result["binaries"][key]["sha256"] for key, binary in binaries.items()}
        if args.fresh_executable:
            import bench_services

            if args.tmpdir is not None:
                args.tmpdir.mkdir(parents=True, exist_ok=True)
            copy_work = Path(tempfile.mkdtemp(prefix="fast-docker-component-executables-", dir=args.tmpdir)).resolve()
            result["executable_preparation"] = {
                "directory": str(copy_work), "cleanup_completed": False,
                "copy_method": bench_services.EXECUTABLE_COPY_METHOD,
                "helper_path": str(Path(bench_services.__file__).resolve()),
                "helper_sha256": sha256_file(bench_services.__file__),
            }
        result["sources"] = {"baseline": source_manifest(args.baseline_source), "candidate": source_manifest(args.candidate_source)}
        with pinned_cpu(args.cpu) as affinity:
            result["environment"] = environment_info(affinity)
            lists = {}
            for key, binary in binaries.items():
                with prepared_drivers([binary], expected_hashes, copy_work, args.seed, f"list:{key}") as drivers:
                    prepared, metadata = drivers[0]
                    lists[key] = list_cases(prepared, args.timeout, result["list_records"], metadata)
            available = lists["baseline"]
            if any(cases != available for cases in lists.values()):
                raise ValueError("driver case lists differ")
            selected = available[:] if args.cases is None else [case.strip() for case in args.cases.split(",")]
            if not selected or len(set(selected)) != len(selected) or any(case not in available for case in selected):
                raise ValueError(f"requested cases must be unique names from {available}")
            random.Random(args.seed).shuffle(selected)
            result["available_cases"] = available
            result["case_order"] = selected
            write_json(args.output, result)
            for name in selected:
                case = {"case": name, "pilot_records": [], "timing_records": [], "timing_pairs": [], "allocator_records": [], "allocator_pairs": []}
                result["cases"].append(case)
                pilots = []
                iterations = 1
                for pilot in range(3):
                    with prepared_drivers([binaries["baseline"]], expected_hashes, copy_work, args.seed, f"{name}:pilot:{pilot}") as drivers:
                        prepared, metadata = drivers[0]
                        pilots.append(run_sample(prepared, name, iterations, args.timeout, False, case["pilot_records"], metadata))
                    iterations = choose_iterations(pilots, args.target_ms * 1e6)
                case["iterations"] = iterations
                reference = None
                for trial in range(args.trials):
                    order = ("baseline", "candidate") if trial % 2 == 0 else ("candidate", "baseline")
                    pair = {"trial": trial, "order": list(order)}
                    case["timing_pairs"].append(pair)
                    with prepared_drivers([binaries[side] for side in order], expected_hashes, copy_work, args.seed, f"{name}:timing:{trial}") as drivers:
                        for side, (prepared, metadata) in zip(order, drivers):
                            pair[side] = run_sample(prepared, name, iterations, args.timeout, False, case["timing_records"], metadata)
                    check_equivalent(pair["baseline"], pair["candidate"])
                    if reference is not None:
                        check_equivalent(reference, pair["baseline"])
                    reference = pair["baseline"]
                for trial in range(3):
                    order = ("baseline", "candidate") if trial % 2 == 0 else ("candidate", "baseline")
                    pair = {"trial": trial, "order": list(order)}
                    case["allocator_pairs"].append(pair)
                    with prepared_drivers([binaries[side + "_alloc"] for side in order], expected_hashes, copy_work, args.seed, f"{name}:allocator:{trial}") as drivers:
                        for side, (prepared, metadata) in zip(order, drivers):
                            pair[side] = run_sample(prepared, name, 1, args.timeout, True, case["allocator_records"], metadata)
                    check_equivalent(pair["baseline"], pair["candidate"])
                    if trial > 0:
                        check_equivalent(case["allocator_pairs"][0]["baseline"], pair["baseline"])
                case_summary(case, args.seed)
                write_json(args.output, result)
                print(f"{name}: {iterations} operations/batch, {args.trials} pairs, {case['paired_ratios_lower_is_better']['wall_ns_per_operation']['status']}", flush=True)
        for key, binary in binaries.items():
            current = sha256_file(binary)
            result["binaries"][key]["sha256_after"] = current
            if current != result["binaries"][key]["sha256"]:
                raise ValueError(f"binary changed while benchmarking: {binary}")
        result["status"] = "completed"
    except KeyboardInterrupt:
        result.update(status="interrupted", error="Interrupted by user")
        exit_code = 130
    except (OSError, ValueError, RuntimeError, ImportError, subprocess.TimeoutExpired) as error:
        result.update(status="failed", error=f"{type(error).__name__}: {error}")
        exit_code = 1
    finally:
        try:
            if copy_work is not None:
                shutil.rmtree(copy_work)
                result.setdefault("executable_preparation", {})["cleanup_completed"] = True
        except BaseException as error:
            result.update(status="interrupted" if isinstance(error, KeyboardInterrupt) else "failed",
                          cleanup_error=f"{type(error).__name__}: {error}")
            exit_code = 130 if isinstance(error, KeyboardInterrupt) else 1
        finally:
            result["finished_at_utc"] = utc_now()
            write_json(args.output, result)
    print(f"{result['status']}: {args.output}", file=sys.stderr)
    return exit_code


if __name__ == "__main__":
    raise SystemExit(main())
