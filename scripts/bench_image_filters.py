#!/usr/bin/env python3
"""Compare real GET /images/json requests using isolated, valid image stores.

Reuses bench_services.Server, HTTP verification, process metrics and paired
summary code. Both executables are release test binaries containing the existing
ignored API driver. No container process, mount, network registry or daemon
startup is required. Fixture creation and independent response-oracle generation
are outside the measured interval. Every response is checked byte for byte.
"""

from __future__ import annotations

import argparse
from concurrent.futures import ThreadPoolExecutor
from dataclasses import dataclass
from datetime import datetime, timezone
import fnmatch
import hashlib
import json
import math
from pathlib import Path
import shutil
import statistics
import sys
import tempfile
import threading
import time
from typing import Any
from urllib.parse import urlencode

import bench_services as common


SIZES = {"small": (1, 0), "normal": (20, 10), "large": (100, 1000)}
MODES: dict[str, dict[str, list[str]] | None] = {
    "all": None,
    "match": {"label": ["environment=production"]},
    "reject": {"label": ["benchmark-missing"]},
    "dangling_control": {"dangling": ["true"]},
}
OCI_MANIFEST = "application/vnd.oci.image.manifest.v1+json"
OCI_CONFIG = "application/vnd.oci.image.config.v1+json"


@dataclass
class Record:
    config_id: str
    created: int
    labels: dict[str, str] | None
    tags: list[str]
    variants: list[str]
    meta: dict[str, Any]


@dataclass
class Fixture:
    root: Path
    records: list[Record]
    manifest: dict[str, Any]


def compact_json(value: Any) -> bytes:
    return json.dumps(value, ensure_ascii=False, sort_keys=True, separators=(",", ":")).encode()


def labels_for(index: int, count: int) -> dict[str, str] | None:
    if count == 0:
        return None
    labels = {}
    for number in range(count):
        key, value = (f"label{number:05d}", f"value{number:05d}")
        if number == 0:
            key, value = "environment", "production" if index % 2 == 0 else "staging"
        elif number == 1:
            key, value = "team", "日本語-café"
        elif number == 2:
            key, value = "empty", ""
        labels[key] = value
    return labels


def make_fixture(parent: Path, name: str, sizes: tuple[int, int], mixed: bool = False) -> Fixture:
    root = parent / name
    root.mkdir()
    image_root = root / "image"
    blob_root = image_root / "blobs" / "sha256"
    meta_root = image_root / "meta"
    blob_root.mkdir(parents=True)
    meta_root.mkdir()
    records = []
    repositories: dict[str, Any] = {"tags": {}, "variants": {}}
    image_count, label_count = sizes
    for index in range(image_count):
        labels = labels_for(index, label_count)
        if mixed and index == 0:
            labels = None
        elif mixed and index == 1:
            labels = {}
        elif mixed and index == 3:
            labels = dict(labels or {}, **{"environment!": "production"})
        created = 1704067200 + index
        created_text = datetime.fromtimestamp(created, timezone.utc).strftime("%Y-%m-%dT%H:%M:%SZ")
        config = {
            "created": created_text, "architecture": "amd64", "os": "linux",
            "config": {"Labels": labels, "Env": [f"IMAGE_INDEX={index}"], "Cmd": ["true"]},
            "rootfs": {"type": "layers", "diff_ids": []},
            "history": [{"created": created_text, "created_by": "benchmark fixture", "empty_layer": True}],
        }
        config_bytes = compact_json(config)
        config_id = "sha256:" + hashlib.sha256(config_bytes).hexdigest()
        (blob_root / config_id.removeprefix("sha256:")).write_bytes(config_bytes)
        manifest = {
            "schemaVersion": 2, "mediaType": OCI_MANIFEST,
            "config": {"mediaType": OCI_CONFIG, "digest": config_id, "size": len(config_bytes)},
            "layers": [],
        }
        manifest_bytes = compact_json(manifest)
        descriptor = {"mediaType": OCI_MANIFEST, "digest": "sha256:" + hashlib.sha256(manifest_bytes).hexdigest(), "size": len(manifest_bytes)}
        (blob_root / descriptor["digest"].removeprefix("sha256:")).write_bytes(manifest_bytes)
        repository = f"bench/image-{index:06d}"
        tags = [repository + ":latest"]
        variants: list[str] = []
        if mixed and index == 4:
            tags = []
        elif mixed and index == 5:
            tags = ["fast-docker-internal/fixture:latest"]
        elif mixed and index == 6:
            tags = []
            variants = [repository + ":latest"]
            repositories["variants"][variants[0]] = {"linux/amd64": config_id}
        elif mixed and index == 7:
            tags.append(repository + ":stable")
        for tag in tags:
            repositories["tags"][tag] = config_id
        meta = {"id": config_id, "repo_digests": [repository + "@" + descriptor["digest"]], "size": 0,
                "parent": "", "descriptor": descriptor}
        common.write_json(meta_root / config_id.removeprefix("sha256:"), meta)
        records.append(Record(config_id, created, labels, sorted(tags), variants, meta))
    common.write_json(image_root / "repositories.json", repositories)
    if mixed:
        # image::list skips metadata entries whose config cannot be parsed/read.
        for token, body in (("a" * 64, b"{broken"), ("b" * 64, None)):
            common.write_json(meta_root / token, {"id": "sha256:" + token})
            if body is not None:
                (blob_root / token).write_bytes(body)
    digest = hashlib.sha256()
    total_bytes = 0
    files = sorted(path for path in root.rglob("*") if path.is_file())
    for path in files:
        data = path.read_bytes()
        digest.update(str(path.relative_to(root)).encode() + b"\0" + data)
        total_bytes += len(data)
    manifest = {"name": name, "version": 1, "images": image_count, "labels_per_image": label_count,
                "mixed_correctness_records": mixed, "files": len(files), "bytes": total_bytes,
                "sha256_of_sorted_paths_and_contents": digest.hexdigest()}
    return Fixture(root, records, manifest)


def oracle(fixture: Fixture, filters: dict[str, list[str]] | None, api_minor: int = 57) -> bytes:
    """Expected API records derived from the fixture, never from either binary."""
    filters = filters or {}
    output = []
    for record in sorted(fixture.records, key=lambda item: item.created, reverse=True):
        # Internal scanner tags and variants without user tags are not listed.
        if record.tags and all(tag.startswith("fast-docker-internal/") for tag in record.tags):
            continue
        if not record.tags and record.variants:
            continue
        dangling_values = filters.get("dangling", [])
        if dangling_values and dangling_values[-1] in {"true", "1"} and (record.tags or record.variants):
            continue
        references = filters.get("reference")

        def reference_selected(tag: str) -> bool:
            return not references or any(fnmatch.fnmatchcase(tag, value) or fnmatch.fnmatchcase(tag, value + ":*") for value in references)

        if references is not None and not any(reference_selected(tag) for tag in record.tags):
            continue
        labels = record.labels or {}
        selected = True
        for condition in filters.get("label", []):
            key, equal, value = condition.partition("=")
            if (equal and labels.get(key) != value) or (not equal and key not in labels):
                selected = False
                break
        if not selected:
            continue
        descriptor = record.meta["descriptor"]
        summary = {
            "Id": descriptor["digest"], "ParentId": record.meta["parent"],
            "RepoTags": [tag for tag in record.tags if reference_selected(tag)],
            "RepoDigests": [digest for digest in record.meta["repo_digests"] if reference_selected(digest.partition("@")[0])],
            "Created": record.created, "Size": record.meta["size"], "SharedSize": -1,
            "Labels": labels, "Containers": -1,
        }
        if api_minor >= 48:
            summary["Descriptor"] = descriptor
        output.append(summary)
    return common.wire_json(output)


def request_path(filters: Any = None, api_minor: int | None = 57) -> str:
    path = (f"/v1.{api_minor}" if api_minor is not None else "") + "/images/json"
    if filters is not None:
        path += "?" + urlencode({"filters": json.dumps(filters, ensure_ascii=False, separators=(",", ":"))})
    return path


def correctness(binary: Path, fixture: Fixture, timeout: float, fresh_executable: bool = False) -> list[dict[str, Any]]:
    image_root = fixture.root / "image"
    results = []
    with common.Server(binary, fixture.root, 1, timeout, fresh_executable=fresh_executable) as server:
        connection = server.clients[0]

        def check(name: str, path: str, expected: bytes, status: int = 200) -> None:
            response = connection.request(path)
            common.verify(response, expected, status)
            results.append({"name": name, "path": path, "status": response["status"], "headers": response["headers"],
                            "body_bytes": len(response["body"]), "body_sha256": hashlib.sha256(response["body"]).hexdigest(),
                            "latency_ms": response["latency_ms"], "independent_oracle": True})

        for minor in (None, 47, 57):
            check(f"api-version-{minor}", request_path(api_minor=minor), oracle(fixture, None, minor or 57))
        cases = [
            {}, {"label": []}, {"label": ["environment"]}, {"label": ["environment=production"]},
            {"label": ["environment=staging"]}, {"label": ["team=日本語-café"]}, {"label": ["empty="]},
            {"label": ["environment=production", "team=日本語-café"]},
            {"label": ["environment=production", "environment=staging"]},
            {"label": ["benchmark-missing"]}, {"label": ["environment!=production"]},
            {"dangling": ["true"]}, {"dangling": ["false"]}, {"dangling": ["1"], "label": ["environment"]},
            {"reference": ["bench/image-000002"]}, {"reference": ["bench/image-000002:latest"]},
            {"reference": ["absent"], "label": ["environment"]},
            {"reference": ["bench/image-000007"], "label": ["team=日本語-café"]},
        ]
        for index, filters in enumerate(cases):
            check(f"filters-{index}", request_path(filters), oracle(fixture, filters))
        legacy = {"label": {"environment=production": True, "team=absent": False}}
        check("legacy-label-map", request_path(legacy), oracle(fixture, {"label": ["environment=production"]}))
        check("negation-remains-rejected", request_path({"label!": ["team"]}), common.wire_json({"message": "invalid filter 'label!'"}), 400)
        check("unknown-filter", request_path({"bogus": ["value"]}), common.wire_json({"message": "invalid filter 'bogus'"}), 400)
        check("invalid-filter-object", request_path([]), common.wire_json({"message": "invalid filter: expected a JSON object"}), 400)
        check("invalid-label-value-type", request_path({"label": 1}), common.wire_json({"message": "invalid filter: values of 'label' must be a list"}), 400)
        check("invalid-dangling", request_path({"dangling": ["maybe"]}), common.wire_json({"message": "invalid filter 'dangling=maybe'"}), 400)
        check("invalid-filter-json", "/v1.57/images/json?filters=%7B", common.wire_json({"message": "invalid filter: EOF while parsing an object at line 1 column 1"}), 400)
        with common.replaced_directory(image_root / "meta"):
            check("metadata-directory-missing", request_path(), common.wire_json([]))
    return results


def calibrate(binary: Path, fixture: Fixture, filters: Any, args: argparse.Namespace) -> int:
    expected = oracle(fixture, filters, args.api_minor)
    path = request_path(filters, args.api_minor)
    latencies = []
    with common.Server(binary, fixture.root, 1, args.timeout, fresh_executable=args.fresh_executable) as server:
        for _ in range(max(3, args.warmup)):
            response = server.clients[0].request(path)
            common.verify(response, expected)
            latencies.append(response["latency_ms"])
    estimate = math.ceil(args.target_batch_ms / max(statistics.median(latencies), .001))
    return max(args.min_requests, min(args.max_requests, estimate))


def trial(binary: Path, fixture: Fixture, mode: str, concurrency: int, iterations: int, args: argparse.Namespace,
          executable_copy: dict[str, Any] | None = None) -> dict[str, Any]:
    expected = oracle(fixture, MODES[mode], args.api_minor)
    path = request_path(MODES[mode], args.api_minor)
    with common.Server(binary, fixture.root, concurrency, args.timeout, fresh_executable=args.fresh_executable,
                       executable_copy=executable_copy) as server:
        for connection in server.clients:
            for _ in range(args.warmup):
                common.verify(connection.request(path), expected)
        warmup_barrier = common.completion_barrier(server)
        barrier = threading.Barrier(concurrency + 1, timeout=args.timeout)
        start = threading.Event()

        def worker(connection: common.Connection) -> list[dict[str, Any]]:
            samples = []
            barrier.wait()
            if not start.wait(timeout=args.timeout):
                raise TimeoutError("measurement start not signaled")
            for _ in range(iterations):
                response = connection.request(path)
                common.verify(response, expected)
                samples.append({key: response[key] for key in ("latency_ms", "request_wire_bytes", "response_wire_bytes")})
            return samples

        with ThreadPoolExecutor(max_workers=concurrency) as pool:
            futures = [pool.submit(worker, connection) for connection in server.clients]
            barrier.wait()
            before = common.proc_metrics(server.pid)
            client_before = time.process_time_ns()
            began = time.perf_counter_ns()
            start.set()
            workers = [future.result() for future in futures]
            ended = time.perf_counter_ns()
            client_after = time.process_time_ns()
            after = common.proc_metrics(server.pid)
        measured_barrier = common.completion_barrier(server, after)
        after_completion = measured_barrier["server_after"]
        samples = [sample for worker_samples in workers for sample in worker_samples]
        count = len(samples)
        elapsed = (ended - began) / 1e9
        result: dict[str, Any] = {
            "success": True, "fixture": fixture.manifest["name"], "filter_mode": mode,
            "concurrency": concurrency, "iterations_per_client": iterations, "request_count": count,
            "warmup_requests_excluded": args.warmup * concurrency, "server_startup_ms_excluded": server.startup_ms,
            "server_executable_preparation": server.executable_preparation,
            "validated_batch_wall_seconds": elapsed, "validated_batch_requests_per_second": count / elapsed,
            "request_latency_ms": common.distribution([sample["latency_ms"] for sample in samples]), "samples": samples,
            "client_cpu_seconds": (client_after - client_before) / 1e9, "server_before": before, "server_after": after,
            "response_body_sha256": hashlib.sha256(expected).hexdigest(), "response_body_bytes": len(expected),
            "oracle_verified_responses": count, "peak_rss_bytes": after.get("VmHWM_bytes"),
            "retained_rss_bytes": after.get("VmRSS_bytes"),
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


def arguments() -> argparse.Namespace:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--baseline", type=Path, required=True)
    parser.add_argument("--candidate", type=Path, required=True)
    parser.add_argument("--output", type=Path, required=True)
    parser.add_argument("--tmpdir", type=Path)
    parser.add_argument("--keep-fixtures", action="store_true")
    parser.add_argument("--fresh-executable", action="store_true", help="Use a verified private executable copy for every server; preparation is outside measurements")
    parser.add_argument("--sizes", default="small,normal,large")
    parser.add_argument("--modes", default="all,match,reject,dangling_control")
    parser.add_argument("--concurrency", default="1")
    parser.add_argument("--api-minor", type=int, choices=(47, 57), default=57)
    parser.add_argument("--rounds", type=int, default=6)
    parser.add_argument("--warmup", type=int, default=3)
    parser.add_argument("--requests", type=int)
    parser.add_argument("--target-batch-ms", type=float, default=250)
    parser.add_argument("--min-requests", type=int, default=5)
    parser.add_argument("--max-requests", type=int, default=1000)
    parser.add_argument("--timeout", type=float, default=30)
    parser.add_argument("--seed", type=int, default=731921)
    parser.add_argument("--correctness-only", action="store_true")
    parser.add_argument("--skip-correctness", action="store_true", help="Only after a complete correctness run")
    parser.add_argument("--baseline-revision")
    parser.add_argument("--candidate-revision")
    args = parser.parse_args()
    args.sizes = list(dict.fromkeys(args.sizes.split(",")))
    args.modes = list(dict.fromkeys(args.modes.split(",")))
    if not args.sizes or any(size not in SIZES for size in args.sizes):
        parser.error("--sizes must contain small,normal,large")
    if not args.modes or any(mode not in MODES for mode in args.modes):
        parser.error("--modes must contain all,match,reject,dangling_control")
    try:
        args.concurrency = list(dict.fromkeys(int(value) for value in args.concurrency.split(",")))
    except ValueError:
        parser.error("--concurrency must be comma-separated integers")
    if any(value < 1 or value > 32 for value in args.concurrency):
        parser.error("--concurrency must be between 1 and 32")
    if args.rounds < 1 or args.warmup < 1 or args.min_requests < 1 or args.max_requests < args.min_requests:
        parser.error("rounds, warmup and request limits must be positive and min <= max")
    if args.requests is not None and args.requests < 1:
        parser.error("--requests must be positive")
    if not math.isfinite(args.target_batch_ms) or args.target_batch_ms <= 0 or not math.isfinite(args.timeout) or args.timeout <= 5:
        parser.error("target batch must be positive and timeout must exceed 5 seconds")
    args.baseline = args.baseline.resolve(strict=True)
    args.candidate = args.candidate.resolve(strict=True)
    args.output = args.output.resolve()
    return args


def main() -> int:
    args = arguments()
    if args.tmpdir:
        args.tmpdir.mkdir(parents=True, exist_ok=True)
    work = Path(tempfile.mkdtemp(prefix="fast-docker-image-filters-", dir=args.tmpdir))
    report: dict[str, Any] = {
        "schema_version": common.SCHEMA_VERSION, "started_utc": time.strftime("%Y-%m-%dT%H:%M:%SZ", time.gmtime()),
        "host": common.host_info(), "fixture_directory": str(work), "settings": {key: str(value) if isinstance(value, Path) else value for key, value in vars(args).items()},
        "binaries": {role: {"path": str(binary), "sha256": common.sha_file(binary)} for role, binary in (("baseline", args.baseline), ("candidate", args.candidate))},
        "harness": {"path": str(Path(__file__).resolve()), "sha256": common.sha_file(Path(__file__)), "shared_helpers_sha256": common.sha_file(Path(common.__file__))},
        "method": {
            "endpoint": "GET /images/json using the production HTTP router, image::list/load and ImageFilter::matches",
            "order": "ABBA in even rounds, BAAB in odd rounds", "cache": "warm, per-trial warmup excluded",
            "transport": "persistent anonymous Unix socket pairs", "server_process": "fresh test executable process per trial",
            "executable_preparation": (common.EXECUTABLE_COPY_METHOD + "; parent-side copy/hash/fsync excluded from startup and all request measurements; four copies prepared in independent seeded order and retained through each ABBA round"
                                       if args.fresh_executable else "original supplied executable inode; no per-server preparation"),
            "latency": "request send through complete response before independent oracle comparison",
            "throughput": "all verified responses divided by batch wall time; includes client equality checks",
            "cpu": "server process CPU-clock delta, with /proc/stat fallback and recorded resolution",
            "memory": "server VmRSS and lifetime VmHWM sampled after response receipt and again after completion pings; startup and warmup included",
            "completion_barrier": "one /_ping on each measured connection after warmup and after the measured batch; preceding API route cleanup completes before its ping",
            "completion_barrier_accounting": "latency/throughput exclude pings; additional CPU/I/O fields include final pings; exact ping wire bytes and observed interval counters are retained without subtraction",
            "io": "server /proc/io deltas; logical I/O separated from storage bytes",
            "statistics": "raw request samples; paired bootstrap of complete ABBA rounds, including both launch/copy replicates per role, using shared summarize",
            "limits": ["No main/CLI startup claim", "No privileged container workload", "No cold physical storage claim", "No automatic non-regression verdict"],
        },
        "correctness": {}, "fixtures": [], "trials": [], "complete": False,
    }
    exit_code = 0
    try:
        if not args.skip_correctness:
            fixture = make_fixture(work, "correctness", (8, 10), mixed=True)
            report["correctness_fixture"] = fixture.manifest
            expected_signatures = None
            for role, binary in (("baseline", args.baseline), ("candidate", args.candidate)):
                checks = correctness(binary, fixture, args.timeout, args.fresh_executable)
                report["correctness"][role] = {"passed": len(checks), "failed": 0, "checks": checks}
                signatures = [{key: value for key, value in item.items() if key != "latency_ms"} for item in checks]
                if expected_signatures is None:
                    expected_signatures = signatures
                elif signatures != expected_signatures:
                    raise AssertionError("baseline/candidate correctness signatures differ")
                common.checkpoint(args.output, report)
        if not args.correctness_only:
            for size in args.sizes:
                fixture = make_fixture(work, size, SIZES[size])
                report["fixtures"].append(fixture.manifest)
                for mode in args.modes:
                    iterations = args.requests or calibrate(args.baseline, fixture, MODES[mode], args)
                    for concurrency in args.concurrency:
                        case = f"{size}/filter={mode}/clients={concurrency}"
                        for round_index in range(args.rounds):
                            order = ("baseline", "candidate", "candidate", "baseline") if round_index % 2 == 0 else ("candidate", "baseline", "baseline", "candidate")
                            binaries = [getattr(args, role) for role in order]
                            with common.prepared_round_executables(binaries, fixture.root, args.fresh_executable, args.seed + round_index) as copies:
                                for position, role in enumerate(order):
                                    result = trial(getattr(args, role), fixture, mode, concurrency, iterations, args, copies[position])
                                    result.update({"role": role, "case": case, "round": round_index, "position": position})
                                    report["trials"].append(result)
                            # Persist each complete statistical unit, outside request measurements.
                            common.checkpoint(args.output, report)
                            print(f"{case}: completed round {round_index + 1}/{args.rounds}", flush=True)
            report["summary"] = common.summarize(report["trials"], args.seed)
        report["complete"] = True
    except BaseException as error:
        report["error"] = f"{type(error).__name__}: {error}"
        report["summary"] = common.summarize(report["trials"], args.seed)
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
        common.checkpoint(args.output, report)
    return exit_code


if __name__ == "__main__":
    raise SystemExit(main())
