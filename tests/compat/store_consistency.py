#!/usr/bin/env python3
"""Exercise concurrent container metadata through the real CLI and HTTP routes.

The fixture contains created (not running) containers and an imported empty
image. No registry or kernel container privileges are needed after CLI setup.
On an unprivileged Linux host that permits user namespaces, run the script
under `unshare --user --map-root-user`.

By default HTTP uses the production `system service` Unix listener. Where
listening is unavailable, --api-test-binary explicitly selects the existing
test server driver with inherited socketpairs. That mode exercises production
HTTP parsing/routing and concurrent server threads, but does NOT validate the
public listener or a running container. The report identifies the transport.
"""

from __future__ import annotations

import argparse
from concurrent.futures import ThreadPoolExecutor
import hashlib
import http.client
import json
import os
from pathlib import Path
import queue
import shutil
import socket
import subprocess
import tarfile
import tempfile
import threading
import time
import traceback
from urllib.parse import urlencode


def require(condition, message):
    if not condition:
        raise AssertionError(message)


class API:
    def __init__(self, binary, test_binary, root, env, clients=12):
        self.pool = queue.Queue()
        self.connections = []
        self.process = None
        self.log = (root / "api.log").open("wb")
        try:
            if test_binary:
                pairs = [socket.socketpair() for _ in range(clients)]
                server_env = dict(env, FAST_DOCKER_BENCH_FDS=",".join(str(s.fileno()) for _, s in pairs))
                try:
                    self.process = subprocess.Popen(
                        [test_binary, "--exact", "api::log_benchmark::serve_logs_benchmark", "--ignored", "--nocapture"],
                        env=server_env, pass_fds=tuple(s.fileno() for _, s in pairs),
                        stdout=self.log, stderr=subprocess.STDOUT,
                    )
                finally:
                    for _, server in pairs:
                        server.close()
                for client, _ in pairs:
                    client.settimeout(30)
                    conn = http.client.HTTPConnection("localhost", timeout=30)
                    conn.sock = client
                    conn.auto_open = 0
                    self.connections.append(conn)
            else:
                path = str(root / "api.sock")
                self.process = subprocess.Popen([binary, "system", "service", "--socket", path], env=env,
                                                stdout=self.log, stderr=subprocess.STDOUT)
                deadline = time.monotonic() + 30
                while not os.path.exists(path):
                    if self.process.poll() is not None or time.monotonic() >= deadline:
                        raise RuntimeError((root / "api.log").read_text())
                    time.sleep(0.02)
                for _ in range(clients):
                    client = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
                    client.settimeout(30)
                    client.connect(path)
                    conn = http.client.HTTPConnection("localhost", timeout=30)
                    conn.sock, conn.auto_open = client, 0
                    self.connections.append(conn)
            for conn in self.connections:
                self.pool.put(conn)
            status, body = self.request("GET", "/_ping")
            require((status, body) == (200, b"OK"), f"API readiness: {status} {body!r}")
        except BaseException:
            self.close()
            raise

    def request(self, method, path, body=None):
        conn = self.pool.get(timeout=30)
        try:
            data = json.dumps(body).encode() if body is not None else None
            conn.request(method, path, data, {"Content-Type": "application/json"} if data is not None else {})
            response = conn.getresponse()
            return response.status, response.read()
        finally:
            self.pool.put(conn)

    def expect(self, status, method, path, body=None):
        got, data = self.request(method, path, body)
        require(got == status, f"{method} {path}: expected {status}, got {got}: {data!r}")
        return json.loads(data) if data else None

    def close(self):
        for conn in self.connections:
            conn.close()
        if self.process is not None:
            self.process.terminate()
            try:
                self.process.wait(timeout=5)
            except subprocess.TimeoutExpired:
                self.process.kill()
                self.process.wait(timeout=5)
        self.log.close()


class Suite:
    def __init__(self, binary, test_binary, root, rounds):
        self.binary, self.root, self.rounds = binary, root, rounds
        self.env = dict(os.environ, FAST_DOCKER_ROOT=str(root))
        archive = root / "empty.tar"
        with tarfile.open(archive, "w"):
            pass
        self.cli("import", str(archive), "store-fixture:latest")
        self.cid = self.create("target", volume=True)
        self.api = API(binary, test_binary, root, self.env)

    def cli(self, *args, success=True):
        p = subprocess.run([self.binary, *args], env=self.env, capture_output=True, text=True, timeout=30)
        if success:
            require(p.returncode == 0, f"CLI {args}: {p.returncode}: {p.stderr}")
        else:
            require(p.returncode != 0, f"CLI unexpectedly succeeded: {args}: {p.stdout}")
        return p.stdout.strip()

    def create(self, name, volume=False):
        extra = ["--mount", "type=volume,source=store-data,target=/data"] if volume else []
        return self.cli("create", "--name", name, "--network", "none", "--label", "suite=store",
                        *extra, "store-fixture", "true")

    @staticmethod
    def simultaneous(actions):
        barrier = threading.Barrier(len(actions))
        def call(action):
            barrier.wait(timeout=30)
            return action()
        with ThreadPoolExecutor(max_workers=len(actions)) as pool:
            futures = [pool.submit(call, action) for action in actions]
            return [future.result(timeout=60) for future in futures]

    def updates(self):
        for i in range(self.rounds):
            memory, shares, pids = 16 * 1024 * 1024 + i, 512 + i, 128 + i
            swap, quota, period = 32 * 1024 * 1024 + i, 200000 + i, 100000 + i
            name = f"renamed-{i}"
            update = f"/containers/{self.cid}/update"
            self.simultaneous([
                lambda: self.cli("update", "--memory", str(memory), self.cid),
                lambda: self.cli("update", "--cpu-shares", str(shares), self.cid),
                lambda: self.cli("update", "--pids-limit", str(pids), self.cid),
                lambda: self.api.expect(200, "POST", update, {"MemorySwap": swap}),
                lambda: self.api.expect(200, "POST", update, {"CpuQuota": quota}),
                lambda: self.api.expect(200, "POST", update, {"CpuPeriod": period}),
                lambda: self.api.expect(200, "POST", update, {"RestartPolicy": {"Name": "on-failure", "MaximumRetryCount": 3 + i}}),
                lambda: self.cli("rename", self.cid, name),
            ])
            config = json.loads((self.root / "containers" / self.cid / "config.json").read_bytes())
            expected = {"memory": memory, "cpu_shares": shares, "pids_limit": pids, "memory_swap": swap,
                        "cpu_quota": quota, "cpu_period": period, "restart_policy": "on-failure", "restart_max": 3 + i}
            require(config["name"] == name, f"round {i}: rename was overwritten: {config['name']}")
            actual = {key: config["spec"][key] for key in expected}
            require(actual == expected, f"round {i}: successful updates lost: {actual} != {expected}")
            inspected = self.api.expect(200, "GET", f"/containers/{name}/json")
            require(inspected["Id"] == self.cid and inspected["HostConfig"]["Memory"] == memory, "HTTP inspect differs from committed config")
        return {"rounds": self.rounds, "successful_updates_checked": self.rounds * 8}

    def creates(self):
        for i in range(self.rounds):
            name = f"contended-name-{i}"
            def create_cli():
                p = subprocess.run([self.binary, "create", "--name", name, "--network", "none", "store-fixture", "true"],
                                   env=self.env, capture_output=True, text=True, timeout=30)
                return p.returncode == 0, p.stderr
            def create_api():
                status, data = self.api.request("POST", "/containers/create?" + urlencode({"name": name}),
                                                {"Image": "store-fixture", "Cmd": ["true"], "HostConfig": {"NetworkMode": "none"}})
                return status == 201, data.decode()
            outcomes = self.simultaneous([create_cli, create_api] * 4)
            require(sum(ok for ok, _ in outcomes) == 1, f"duplicate name creation: {outcomes}")
            require(all(ok or "already in use" in error for ok, error in outcomes), f"unexpected create failure: {outcomes}")
            self.cli("rm", name)
        return {"rounds": self.rounds, "contenders_per_name": 8}

    def deletes(self):
        observed = {200: 0, 404: 0}
        for i in range(self.rounds):
            cid = self.create(f"delete-race-{i}")
            statuses = self.simultaneous([
                lambda: self.api.request("POST", f"/containers/{cid}/update", {"Memory": 16777216})[0],
                lambda: self.api.request("DELETE", f"/containers/{cid}")[0],
            ])
            require(statuses[0] in observed and statuses[1] == 204, f"delete/update responses: {statuses}")
            observed[statuses[0]] += 1
            require(not (self.root / "containers" / cid).exists(), f"deleted container resurrected: {cid}")
            self.api.expect(404, "POST", f"/containers/{cid}/update", {"Memory": 33554432})
            require(not (self.root / "containers" / cid).exists(), "late update recreated directory")
        return {"rounds": self.rounds, "update_responses": observed}

    def errors(self):
        directory = self.root / "containers" / self.cid
        state = directory / "state.json"
        previous = state.read_bytes()
        corrupt = b'{"status":'
        try:
            state.write_bytes(corrupt)
            self.api.expect(500, "GET", f"/containers/{self.cid}/json")
            self.api.expect(500, "POST", f"/containers/{self.cid}/update", {"Memory": 16777216})
            self.cli("update", "--memory", "16777216", self.cid, success=False)
            require(state.read_bytes() == corrupt, "corrupt state was overwritten")
        finally:
            state.write_bytes(previous)

        # Receiving the streaming headers proves that lookup succeeded before
        # the fault. A later read error must be an Error response, not exit 0.
        conn = self.api.pool.get(timeout=30)
        try:
            conn.request("POST", f"/containers/{self.cid}/wait?condition=next-exit", b"")
            response = conn.getresponse()
            require(response.status == 200, "wait did not enter the streaming protocol")
            state.write_bytes(corrupt)
            result = json.loads(response.read())
            require(result["StatusCode"] == -1 and result["Error"]["Message"], f"wait masked a store failure: {result}")
        finally:
            state.write_bytes(previous)
            # Streaming responses close their connection. A socketpair has
            # no listener to reconnect to, so retire this dedicated client.
            conn.close()
            self.api.connections.remove(conn)

        self.api.expect(409, "DELETE", "/volumes/store-data")
        require((self.root / "containers" / ".idx" / "a1").is_file(), "attribute index was not migrated before the fault")
        data = self.root / "volumes" / "store-data" / "_data" / "keep"
        data.write_bytes(b"must survive every failed destructive decision\n")
        digest = hashlib.sha256(b"v" + len(b"store-data").to_bytes(8, "little") + b"store-data").hexdigest()[:32]
        bucket = self.root / "containers" / ".idx" / "a" / digest
        backup = self.root / "bucket-backup"
        bucket.rename(backup)
        try:
            bucket.write_bytes(b"not a directory")
            self.api.expect(500, "DELETE", "/volumes/store-data")
            self.cli("volume", "rm", "store-data", success=False)
            require(data.exists(), "unreadable volume index allowed data removal")
        finally:
            bucket.unlink()
            backup.rename(bucket)

        config = directory / "config.json"
        previous = config.read_bytes()
        try:
            config.write_bytes(b'{"invalid":')
            self.api.expect(500, "DELETE", "/volumes/store-data")
            self.api.expect(500, "DELETE", f"/containers/{self.cid}")
            self.cli("inspect", self.cid, success=False)
            self.cli("volume", "prune", "--all", "--force", success=False)
            require(data.exists() and config.read_bytes() == b'{"invalid":', "corrupt record authorized deletion")
            boot = self.root / "boot_id"
            previous_boot = boot.read_bytes()
            boot.unlink()
            try:
                self.cli("ps", "--all", success=False)
                require(not boot.exists(), "failed boot recovery was marked complete")
            finally:
                boot.write_bytes(previous_boot)
        finally:
            config.write_bytes(previous)
        self.api.expect(200, "GET", "/containers/json")
        for name, method, path in (("v1", "GET", f"/containers/{self.cid}/json"),
                                   ("a1", "DELETE", "/volumes/store-data"),
                                   ("r1", "GET", "/containers/json")):
            marker = self.root / "containers" / ".idx" / name
            saved = marker.read_bytes()
            marker.unlink()
            marker.mkdir()
            try:
                self.api.expect(500, method, path)
            finally:
                marker.rmdir()
                marker.write_bytes(saved)
        require(data.read_bytes() == b"must survive every failed destructive decision\n", "volume payload changed")
        return {"faults": ["corrupt state", "corruption during streamed wait", "non-directory volume index", "corrupt in-use config", "invalid v1/a1/r1 markers"],
                "volume_payload_preserved": True, "failed_boot_recovery_not_committed": True}

    def network_metadata(self):
        # These are valid stopped-container network records. Physical endpoint
        # creation is deliberately not claimed; that requires the network E2E.
        networks = self.root / "networks"
        networks.mkdir(exist_ok=True)
        for i, name in enumerate(("fixture-a", "fixture-b"), 1):
            (networks / f"{name}.json").write_text(json.dumps({
                "id": f"{i:064x}", "name": name, "driver": "bridge", "bridge": f"fxt{i}",
                "subnet": f"10.{90+i}.0.0/24", "gateway": f"10.{90+i}.0.1", "created": i,
            }))
        cid = self.cli("create", "--name", "network-target", "--network", "bridge", "store-fixture", "true")
        for i in range(self.rounds):
            self.simultaneous([
                lambda: self.cli("network", "connect", "fixture-a", cid),
                lambda: self.api.expect(200, "POST", "/networks/fixture-b/connect", {"Container": cid}),
                lambda: self.cli("update", "--memory", str(16777216 + i), cid),
                lambda: self.cli("rename", cid, f"network-on-{i}"),
            ])
            config = json.loads((self.root / "containers" / cid / "config.json").read_bytes())
            require(sorted(n["name"] for n in config["spec"]["extra_networks"]) == ["fixture-a", "fixture-b"], "parallel network attachments lost")
            require(config["spec"]["memory"] == 16777216 + i and config["name"] == f"network-on-{i}", "network update overwrote independent changes")
            self.simultaneous([
                lambda: self.api.expect(200, "POST", "/networks/fixture-a/disconnect", {"Container": cid}),
                lambda: self.cli("network", "disconnect", "fixture-b", cid),
                lambda: self.cli("update", "--cpu-shares", str(512 + i), cid),
                lambda: self.cli("rename", cid, f"network-off-{i}"),
            ])
            config = json.loads((self.root / "containers" / cid / "config.json").read_bytes())
            require(config["spec"]["extra_networks"] == [], "parallel disconnections lost")
            require(config["spec"]["cpu_shares"] == 512 + i and config["name"] == f"network-off-{i}", "disconnect overwrote independent changes")
            outcomes = self.simultaneous([
                lambda: self.api.request("POST", "/networks/fixture-a/connect", {"Container": cid})
                for _ in range(8)
            ])
            require(sum(status == 200 for status, _ in outcomes) == 1, f"duplicate network connect succeeded: {outcomes}")
            require(all(status == 200 or b"already exists" in body for status, body in outcomes), f"unexpected network conflict: {outcomes}")
            config = json.loads((self.root / "containers" / cid / "config.json").read_bytes())
            require([n["name"] for n in config["spec"]["extra_networks"]] == ["fixture-a"], "duplicate attachment was committed")
            outcomes = self.simultaneous([
                lambda: self.api.request("POST", "/networks/fixture-a/disconnect", {"Container": cid})
                for _ in range(8)
            ])
            require(sum(status == 200 for status, _ in outcomes) == 1, f"duplicate network disconnect succeeded: {outcomes}")
            require(all(status == 200 or b"not connected" in body for status, body in outcomes), f"unexpected disconnect conflict: {outcomes}")
            config = json.loads((self.root / "containers" / cid / "config.json").read_bytes())
            require(config["spec"]["extra_networks"] == [], "contended disconnect left an attachment")
        self.cli("rm", cid)
        return {"rounds": self.rounds, "same_network_contenders": 8, "kernel_endpoints_exercised": False}

    def compose(self):
        compose = self.root / "compose.yaml"
        compose.write_text("services:\n  one:\n    image: store-fixture\n    command: ['true']\n    network_mode: none\n  two:\n    image: store-fixture\n    command: ['true']\n    network_mode: none\n")
        command = ("compose", "-f", str(compose), "-p", "store-consistency")
        self.cli(*command, "create")
        ids = self.cli("ps", "-aq", "--no-trunc", "--filter", "label=com.docker.compose.project=store-consistency").splitlines()
        require(len(ids) == 2, f"Compose create/index result: {ids}")
        self.simultaneous([lambda cid=cid: self.cli("update", "--memory", "16777216", cid) for cid in ids])
        self.cli(*command, "ps", "--all", "--format", "json")
        self.cli(*command, "down")
        require(not self.cli("ps", "-aq", "--filter", "label=com.docker.compose.project=store-consistency"), "Compose down left containers")
        return {"created_updated_removed": 2, "transport": "production Compose in-process Engine API"}

    def indexes(self):
        records = [json.loads(path.read_bytes()) for path in (self.root / "containers").glob("*/config.json") if not path.parent.name.startswith(".")]
        expected = sorted(c["id"] for c in records)
        actual = sorted(self.cli("ps", "-aq", "--no-trunc").splitlines())
        require(actual == expected, f"CLI list differs from committed records: {actual} != {expected}")
        listed = self.api.expect(200, "GET", "/containers/json?all=1")
        require(sorted(c["Id"] for c in listed) == expected, "HTTP list differs from independent store scan")
        labels = sorted(c["id"] for c in records if c["spec"]["labels"].get("suite") == "store")
        listed = self.api.expect(200, "GET", "/containers/json?" + urlencode({"all": "1", "filters": json.dumps({"label": ["suite=store"]})}))
        require(sorted(c["Id"] for c in listed) == labels, "attribute index differs from independent store scan")
        for config in records:
            for reference in (config["id"], config["id"][:12], config["name"]):
                inspected = self.api.expect(200, "GET", f"/containers/{reference}/json")
                require(inspected["Id"] == config["id"], f"wrong indexed lookup: {reference}")
        require(self.api.expect(200, "GET", "/containers/json") == [], "created containers appeared in live index")
        return {"records_checked": len(records), "lookup_forms": ["name", "full ID", "12-character prefix"], "label_and_live_checked": True}


def main():
    parser = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    parser.add_argument("--binary", required=True)
    parser.add_argument("--api-test-binary")
    parser.add_argument("--rounds", type=int, default=30)
    parser.add_argument("--cases", default="updates,creates,deletes,errors,network_metadata,compose,indexes")
    parser.add_argument("--output", required=True)
    args = parser.parse_args()
    require(args.rounds > 0, "rounds must be positive")
    output = Path(args.output).resolve()
    require(not output.exists(), f"refusing to overwrite {output}")
    binary = str(Path(args.binary).resolve())
    test_binary = str(Path(args.api_test_binary).resolve()) if args.api_test_binary else None
    report = {"binary": binary, "binary_sha256": hashlib.sha256(Path(binary).read_bytes()).hexdigest(),
              "api_test_binary": test_binary,
              "api_test_binary_sha256": hashlib.sha256(Path(test_binary).read_bytes()).hexdigest() if test_binary else None,
              "http_transport": "inherited socketpairs / production HTTP handler" if test_binary else "production Unix listener",
              "running_containers_exercised": False, "rounds": args.rounds, "cases_requested": args.cases.split(","),
              "results": {}, "complete": False}
    suite = None
    root = Path(tempfile.mkdtemp(prefix="fast-docker-store-api-"))
    try:
        suite = Suite(binary, test_binary, root, args.rounds)
        for case in report["cases_requested"]:
            require(case in {"updates", "creates", "deletes", "errors", "network_metadata", "compose", "indexes"}, f"unknown case {case}")
            report["results"][case] = getattr(suite, case)()
            print(f"PASS {case}", flush=True)
        report["complete"] = True
    except Exception:
        report["error"] = traceback.format_exc()
        print(report["error"], flush=True)
    finally:
        if suite is not None:
            suite.api.close()
        if (root / "api.log").exists():
            report["server_log"] = (root / "api.log").read_text(errors="replace")
        shutil.rmtree(root)
        output.parent.mkdir(parents=True, exist_ok=True)
        output.write_text(json.dumps(report, indent=2) + "\n")
    return 0 if report["complete"] else 1


if __name__ == "__main__":
    raise SystemExit(main())
