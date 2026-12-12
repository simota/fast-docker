#!/usr/bin/env python3
"""Build timing and allocation drivers from real sources and Cargo artifacts.

First record artifacts from the unmodified release dependency build:
  cargo build --release --locked --message-format=json > artifacts.jsonl
Then pass that artifact file, the source tree and an output prefix here.
The selected dependencies and rustc flags are identical for both revisions.
"""

import argparse
import hashlib
import json
import os
from pathlib import Path
import subprocess


def digest(path):
    return hashlib.sha256(path.read_bytes()).hexdigest()


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--source", type=Path, required=True)
    parser.add_argument("--artifacts", type=Path, required=True)
    parser.add_argument("--output-prefix", type=Path, required=True)
    parser.add_argument("--rustc", default="rustc")
    args = parser.parse_args()
    source = args.source.resolve(strict=True)
    driver = Path(__file__).with_name("bench_components.rs").resolve(strict=True)
    dependencies = {}
    search_paths = set()
    wanted = {"anyhow", "serde", "serde_json", "libc"}
    for line in args.artifacts.read_text().splitlines():
        item = json.loads(line)
        if item.get("reason") != "compiler-artifact":
            continue
        for filename in item["filenames"]:
            if filename.endswith((".rlib", ".so", ".dylib", ".dll")):
                search_paths.add(Path(filename).resolve(strict=True).parent)
        name = item["target"]["name"]
        if name in wanted:
            libraries = [Path(p).resolve(strict=True) for p in item["filenames"] if p.endswith(".rlib")]
            if len(libraries) != 1:
                raise ValueError(f"expected one release rlib for {name}: {libraries}")
            dependencies[name] = libraries[0]
    if set(dependencies) != wanted:
        raise ValueError(f"missing release artifacts: {wanted - set(dependencies)}")
    release_roots = {next((parent for parent in path.parents if parent.name == "release"), None) for path in dependencies.values()}
    if None in release_roots or len(release_roots) != 1:
        raise ValueError("dependencies must come from a single Cargo release build")
    prefix = args.output_prefix.resolve()
    prefix.parent.mkdir(parents=True, exist_ok=True)
    flags = ["--edition=2021", "--crate-name=fast_docker_component_bench", "--check-cfg=cfg(bench_alloc)", "--check-cfg=cfg(test)", "-D", "warnings",
             "-C", "opt-level=3", "-C", "lto=fat", "-C", "codegen-units=1",
             "-C", "panic=abort", "-C", "strip=symbols"]
    for directory in sorted(search_paths):
        flags.extend(["-L", f"dependency={directory}"])
    for name, path in sorted(dependencies.items()):
        flags.extend(["--extern", f"{name}={path}"])
    environment = dict(os.environ, FAST_DOCKER_BENCH_SOURCE=str(source))
    record = {"rustc": subprocess.check_output([args.rustc, "-Vv"], text=True),
              "driver_sha256": digest(driver), "source": str(source),
              "source_sha256": {name: digest(source / name) for name in ("src/format.rs", "src/vmproto.rs", "Cargo.toml", "Cargo.lock")},
              "dependencies": {name: {"path": str(path), "sha256": digest(path)} for name, path in dependencies.items()},
              "builds": []}
    for suffix, extra in (("timing", []), ("alloc", ["--cfg=bench_alloc"])):
        output = prefix.with_name(prefix.name + "-" + suffix)
        command = [args.rustc, str(driver), *flags, *extra, "-o", str(output)]
        subprocess.run(command, env=environment, check=True)
        record["builds"].append({"kind": suffix, "command": command, "path": str(output), "sha256": digest(output), "bytes": output.stat().st_size})
    prefix.with_name(prefix.name + "-build.json").write_text(json.dumps(record, indent=2) + "\n")
    print(json.dumps({"source": str(source), "binaries": [{key: build[key] for key in ("kind", "path", "sha256", "bytes")} for build in record["builds"]]}))


if __name__ == "__main__":
    main()
