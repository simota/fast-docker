#!/usr/bin/env python3
r"""Compare bounded store operations without mixing writers in one store.

Run both production release binaries in an otherwise idle environment, as root
or inside an ordinary user namespace. No running containers, registry access,
daemon socket, cgroup delegation, or root filesystem download is needed:

  unshare --user --map-root-user python3 scripts/bench_store.py \
    --baseline /path/to/before/fast-docker --candidate target/release/fast-docker \
    --containers 10 10000 --samples 30 --output store-benchmark.json

Each binary imports the same empty tar and creates its own template. The harness
clones identical logical records into SEPARATE FAST_DOCKER_ROOTs, removes their index
directories, and lets each binary perform its normal migrations before warmup.
An independent JSON-file oracle checks the entire fixture before and after the
experiment, and checks the requested mutation after every invocation. Complete
normalized CLI output and post-mutation records must agree between binaries.

Timing samples include process creation, execution and output capture. Fixture
setup, migration, validation, restoration, tracing and resource measurements are
outside those samples. These are warm-store measurements, not cold-cache tests.
Baseline/candidate order alternates within each operation, with a seeded first
order. Raw paired samples, bootstrap intervals, binary hashes and fixture hashes
are retained. There is no automatic performance pass/fail threshold.

strace metadata-open counts and unreaped-child /proc/PID/io reads are attempted
separately. Permission failures remain explicit missing evidence; wait4 CPU and
fault accounting is supplementary and is not substituted for those counts.
Exit 0 means the measurement ran with read-work evidence (or a --smoke run
completed); 1 means correctness/setup failure; 2 means latency samples were obtained
but read-work evidence is unavailable. No exit code proves asymptotic complexity.
--smoke labels results as harness checks, never as production performance proof.
"""

from __future__ import annotations

import argparse
import copy
import gzip
import hashlib
import json
import os
import platform
import random
import re
import shutil
import statistics
import subprocess
import sys
import tarfile
import tempfile
import time
from pathlib import Path


IMAGE = "store-bench:latest"
TARGET = "bench-target"
LABEL = "bench.store=fixture"
OPERATIONS = (
    "inspect_name", "inspect_full_id", "inspect_prefix", "inspect_missing_name",
    "inspect_missing_prefix", "rename", "resource_update", "create_named",
    "create_generated_name", "remove",
)
HEX_ID = re.compile(r"[0-9a-f]{64}\Z")


class CheckFailure(RuntimeError):
    pass


def require(condition: bool, message: str) -> None:
    if not condition:
        raise CheckFailure(message)


def canonical(value: object) -> bytes:
    return json.dumps(value, sort_keys=True, separators=(",", ":"), ensure_ascii=False).encode()


def sha256_file(path: Path) -> str:
    digest = hashlib.sha256()
    with path.open("rb") as stream:
        for block in iter(lambda: stream.read(1024 * 1024), b""):
            digest.update(block)
    return digest.hexdigest()


def write_report(path: Path, value: dict) -> None:
    with tempfile.NamedTemporaryFile("w", dir=path.parent, prefix=path.name + ".", delete=False) as stream:
        temporary = Path(stream.name)
        json.dump(value, stream, indent=2, ensure_ascii=False)
        stream.write("\n")
    os.replace(temporary, path)


def command(binary: str, args: list[str], env: dict[str, str], timeout: float) -> dict:
    argv = [binary, *args]
    start = time.perf_counter_ns()
    try:
        process = subprocess.run(argv, env=env, capture_output=True, timeout=timeout)
    except (OSError, subprocess.TimeoutExpired) as error:
        raise CheckFailure(f"command failed to finish: {argv!r}: {error}") from error
    elapsed = time.perf_counter_ns() - start
    return {"argv": argv, "elapsed_ns": elapsed, "returncode": process.returncode,
            "stdout": process.stdout.decode("utf-8"), "stderr": process.stderr.decode("utf-8")}


def checked(result: dict, code: int = 0) -> dict:
    require(result["returncode"] == code,
            f"unexpected exit status: {result['argv']!r}: {result['returncode']} != {code}; "
            f"stdout={result['stdout'][:1000]!r}; stderr={result['stderr'][:1000]!r}")
    return result


def compact_result(result: dict) -> dict:
    return {key: value for key, value in result.items() if key not in ("stdout", "stderr")} | {
        "stdout_sha256": hashlib.sha256(result["stdout"].encode()).hexdigest(),
        "stderr_sha256": hashlib.sha256(result["stderr"].encode()).hexdigest(),
        "stdout_bytes": len(result["stdout"].encode()), "stderr": result["stderr"],
    }


def normalized(value: object, replacements: list[tuple[str, str]]) -> object:
    if isinstance(value, dict):
        return {key: normalized(item, replacements) for key, item in value.items()}
    if isinstance(value, list):
        return [normalized(item, replacements) for item in value]
    if isinstance(value, str):
        for old, new in replacements:
            value = value.replace(old, new)
    return value


class Fixture:
    def __init__(self, root: Path, binary: str, count: int, seed: int, created_ns: int, timeout: float):
        self.root, self.binary, self.count, self.timeout = root, binary, count, timeout
        self.env = dict(os.environ, FAST_DOCKER_ROOT=str(root))
        self.created_ns = created_ns
        self.ids = [hashlib.sha256(f"fast-docker-store-bench-v1:{seed}:{index}".encode()).hexdigest()
                    for index in range(count)]
        self.names = [TARGET if index == 0 else f"bench-{index:05d}" for index in range(count)]
        self.existing_names = set(self.names)
        self.target_id = self.ids[0]
        require(sum(cid.startswith(self.target_id[:12]) for cid in self.ids) == 1,
                "fixture target prefix is not unique; choose another seed")
        self.missing_prefix = hashlib.sha256(f"fast-docker-store-bench-missing:{seed}".encode()).hexdigest()[:12]
        require(not any(cid.startswith(self.missing_prefix) for cid in self.ids),
                "fixture missing prefix is present; choose another seed")
        self.template: dict = {}
        self.state: dict = {}
        self.image_id = ""
        self.manifest_descriptor: dict = {}
        self.host_network_id = hashlib.sha256(f"host/{root}".encode()).hexdigest()

    def run(self, args: list[str]) -> dict:
        return command(self.binary, args, self.env, self.timeout)

    def cli(self, *args: str) -> str:
        return checked(self.run(list(args)))["stdout"].strip()

    @staticmethod
    def create_args(name: str | None) -> list[str]:
        args = ["create", "--pull", "never", "--network", "host", "--hostname", "store-bench",
                "--restart", "no", "--label", LABEL]
        if name is not None:
            args.extend(["--name", name])
        return [*args, IMAGE, "true"]

    def expected(self, index: int) -> dict:
        record = copy.deepcopy(self.template)
        record.update(id=self.ids[index], name=self.names[index],
                      created=self.created_ns + index)
        if "incarnation" in record:
            record["incarnation"] = hashlib.sha256(f"incarnation:{self.ids[index]}".encode()).hexdigest()
        return record

    def read_record(self, cid: str) -> tuple[dict, dict]:
        directory = self.root / "containers" / cid
        config = json.loads((directory / "config.json").read_text())
        state = json.loads((directory / "state.json").read_text())
        require(config["id"] == cid, f"record ID disagrees with directory: {cid}")
        return config, state

    def check_record(self, cid: str, expected: dict) -> dict:
        config, state = self.read_record(cid)
        require(config == expected, f"persisted config differs from requested state: {cid}")
        require(state == self.state, f"an unrelated state field changed: {cid}")
        return config

    def logical(self, record: dict, replacements: list[tuple[str, str]] | None = None) -> object:
        record = copy.deepcopy(record)
        # Only the internal top-level record token is excluded. User labels
        # named 'incarnation', and all public inspect fields, remain checked.
        record.pop("incarnation", None)
        return normalized(record, replacements or self.replacements())

    def replacements(self) -> list[tuple[str, str]]:
        return [(str(self.root), "<store-root>"), (self.image_id, "<fixture-image-id>"),
                (self.manifest_descriptor["digest"], "<fixture-manifest-digest>"),
                (self.host_network_id, "<fixture-host-network-id>")]

    def image_fixture(self, archive: Path) -> dict:
        """Check content hashes independently of inspect's descriptor output."""
        blob = self.root / "image/blobs/sha256" / self.image_id.removeprefix("sha256:")
        require("sha256:" + sha256_file(blob) == self.image_id, "imported config content does not match its image ID")
        config = json.loads(blob.read_text())
        require(config["rootfs"]["diff_ids"] == ["sha256:" + sha256_file(archive)], "import changed the empty rootfs payload")
        layers = []
        for diff_id in config["rootfs"]["diff_ids"]:
            layer = self.root / "image/layers" / diff_id.removeprefix("sha256:")
            info = json.loads(layer.with_suffix(".blobinfo").read_text())
            compressed = layer.with_suffix(".blob").read_bytes()
            require("sha256:" + hashlib.sha256(compressed).hexdigest() == info["digest"], "layer blob digest is invalid")
            require(len(compressed) == info["size"], "layer descriptor size is invalid")
            payload = gzip.decompress(compressed) if info["media_type"].endswith("+gzip") else compressed
            require("sha256:" + hashlib.sha256(payload).hexdigest() == diff_id, "layer payload differs from imported rootfs")
            layers.append({"mediaType": info["media_type"], "digest": info["digest"], "size": info["size"]})
        # OCI content-addressing is checked against the stored config and layer
        # bytes before normalizing import-time-dependent image identities.
        manifest = {"schemaVersion": 2, "mediaType": "application/vnd.oci.image.manifest.v1+json",
                    "config": {"mediaType": "application/vnd.oci.image.config.v1+json",
                               "digest": self.image_id, "size": blob.stat().st_size}, "layers": layers}
        data = canonical(manifest)
        self.manifest_descriptor = {"mediaType": manifest["mediaType"], "digest": "sha256:" + hashlib.sha256(data).hexdigest(),
                                    "size": len(data), "platform": {"architecture": config["architecture"], "os": config["os"]}}
        if config.get("variant"):
            self.manifest_descriptor["platform"]["variant"] = config["variant"]
        logical_config = copy.deepcopy(config)
        logical_config["created"] = "<image-import-time>"
        for history in logical_config.get("history", []):
            if "created" in history:
                history["created"] = "<image-import-time>"
        return {"image_id": self.image_id, "manifest_descriptor": self.manifest_descriptor,
                "host_network_id_derived_from_store_root": self.host_network_id,
                "logical_config_sha256": hashlib.sha256(canonical(logical_config)).hexdigest()}

    def audit(self) -> dict:
        croot = self.root / "containers"
        actual = {entry.name for entry in croot.iterdir() if HEX_ID.fullmatch(entry.name) and entry.is_dir()}
        require(actual == set(self.ids), f"fixture record set changed: missing={set(self.ids)-actual}, extra={actual-set(self.ids)}")
        digest = hashlib.sha256()
        for index, cid in enumerate(self.ids):
            record = self.check_record(cid, self.expected(index))
            digest.update(canonical({"config": self.logical(record), "state": self.state}) + b"\n")
        return {"records": len(actual), "logical_sha256": digest.hexdigest(),
                "ids_sha256": hashlib.sha256(canonical(self.ids)).hexdigest()}

    def setup(self, archive: Path) -> dict:
        self.root.mkdir()
        imported = self.cli("import", str(archive), IMAGE)
        template_id = self.cli(*self.create_args("bench-template"))
        require(bool(HEX_ID.fullmatch(template_id)), "create did not return a full container ID")
        self.template, self.state = self.read_record(template_id)
        template_dir = self.root / "containers" / template_id
        auxiliary = []
        for path in template_dir.rglob("*"):
            relative = path.relative_to(template_dir)
            if str(relative) in ("config.json", "state.json"):
                continue
            require(path.is_file() and not path.is_symlink(), f"unexpected native template entry: {relative}")
            auxiliary.append((relative, path.read_bytes(), path.stat().st_mode & 0o777))
        stable_locks = (self.root / "containers/.locks" / template_id).is_file()
        self.image_id = self.template["spec"]["image_id"]
        require(bool(self.image_id), "template has no image ID")
        image_fixture = self.image_fixture(archive)
        require(self.state.get("status") == "created", "template was not created in the expected state")
        self.cli("rm", template_id)
        croot = self.root / "containers"
        for index, cid in enumerate(self.ids):
            directory = croot / cid
            directory.mkdir()
            (directory / "config.json").write_text(json.dumps(self.expected(index), indent=2) + "\n")
            (directory / "state.json").write_text(json.dumps(self.state, indent=2) + "\n")
            for relative, data, mode in auxiliary:
                path = directory / str(relative).replace(template_id, cid)
                path.parent.mkdir(parents=True, exist_ok=True)
                path.write_bytes(data)
                path.chmod(mode)
            if stable_locks:
                (croot / ".locks" / cid).touch()
        # Offline cloning is confined to fixture setup. The first commands of
        # each binary then use its own ordinary migration, never a shared index.
        index_root = croot / ".idx"
        if index_root.exists():
            shutil.rmtree(index_root)
        migrations = []
        for args in (["inspect", TARGET], ["ps", "-aq", "--no-trunc", "--filter", f"label={LABEL}"], ["ps", "-q"]):
            result = checked(self.run(args))
            migrations.append(compact_result(result))
            if args[0] == "ps" and "-aq" in args:
                require(result["stdout"].split() == list(reversed(self.ids)), "label migration/listing differs from independent fixture oracle")
            elif args == ["ps", "-q"]:
                require(not result["stdout"].strip(), "created fixture unexpectedly contains running containers")
        return {"root": str(self.root), "count": self.count, "target_id": self.target_id,
                "created_base_ns": self.created_ns, "image_import_stdout": imported,
                "native_layout": {"per_record_auxiliary_files": [str(path) for path, _, _ in auxiliary],
                                  "stable_lock_files_cloned": self.count if stable_locks else 0},
                "image_fixture": image_fixture, "migrations": migrations, "audit_before": self.audit()}


def exercise(fixture: Fixture, operation: str, invoke=None) -> tuple[dict, dict]:
    """Time exactly one command, then independently validate and restore it."""
    invoke = invoke or fixture.run
    target = fixture.expected(0)
    cid = fixture.target_id
    created_id = None
    if operation.startswith("inspect"):
        key = {"inspect_name": TARGET, "inspect_full_id": cid, "inspect_prefix": cid[:12],
               "inspect_missing_name": "missing-store-bench", "inspect_missing_prefix": fixture.missing_prefix}[operation]
        args = ["inspect", key]
    elif operation == "rename":
        args = ["rename", cid, "bench-renamed"]
    elif operation == "resource_update":
        args = ["update", "--memory", "64m", "--cpu-shares", "256", "--restart", "on-failure:2", cid]
    elif operation.startswith("create_"):
        args = fixture.create_args("bench-added" if operation == "create_named" else None)
    elif operation == "remove":
        created_id = fixture.cli(*fixture.create_args("bench-remove"))
        require(bool(HEX_ID.fullmatch(created_id)), "remove preparation did not return an ID")
        args = ["rm", created_id]
    else:
        raise CheckFailure(f"unknown operation {operation}")
    wall_before = time.time_ns()
    result = invoke(args)
    wall_after = time.time_ns()
    if operation.startswith("create_"):
        result["creation_time_bounds_unix_ns"] = [wall_before, wall_after]
    missing = operation.startswith("inspect_missing")
    checked(result, 1 if missing else 0)
    replacements = fixture.replacements()
    observation: dict = {"returncode": result["returncode"]}
    if operation.startswith("inspect") and not missing:
        output = json.loads(result["stdout"])
        require(isinstance(output, list) and len(output) == 1, "inspect did not return exactly one object")
        value = output[0]
        require(value.get("Id") == cid and value.get("Name") == "/" + TARGET, "inspect resolved a different container")
        require(value["State"]["Status"] == "created", "inspect returned a wrong container state")
        require(value["Config"]["Labels"].get("bench.store") == "fixture", "inspect lost the fixture label")
        require(value["HostConfig"]["Memory"] == target["spec"]["memory"], "inspect resource state disagrees with the oracle")
        require(value["ImageManifestDescriptor"] == fixture.manifest_descriptor, "inspect manifest descriptor disagrees with stored content hashes")
        require(value["NetworkSettings"]["Networks"]["host"]["NetworkID"] == fixture.host_network_id,
                "inspect host-network identity disagrees with the isolated fixture root")
        fixture.check_record(cid, target)
        observation["stdout_json"] = normalized(output, replacements)
    elif missing:
        require(key in result["stderr"], "missing lookup did not identify the missing object")
        require(not result["stdout"].strip() or json.loads(result["stdout"]) == [], "missing lookup returned an object")
    elif operation == "rename":
        expected = copy.deepcopy(target)
        expected["name"] = "bench-renamed"
        observation["config"] = fixture.logical(fixture.check_record(cid, expected))
        fixture.cli("rename", cid, TARGET)
        fixture.check_record(cid, target)
    elif operation == "resource_update":
        expected = copy.deepcopy(target)
        expected["spec"].update(memory=64 * 1024 * 1024, cpu_shares=256, restart_policy="on-failure", restart_max=2)
        observation["config"] = fixture.logical(fixture.check_record(cid, expected))
        fixture.cli("update", "--memory", "0", "--cpu-shares", "0", "--restart", "no", cid)
        fixture.check_record(cid, target)
    elif operation.startswith("create_"):
        created_id = result["stdout"].strip()
        require(bool(HEX_ID.fullmatch(created_id)) and created_id not in fixture.ids, "create returned an invalid or reused ID")
        config, state = fixture.read_record(created_id)
        require(state == fixture.state, "new container has unexpected state")
        require(wall_after >= wall_before, "wall clock moved backwards; create timestamp cannot be validated")
        require(isinstance(config["created"], int) and wall_before <= config["created"] <= wall_after,
                "create persisted a timestamp outside its observed wall-clock execution interval")
        name = config["name"]
        require(bool(re.fullmatch(r"[A-Za-z0-9][A-Za-z0-9_.-]*", name)), "create persisted an invalid name")
        require(name not in fixture.existing_names, "create reused the name of an existing fixture container")
        if operation == "create_named":
            require(name == "bench-added", "named create did not persist the requested name")
        expected = copy.deepcopy(fixture.template)
        expected.update(id=created_id, name=name, created=config["created"])
        if "incarnation" in expected:
            require(bool(HEX_ID.fullmatch(config.get("incarnation", ""))), "new record has no incarnation token")
            expected["incarnation"] = config["incarnation"]
        require(config == expected, "create persisted fields different from the requested template")
        replacements += [(created_id, "<new-container-id>"), (created_id[:12], "<new-container-short-id>")]
        if operation == "create_generated_name":
            replacements.append((name, "<generated-name>"))
        public_config = copy.deepcopy(config)
        public_config["created"] = "<creation-time>"
        observation["config"] = fixture.logical(public_config, replacements)
        fixture.cli("rm", created_id)
        require(not (fixture.root / "containers" / created_id).exists(), "create cleanup did not remove its record")
    elif operation == "remove":
        require(not (fixture.root / "containers" / created_id).exists(), "rm acknowledged success but the record remains")
        replacements += [(created_id, "<new-container-id>")]
    if "stdout_json" not in observation:
        observation["stdout"] = normalized(result["stdout"], replacements)
    observation["stderr"] = normalized(result["stderr"], replacements)
    return result, observation


def percentile(values: list[float], probability: float) -> float:
    position = (len(values) - 1) * probability
    lo = int(position)
    hi = min(lo + 1, len(values) - 1)
    return values[lo] + (values[hi] - values[lo]) * (position - lo)


def interval(values: list[float]) -> list[float]:
    values.sort()
    return [percentile(values, 0.025), percentile(values, 0.975)]


def summarize(values: list[int], seed: int, repetitions: int) -> dict:
    milliseconds = [value / 1_000_000 for value in values]
    rng = random.Random(seed)
    ci = interval([statistics.median(rng.choices(milliseconds, k=len(milliseconds))) for _ in range(repetitions)]) if len(values) > 1 else None
    return {"samples": len(values), "median_ms": statistics.median(milliseconds), "median_ci95_ms": ci,
            "min_ms": min(milliseconds), "max_ms": max(milliseconds)}


def ratio(first: list[int], second: list[int], seed: int, repetitions: int, paired: bool) -> dict:
    rng = random.Random(seed)
    medians = statistics.median(first) / statistics.median(second)
    estimates = []
    if min(len(first), len(second)) > 1:
        for _ in range(repetitions):
            indices = rng.choices(range(len(first)), k=len(first))
            left = [first[index] for index in indices]
            right = [second[index] for index in indices] if paired else rng.choices(second, k=len(second))
            estimates.append(statistics.median(left) / statistics.median(right))
    return {"median_ratio": medians, "ci95": interval(estimates) if estimates else None,
            "bootstrap": "paired indices" if paired else "independent resampling"}


def accounting_command(binary: str, args: list[str], env: dict[str, str], timeout: float,
                       directory: Path, read_proc_io: bool) -> dict:
    """Retain the exited child until permitted /proc reads and wait4 accounting."""
    argv = [binary, *args]
    with tempfile.TemporaryFile(dir=directory) as stdout, tempfile.TemporaryFile(dir=directory) as stderr:
        start = time.monotonic()
        process = subprocess.Popen(argv, env=env, stdout=stdout, stderr=stderr)
        accounting: dict = {}
        try:
            while os.waitid(os.P_PID, process.pid, os.WEXITED | os.WNOWAIT | os.WNOHANG) is None:
                if time.monotonic() - start > timeout:
                    raise CheckFailure(f"accounting command timed out: {argv!r}")
                time.sleep(0.001)
            if read_proc_io:
                try:
                    text = Path(f"/proc/{process.pid}/io").read_text()
                    accounting["proc_io"] = {key: int(value) for key, value in (line.split(":", 1) for line in text.splitlines())}
                except OSError as error:
                    accounting["proc_io_error"] = str(error)
            _, status, usage = os.wait4(process.pid, 0)
            process.returncode = os.waitstatus_to_exitcode(status)
            accounting["wait4"] = {name: getattr(usage, name) for name in (
                "ru_utime", "ru_stime", "ru_minflt", "ru_majflt", "ru_inblock", "ru_oublock", "ru_nvcsw", "ru_nivcsw")}
        finally:
            if process.returncode is None:
                process.kill()
                process.wait()
        stdout.seek(0)
        stderr.seek(0)
        return {"argv": argv, "returncode": process.returncode, "accounting": accounting,
                "stdout": stdout.read().decode(), "stderr": stderr.read().decode()}


def probe_work_methods(directory: Path, timeout: float, trace_binary: str | None) -> dict:
    methods: dict = {}
    if trace_binary:
        trace = directory / "strace-probe.log"
        result = command(trace_binary, ["-f", "-qq", "-e", "trace=open,openat,openat2", "-s", "4096", "-o", str(trace), "/usr/bin/true"], dict(os.environ), timeout)
        methods["strace"] = {"available": result["returncode"] == 0, "probe": compact_result(result), "path": trace_binary}
    else:
        methods["strace"] = {"available": False, "reason": "strace executable is unavailable"}
    if all(hasattr(os, name) for name in ("waitid", "WNOWAIT", "wait4")):
        result = accounting_command("/usr/bin/true", [], dict(os.environ), timeout, directory, True)
        checked(result)
        methods["proc_io"] = {"available": "proc_io" in result["accounting"], "probe": result["accounting"],
                              "scope": "whole CLI process read accounting, not per-file attribution"}
        methods["wait4"] = {"available": True, "scope": "CPU, faults and block I/O only; not a read-syscall or metadata-open count"}
    else:
        methods["proc_io"] = {"available": False, "reason": "waitid/WNOWAIT/wait4 are unavailable"}
        methods["wait4"] = {"available": False}
    return methods


def trace_counts(path: Path) -> dict:
    text = path.read_text()
    counts = {"config_json_open_attempts": 0, "state_json_open_attempts": 0,
              "unresolved_relative_metadata_paths": 0}
    for line in text.splitlines():
        match = re.search(r'\b(?:open|openat|openat2)\(.*?"((?:\\.|[^"\\])*)"', line)
        if not match:
            continue
        name = match.group(1)
        if not name.endswith(("/config.json", "/state.json")) and name not in ("config.json", "state.json"):
            continue
        if not name.startswith("/"):
            counts["unresolved_relative_metadata_paths"] += 1
        if "/containers/" in name:
            key = "config_json_open_attempts" if name.endswith("/config.json") else "state_json_open_attempts"
            counts[key] += 1
    return counts | {"trace_sha256": hashlib.sha256(text.encode()).hexdigest(), "trace_bytes": len(text.encode()),
                     "scope": "open/openat/openat2 attempts with absolute container record paths, including failed opens"}


def collect_work(fixture: Fixture, operation: str, expected: dict, methods: dict, directory: Path,
                 samples: int) -> dict:
    work: dict = {"accounting_samples": []}
    if methods["strace"]["available"]:
        trace = directory / f"trace-{fixture.count}-{fixture.root.name}-{operation}.log"
        def traced(args):
            prefix = ["-f", "-qq", "-e", "trace=open,openat,openat2", "-s", "4096", "-o", str(trace)]
            return command(methods["strace"]["path"], [*prefix, fixture.binary, *args], fixture.env, fixture.timeout)
        _, observation = exercise(fixture, operation, traced)
        require(observation == expected, f"traced {operation} changed behavior")
        work["strace"] = trace_counts(trace)
    if methods["wait4"]["available"]:
        for _ in range(samples):
            def accounted(args):
                return accounting_command(fixture.binary, args, fixture.env, fixture.timeout, directory,
                                          methods["proc_io"]["available"])
            result, observation = exercise(fixture, operation, accounted)
            require(observation == expected, f"accounted {operation} changed behavior")
            work["accounting_samples"].append(compact_result(result))
    return work


def access_isolation_probe(source: Fixture, references: dict[str, dict], directory: Path) -> dict:
    """Counterexample checks on a separate store, after all timing is finished.

    This observes tolerance of an unrelated malformed record plus rejection of
    malformed records that must be read. It is not a syscall counter and does
    not claim that a path was never opened. The normal fixture is untouched.
    """
    victim = next((cid for cid in source.ids[1:] if cid[:3] != source.target_id[:3]), None)
    if victim is None:
        return {"status": "unavailable", "accepted": False,
                "reason": "fixture has no unrelated record in a different three-character prefix shard"}
    root = directory / f"isolation-{source.root.name}"
    shutil.copytree(source.root, root)
    fixture = copy.copy(source)
    fixture.root = root
    fixture.env = dict(source.env, FAST_DOCKER_ROOT=str(root))
    fixture.host_network_id = hashlib.sha256(f"host/{root}".encode()).hexdigest()
    probe: dict = {"status": "running", "accepted": False, "root": str(root),
                   "unrelated_id": victim, "target_id": source.target_id,
                   "separate_prefix_shards": victim[:3] != source.target_id[:3],
                   "scope": "black-box access-isolation counterexample, not exact open/read-syscall counts",
                   "bounded_operations": {}, "negative_controls": {}}
    markers = {name: (root / "containers/.idx" / name).is_file() for name in ("v1", "a1", "r1")}
    probe["existing_index_markers"] = markers
    if not all(markers.values()):
        probe.update(status="unavailable", reason="ordinary index migrations did not establish all probe preconditions")
        return probe
    unrelated_path = root / "containers" / victim / "config.json"
    original = unrelated_path.read_bytes()
    corrupt = b"{ invalid fixture record\n"
    unrelated_path.write_bytes(corrupt)
    for operation in OPERATIONS:
        try:
            result, observation = exercise(fixture, operation)
            require(observation == references[operation], f"{operation}: unrelated corruption changed the normal output")
            require(unrelated_path.read_bytes() == corrupt, "operation silently replaced the malformed unrelated record")
            probe["bounded_operations"][operation] = compact_result(result) | {"normal_oracle_matches": True}
        except (CheckFailure, OSError, ValueError, KeyError) as error:
            probe["bounded_operations"][operation] = {"normal_oracle_matches": False, "error": str(error)}
            probe.update(status="failed", reason="bounded operation was affected by an unrelated malformed record")
            # A failed mutation might have changed this disposable fixture. Do
            # not manufacture later successes by silently repairing its state.
            return probe
    listed = fixture.run(["ps", "-a"])
    probe["negative_controls"]["full_listing_with_unrelated_corruption"] = compact_result(listed) | {
        "rejected": listed["returncode"] == 1 and bool(listed["stderr"].strip())}
    unrelated_path.write_bytes(original)
    target_path = root / "containers" / source.target_id / "config.json"
    target_path.write_bytes(corrupt)
    controls = {
        "target_name": ["inspect", TARGET],
        "target_full_id": ["inspect", source.target_id],
        "target_prefix": ["inspect", source.target_id[:12]],
        "target_update": ["update", "--memory", "64m", source.target_id],
        "target_rename": ["rename", source.target_id, "bench-corrupt-target"],
        "target_remove": ["rm", source.target_id],
        "target_name_reuse": fixture.create_args(TARGET),
    }
    for name, args in controls.items():
        result = fixture.run(args)
        probe["negative_controls"][name] = compact_result(result) | {
            "rejected": result["returncode"] == 1 and bool(result["stderr"].strip())}
    probe["target_corruption_preserved"] = target_path.exists() and target_path.read_bytes() == corrupt
    probe["negative_record_set_preserved"] = {
        path.name for path in (root / "containers").iterdir() if HEX_ID.fullmatch(path.name) and path.is_dir()
    } == set(source.ids)
    probe["accepted"] = (all(item["rejected"] for item in probe["negative_controls"].values())
                         and probe["target_corruption_preserved"] and probe["negative_record_set_preserved"])
    probe["status"] = "passed" if probe["accepted"] else "failed_negative_control"
    return probe


def binary_record(path: str, build_record: str | None, timeout: float) -> dict:
    binary = Path(path).resolve(strict=True)
    require(binary.is_file() and os.access(binary, os.X_OK), f"not an executable binary: {binary}")
    result = {"path": str(binary), "sha256": sha256_file(binary), "bytes": binary.stat().st_size,
              "version": checked(command(str(binary), ["--version"], dict(os.environ), timeout))["stdout"].strip(),
              "release_build_provenance": "unverified: a binary path or hash does not establish build flags"}
    if build_record:
        provenance = json.loads(Path(build_record).read_text())
        require(provenance.get("binary_sha256") == result["sha256"], "build record binary hash does not match supplied binary")
        require(provenance.get("exit_code") == 0 and "--release" in provenance.get("command", []),
                "build record does not show a successful production release build")
        result["release_build_provenance"] = provenance
    return result


def environment() -> dict:
    status = Path("/proc/self/status").read_text() if Path("/proc/self/status").exists() else ""
    return {"platform": platform.platform(), "uname": list(platform.uname()), "python": sys.version,
            "uid": os.getuid(), "gid": os.getgid(), "cpu_count": os.cpu_count(),
            "cpu_affinity": sorted(os.sched_getaffinity(0)) if hasattr(os, "sched_getaffinity") else None,
            "loadavg": list(os.getloadavg()) if hasattr(os, "getloadavg") else None,
            "perf_counter_resolution_seconds": time.get_clock_info("perf_counter").resolution,
            "process_constraints": [line for line in status.splitlines() if line.startswith(("Cap", "NoNewPrivs", "Seccomp"))],
            "relevant_environment": {name: os.environ.get(name) for name in ("TMPDIR", "FAST_DOCKER_ROOTLESS", "FAST_DOCKER_CGROUP_PARENT", "LANG", "LC_ALL", "TZ")}}


def parse_args():
    parser = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    parser.add_argument("--baseline", required=True)
    parser.add_argument("--candidate", required=True)
    parser.add_argument("--baseline-build-record", help="JSON provenance with command, exit_code and binary_sha256")
    parser.add_argument("--candidate-build-record", help="JSON provenance with command, exit_code and binary_sha256")
    parser.add_argument("--containers", nargs="+", type=int, default=[10, 10000])
    parser.add_argument("--samples", type=int, default=30, help="paired timing samples per operation and store size")
    parser.add_argument("--warmups", type=int, default=3)
    parser.add_argument("--work-samples", type=int, default=3, help="separate process-accounting samples per operation")
    parser.add_argument("--bootstrap", type=int, default=2000, help="percentile bootstrap resamples")
    parser.add_argument("--seed", type=int, default=1)
    parser.add_argument("--timeout", type=float, default=60)
    parser.add_argument("--work-dir", type=Path, help="parent for a new isolated temporary experiment directory")
    parser.add_argument("--strace", default=shutil.which("strace"), help="optional strace executable; availability is probed")
    parser.add_argument("--unavailable-work-record", type=Path,
                        help="reuse recorded strace/proc_io denials instead of retrying prohibited observations")
    parser.add_argument("--output", required=True, type=Path)
    parser.add_argument("--overwrite", action="store_true")
    parser.add_argument("--keep-root", action="store_true")
    parser.add_argument("--smoke", action="store_true", help="label this run as a harness check, not production performance evidence")
    args = parser.parse_args()
    if min(args.containers) < 1 or len(set(args.containers)) != len(args.containers):
        parser.error("--containers requires distinct positive counts")
    if min(args.samples, args.warmups, args.work_samples, args.bootstrap) < 1 or args.timeout <= 0:
        parser.error("sample, warmup, bootstrap counts and timeout must be positive")
    if args.output.exists() and not args.overwrite:
        parser.error("--output already exists; use a new path or --overwrite")
    args.output = args.output.resolve()
    args.output.parent.mkdir(parents=True, exist_ok=True)
    return args


def main() -> int:
    args = parse_args()
    experiment = Path(tempfile.mkdtemp(prefix="fast-docker-store-bench-", dir=args.work_dir)).resolve()
    report: dict = {"schema_version": 1, "status": "running", "purpose": "harness_smoke" if args.smoke else "production_comparison",
                    "started_unix_ns": time.time_ns(), "seed": args.seed, "experiment_root": str(experiment),
                    "script_sha256": sha256_file(Path(__file__)), "environment_start": environment(),
                    "parameters": {"containers": args.containers, "samples": args.samples, "warmups": args.warmups,
                                   "work_samples": args.work_samples, "bootstrap_resamples": args.bootstrap},
                    "method": {"timing": "warm-store CLI process spawn to exit, including stdout/stderr capture",
                               "order": "seeded first order, then alternating baseline/candidate pairs per operation",
                               "intervals": "95% percentile bootstrap; paired indices for baseline/candidate ratios",
                               "oracle": "direct config/state JSON reads, exact full-fixture audit before and after, mutation checks outside timing",
                               "normalizations": ["isolated store root and its derived builtin host-network ID", "import-time-dependent image and manifest IDs, checked against stored content hashes", "new create IDs and creation times", "generated name for anonymous create only", "internal top-level config incarnation only"],
                               "goal_verdict": "not assigned; two finite sizes and latency alone do not prove asymptotic independence",
                               "api": "not measured; this harness measures ordinary CLI processes"},
                    "sizes": [], "unverified": []}
    exit_code = 1
    try:
        report["binaries"] = {who: binary_record(getattr(args, who), getattr(args, who + "_build_record"), args.timeout)
                              for who in ("baseline", "candidate")}
        archive = experiment / "empty.tar"
        with tarfile.open(archive, "w"):
            pass
        report["fixture"] = {"kind": "empty image archive; native create templates; stopped/created offline clones",
                             "archive_sha256": sha256_file(archive), "archive_bytes": archive.stat().st_size,
                             "running_containers": 0, "shared_store_between_binaries": False}
        if args.unavailable_work_record:
            methods = json.loads(args.unavailable_work_record.read_text())
            require(all(methods.get(name, {}).get("available") is False for name in ("strace", "proc_io")),
                    "an unavailable-work record may only report unavailable strace and proc_io methods")
            methods["wait4"] = {"available": all(hasattr(os, name) for name in ("waitid", "WNOWAIT", "wait4")),
                                "scope": "CPU, faults and block I/O only; not a read-syscall or metadata-open count"}
            methods["unavailability_provenance"] = {"path": str(args.unavailable_work_record.resolve()),
                                                    "sha256": sha256_file(args.unavailable_work_record)}
        else:
            methods = probe_work_methods(experiment, args.timeout, args.strace)
        report["work_methods"] = methods
        read_work_available = methods["strace"]["available"] or methods["proc_io"]["available"]
        if not read_work_available:
            report["unverified"].append("N-independence of metadata-open/read-syscall work: both strace and /proc/PID/io unavailable")
        for who, binary in report["binaries"].items():
            if isinstance(binary["release_build_provenance"], str):
                report["unverified"].append(f"{who}: production release build provenance not supplied")
        all_fixtures: dict[int, dict[str, Fixture]] = {}
        for count in args.containers:
            created_ns = report["started_unix_ns"]
            fixtures = {who: Fixture(experiment / f"n{count}-{who}", info["path"], count, args.seed, created_ns, args.timeout)
                        for who, info in report["binaries"].items()}
            all_fixtures[count] = fixtures
            size: dict = {"containers": count, "fixtures": {}, "operations": {}}
            report["sizes"].append(size)
            for who, fixture in fixtures.items():
                size["fixtures"][who] = fixture.setup(archive)
            require(size["fixtures"]["baseline"]["audit_before"] == size["fixtures"]["candidate"]["audit_before"], "baseline and candidate logical fixtures differ")
            require(size["fixtures"]["baseline"]["image_fixture"]["logical_config_sha256"] == size["fixtures"]["candidate"]["image_fixture"]["logical_config_sha256"],
                    "baseline and candidate imported image contents differ")
            rng = random.Random(f"{args.seed}:{count}:order")
            for operation_index, operation in enumerate(OPERATIONS):
                op: dict = {"raw_pairs": [], "work": {}}
                size["operations"][operation] = op
                preflight = {who: exercise(fixture, operation)[1] for who, fixture in fixtures.items()}
                if preflight["baseline"] != preflight["candidate"]:
                    op["mismatch_observations"] = preflight
                require(preflight["baseline"] == preflight["candidate"], f"{operation}: output or persisted mutation differs between binaries")
                expected = preflight["baseline"]
                op["reference_observation"] = expected
                for _ in range(args.warmups):
                    for who, fixture in fixtures.items():
                        _, observed = exercise(fixture, operation)
                        require(observed == expected, f"{operation}: {who} warmup changed behavior")
                first = rng.choice(("baseline", "candidate"))
                other = "candidate" if first == "baseline" else "baseline"
                for sample_index in range(args.samples):
                    order = [first, other] if sample_index % 2 == 0 else [other, first]
                    pair: dict = {"pair": sample_index, "order": order}
                    op["raw_pairs"].append(pair)
                    for who in order:
                        def recorded(args):
                            result = fixtures[who].run(args)
                            pair[who] = compact_result(result) | {"oracle_and_output_match": False}
                            return result
                        try:
                            result, observed = exercise(fixtures[who], operation, recorded)
                            pair[who] = compact_result(result) | {"oracle_and_output_match": observed == expected}
                            if observed != expected:
                                pair[who]["mismatch_observations"] = {"expected": expected, "observed": observed}
                            require(observed == expected, f"{operation}: {who} timed sample changed behavior")
                        except (CheckFailure, OSError, ValueError, KeyError) as error:
                            pair.setdefault(who, {})["error"] = str(error)
                            raise
                values = {who: [pair[who]["elapsed_ns"] for pair in op["raw_pairs"]] for who in fixtures}
                summary_seed = args.seed + count * 31 + operation_index * 7
                op["summary"] = {who: summarize(samples, summary_seed + index, args.bootstrap)
                                 for index, (who, samples) in enumerate(values.items())}
                op["baseline_over_candidate"] = ratio(values["baseline"], values["candidate"], summary_seed + 2, args.bootstrap, True)
                print(f"N={count} {operation}: baseline={op['summary']['baseline']['median_ms']:.3f} ms, "
                      f"candidate={op['summary']['candidate']['median_ms']:.3f} ms", flush=True)
            # Tracing and output-file accounting happen after ALL timing at this
            # size, so their overhead never enters the ordinary timing samples.
            for operation, op in size["operations"].items():
                for who, fixture in fixtures.items():
                    op["work"][who] = collect_work(fixture, operation, op["reference_observation"], methods, experiment, args.work_samples)
            for who, fixture in fixtures.items():
                size["fixtures"][who]["audit_after"] = fixture.audit()
                require(size["fixtures"][who]["audit_after"] == size["fixtures"][who]["audit_before"], f"{who}: fixture changed after restored operations")
            write_report(args.output, report)
        if len(report["sizes"]) > 1:
            small = min(report["sizes"], key=lambda item: item["containers"])
            report["size_scaling"] = []
            for large in report["sizes"]:
                if large is small:
                    continue
                comparisons = {}
                for operation_index, operation in enumerate(OPERATIONS):
                    comparisons[operation] = {}
                    for who in ("baseline", "candidate"):
                        low = [pair[who]["elapsed_ns"] for pair in small["operations"][operation]["raw_pairs"]]
                        high = [pair[who]["elapsed_ns"] for pair in large["operations"][operation]["raw_pairs"]]
                        comparisons[operation][who] = ratio(high, low, args.seed + operation_index, args.bootstrap, False)
                report["size_scaling"].append({"small_n": small["containers"], "large_n": large["containers"],
                                                "ratio_direction": "large / small median latency", "operations": comparisons})
        largest = max(report["sizes"], key=lambda item: item["containers"])
        references = {operation: value["reference_observation"] for operation, value in largest["operations"].items()}
        report["access_isolation_probe"] = {
            who: access_isolation_probe(fixture, references, experiment)
            for who, fixture in all_fixtures[largest["containers"]].items()
        }
        report["binary_integrity_end"] = {}
        for who, binary in report["binaries"].items():
            final_hash = sha256_file(Path(binary["path"]))
            matches = final_hash == binary["sha256"]
            report["binary_integrity_end"][who] = {"sha256": final_hash, "matches_start": matches}
            require(matches, f"{who}: binary contents changed during the experiment")
        missing_work = []
        for size in report["sizes"]:
            for operation, op in size["operations"].items():
                for who, work in op["work"].items():
                    traced = work.get("strace")
                    trace_complete = traced is not None and traced["unresolved_relative_metadata_paths"] == 0
                    samples = work["accounting_samples"]
                    io_complete = len(samples) == args.work_samples and all(
                        {"rchar", "syscr"} <= set(sample["accounting"].get("proc_io", {})) for sample in samples)
                    if not (trace_complete or io_complete):
                        missing_work.append({"containers": size["containers"], "operation": operation, "variant": who})
        if missing_work and read_work_available:
            report["unverified"].append("read-work probe succeeded but some actual CLI operations lack complete read-work evidence")
        read_work_available = not missing_work
        report["work_evidence_completeness"] = {"complete": read_work_available, "missing": missing_work,
                                                "basis": "actual operation observations, not availability probe alone"}
        candidate_probe = report["access_isolation_probe"]["candidate"]
        report["checks"] = {"normal_fixture_oracles_and_compatibility": True,
                            "binary_hashes_unchanged": True,
                            "candidate_access_isolation": candidate_probe["accepted"],
                            "read_work_evidence_complete": read_work_available}
        if not args.smoke and not candidate_probe["accepted"]:
            report["status"] = "failed_candidate_access_isolation"
            exit_code = 1
        else:
            if args.smoke:
                probes_passed = all(probe["accepted"] for probe in report["access_isolation_probe"].values())
                report["status"] = "smoke_completed" if probes_passed else "smoke_completed_with_probe_failures"
            else:
                report["status"] = "measured" if read_work_available else "partial_missing_read_work"
            exit_code = 0 if args.smoke or read_work_available else 2
    except (CheckFailure, OSError, ValueError, KeyError, subprocess.SubprocessError) as error:
        report["status"] = "failed"
        report["error"] = f"{type(error).__name__}: {error}"
        print(report["error"], file=sys.stderr)
    finally:
        report["finished_unix_ns"] = time.time_ns()
        report["environment_end"] = environment()
        keep = args.keep_root or exit_code == 1
        report["fixture_retained"] = keep
        if not keep:
            shutil.rmtree(experiment)
        write_report(args.output, report)
    return exit_code


if __name__ == "__main__":
    sys.exit(main())
