#!/usr/bin/env python3
"""Compare fdock's command-line surface between two binaries.

Walks every subcommand listed by `--help` (recursively) and compares, for
each command path, the output and exit status of `--help` and of an unknown
flag (both stop at argument parsing, so nothing is executed). Used to check that changes to how
the clap command tree is built (e.g. deferred subcommands) leave help, usage
and error text unchanged.

  tests/compat/cli_help_diff.py BASELINE_FDOCK CANDIDATE_FDOCK
"""
import os
import re
import subprocess
import sys
import tempfile


def run(binary, args, env):
    p = subprocess.run([binary, *args], capture_output=True, env=env, timeout=30, stdin=subprocess.DEVNULL)
    return p.returncode, p.stdout, p.stderr


def as_fdock(binary: str) -> str:
    """A path to `binary` whose file name is `fdock` (clap prints argv[0]'s name)."""
    d = tempfile.mkdtemp(prefix="fdock-bin-")
    os.symlink(os.path.abspath(binary), os.path.join(d, "fdock"))
    return os.path.join(d, "fdock")


def subcommands(help_text: str) -> list[str]:
    out, on = [], False
    for line in help_text.splitlines():
        if re.match(r"^(Commands|Management Commands):", line):
            on = True
            continue
        if on:
            m = re.match(r"^  ([a-z][a-z0-9-]*)(,|\s|$)", line)
            if m:
                out.append(m.group(1))
            elif line and not line.startswith(" "):
                on = False
    return out


def main() -> int:
    base, cand = as_fdock(sys.argv[1]), as_fdock(sys.argv[2])
    env = dict(os.environ, FDOCK_ROOT=tempfile.mkdtemp(prefix="fdock-help-"))
    todo, seen, diffs, checked = [[]], set(), 0, 0
    while todo:
        path = todo.pop()
        if tuple(path) in seen or len(path) > 4:
            continue
        seen.add(tuple(path))
        for extra in (["--help"], ["--definitely-not-a-flag"]):
            a = run(base, path + extra, env)
            b = run(cand, path + extra, env)
            checked += 1
            if a != b:
                diffs += 1
                print(f"DIFF {' '.join(path + extra)}\n  base: {a}\n  cand: {b}")
        rc, out, err = run(cand, path + ["--help"], env)
        if rc != 0:
            print(f"Cannot enumerate help for {' '.join(path) or 'fdock'}: exit {rc}: {err.decode(errors='replace')}")
            return 1
        commands = subcommands(out.decode())
        if not path and not commands:
            print("Cannot enumerate fdock commands: the top-level help contains no subcommands")
            return 1
        for s in commands:
            todo.append(path + [s])
    print(f"{len(seen)} command paths, {checked} invocations, {diffs} differences")
    return 1 if diffs else 0


if __name__ == "__main__":
    sys.exit(main())
