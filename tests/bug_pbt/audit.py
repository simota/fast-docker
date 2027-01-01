#!/usr/bin/env python3
"""Checks that the history is fully audited for past bugs.

Every non-merge commit that changes the product must be named by a record in
tests/bug_pbt/bugs/ or have a reason in tests/bug_pbt/audit.json why it fixed no bug.
A commit changes the product when it touches a path of PRODUCT outside TESTS; commits
that only touch tests, benchmarks, documents, CI or tools need no entry. Hashes named
by records or by audit.json must exist. Needs the whole history (git fetch --unshallow).
Exit status: 0 complete, 1 a commit is missing or unknown, 2 the history is shallow.
"""
import glob
import json
import os
import subprocess
import sys

REPO = os.path.abspath(os.path.join(os.path.dirname(__file__), "..", ".."))
PRODUCT = ("src/", "init/", "build.rs", "Cargo.toml", "Cargo.lock", "scripts/vm-assets.sh", "scripts/fast-docker.entitlements", "scripts/zig-cc")
TESTS = ("src/bug_pbt/",)


def git(*args):
    return subprocess.run(["git", "-C", REPO, *args], check=True, capture_output=True, text=True).stdout


def history():
    commits = []
    for block in git("log", "--no-merges", "--name-only", "--format=%x00%H%x01%s%x01").split("\0")[1:]:
        commit, subject, files = block.split("\1")
        product = any(f.startswith(PRODUCT) and not f.startswith(TESTS) for f in files.split())
        commits.append((commit, subject, product))
    return commits


def main():
    if git("rev-parse", "--is-shallow-repository").strip() == "true":
        print("the history is shallow: run git fetch --unshallow")
        return 2
    records = {}
    for path in glob.glob(os.path.join(REPO, "tests/bug_pbt/bugs/*.json")):
        bug = json.load(open(path))
        for commit in bug["commits"]:
            records.setdefault(commit, []).append(bug["id"])
    no_bug = json.load(open(os.path.join(REPO, "tests/bug_pbt/audit.json")))
    commits = history()
    errors = []
    for named, where in [(records, "records"), (no_bug, "audit.json")]:
        for prefix in named:
            if sum(c.startswith(prefix) for c, _, _ in commits) != 1:
                errors.append(f"{prefix} in {where} names no single non-merge commit")
    recorded = excluded = other = 0
    for commit, subject, product in commits:
        in_records = any(commit.startswith(p) for p in records)
        reason = next((r for p, r in no_bug.items() if commit.startswith(p)), None)
        if in_records and reason is not None:
            errors.append(f"{commit[:7]} is in a record and in audit.json")
        recorded += in_records
        excluded += not in_records and bool(reason)
        if not in_records and not reason:
            if product:
                errors.append(f"{commit[:7]} changes the product without a record or a reason: {subject}")
            else:
                other += 1
    for e in errors:
        print(f"ERROR {e}")
    print(f"{len(commits)} commits: {recorded} in records, {excluded} without a bug, {other} outside the product, {len(errors)} errors")
    return 1 if errors else 0


if __name__ == "__main__":
    sys.exit(main())
