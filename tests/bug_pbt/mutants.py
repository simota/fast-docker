#!/usr/bin/env python3
"""Detection power of the past-bug property tests.

For every mutant listed in tests/bug_pbt/bugs/*.json: copy the crate to a scratch
directory, apply the mutant's edits, build, and run the mutant's test. The mutant is
KILLED when the build succeeds and the test fails; SURVIVED when the test passes;
INVALID when an edit anchor is not found exactly once or the build fails.
Before any mutant, every referenced test must pass on the unmodified copy.

  tests/bug_pbt/mutants.py                 unprivileged mutants
  tests/bug_pbt/mutants.py --system        system mutants only (root, cgroup2)
  tests/bug_pbt/mutants.py D-34 A-07       selected bugs
  tests/bug_pbt/mutants.py --jobs 3        parallel scratch copies

Proptest runs with a fixed seed (PROPTEST_RNG_SEED, default 1) and without failure
persistence, so a kill never depends on a saved regression seed.
"""
import argparse
import concurrent.futures
import glob
import json
import os
import re
import shutil
import signal
import subprocess
import sys
import tempfile
import time

REPO = os.path.abspath(os.path.join(os.path.dirname(__file__), "..", ".."))
COPY = ["src", "init", "tests", "build.rs", "Cargo.toml", "Cargo.lock", ".cargo", "scripts"]


def load(ids):
    bugs = []
    for p in sorted(glob.glob(os.path.join(REPO, "tests/bug_pbt/bugs/*.json"))):
        b = json.load(open(p))
        if ids and b["id"] not in ids:
            continue
        bugs.append(b)
    return bugs


def fresh_copy(work):
    if os.path.exists(work):
        shutil.rmtree(work)
    os.makedirs(work)
    for c in COPY:
        s = os.path.join(REPO, c)
        if os.path.isdir(s):
            shutil.copytree(s, os.path.join(work, c), ignore=shutil.ignore_patterns("target"))
        elif os.path.exists(s):
            shutil.copy2(s, os.path.join(work, c))


def restore(work, files):
    for f in files:
        shutil.copy2(os.path.join(REPO, f), os.path.join(work, f))


def apply(work, edits):
    for e in edits:
        p = os.path.join(work, e["file"])
        s = open(p).read()
        n = s.count(e["old"])
        if n != 1:
            return f"anchor found {n} times in {e['file']}: {e['old'][:80]!r}"
        s = s.replace(e["old"], e["new"])
        open(p, "w").write(s)
    return None


def env_for(target, seed):
    env = dict(os.environ)
    env["CARGO_TARGET_DIR"] = target
    env["PROPTEST_RNG_SEED"] = str(seed)
    env["PROPTEST_DISABLE_FAILURE_PERSISTENCE"] = "1"
    return env


def cargo_test(work, target, test, system, seed, timeout):
    env = env_for(target, seed)
    if system:
        build = ["cargo", "test", "--test", "bug_pbt_system", "--no-run", "--quiet"]
        run = [os.path.join(work, "scripts/bug_pbt_system.sh"), test]
        env["FAST_DOCKER_SYSTEM_PBT_NO_BUILD"] = "0"
    else:
        build = ["cargo", "test", "--bin", "fast-docker", "--no-run", "--quiet"]
        run = ["cargo", "test", "--quiet", "--bin", "fast-docker", test, "--", "--test-threads=4"]
    b = subprocess.run(build, cwd=work, env=env, capture_output=True, text=True)
    if b.returncode != 0:
        return "build-failed", b.stderr[-3000:]
    # Own process group, so a timeout kills the test binary and every other
    # descendant (which could otherwise keep the system-test flock held and
    # make later mutants time out), not just cargo or the wrapper script.
    p = subprocess.Popen(run, cwd=work, env=env, stdout=subprocess.PIPE, stderr=subprocess.PIPE,
                         text=True, start_new_session=True)
    try:
        stdout, stderr = p.communicate(timeout=timeout)
    except subprocess.TimeoutExpired:
        try:
            os.killpg(p.pid, signal.SIGKILL)
        except ProcessLookupError:
            pass
        p.communicate()
        return "timeout", ""
    r = subprocess.CompletedProcess(run, p.returncode, stdout, stderr)
    out = r.stdout + r.stderr
    ran = sum(int(a) + int(b) for a, b in re.findall(r"test result: \w+\. (\d+) passed; (\d+) failed", out))
    if ran == 0:
        return "no-tests", out[-2000:]
    return ("passed" if r.returncode == 0 else "failed"), out[-3000:]


def run_group(idx, bugs, args):
    work = os.path.join(args.scratch, f"w{idx}")
    target = os.path.join(REPO, "target", "bug-pbt", f"t{idx}")
    fresh_copy(work)
    results = []
    for b in bugs:
        for m in b.get("mutants", []):
            files = sorted({e["file"] for e in m["edits"]})
            restore(work, files)
            err = apply(work, m["edits"])
            t0 = time.time()
            if err:
                verdict, detail = "INVALID", err
            else:
                status, detail = cargo_test(work, target, m["test"], m.get("system", False), args.seed, args.timeout)
                verdict = {"failed": "KILLED", "passed": "SURVIVED", "no-tests": "INVALID",
                           "build-failed": "INVALID", "timeout": "KILLED-TIMEOUT"}[status]
                if status == "no-tests":
                    detail = "filter matched no test: " + detail
            restore(work, files)
            r = {"bug": b["id"], "mutant": m["name"], "kind": m.get("kind"), "test": m["test"],
                 "system": m.get("system", False), "verdict": verdict, "seconds": round(time.time() - t0, 1)}
            if verdict != "KILLED":
                r["detail"] = detail[-1500:]
            print(f"{verdict:15} {b['id']:6} {m['name']}", flush=True)
            results.append(r)
    return results


def baseline(bugs, args):
    """Every referenced test passes on the unmodified tree (same seed)."""
    work = os.path.join(args.scratch, "w0")
    target = os.path.join(REPO, "target", "bug-pbt", "t0")
    fresh_copy(work)
    failures = []
    tests = sorted({(m["test"], m.get("system", False)) for b in bugs for m in b.get("mutants", [])})
    for test, system in tests:
        status, detail = cargo_test(work, target, test, system, args.seed, args.timeout)
        if status != "passed":
            failures.append({"test": test, "status": status, "detail": detail[-1500:]})
            print(f"BASELINE {status}: {test}", flush=True)
    return failures


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("ids", nargs="*")
    ap.add_argument("--system", action="store_true", help="run only system mutants")
    ap.add_argument("--all", action="store_true", help="run unprivileged and system mutants")
    ap.add_argument("--jobs", type=int, default=1)
    ap.add_argument("--seed", type=int, default=1)
    ap.add_argument("--timeout", type=int, default=600)
    ap.add_argument("--out", default=os.path.join(REPO, "target/bug-pbt/mutants.json"))
    ap.add_argument("--skip-baseline", action="store_true")
    args = ap.parse_args()
    bugs = load(set(args.ids))
    for b in bugs:
        if not args.all:
            b["mutants"] = [m for m in b.get("mutants", []) if bool(m.get("system", False)) == args.system]
    bugs = [b for b in bugs if b.get("mutants")]
    os.makedirs(os.path.dirname(args.out), exist_ok=True)
    args.scratch = tempfile.mkdtemp(prefix="fast-docker-bug-pbt-")
    try:
        base = [] if args.skip_baseline else baseline(bugs, args)
        if base:
            json.dump({"baseline_failures": base}, open(args.out, "w"), indent=1)
            print(f"baseline failed for {len(base)} tests; see {args.out}")
            return 2
        groups = [bugs[i::args.jobs] for i in range(args.jobs)]
        results = []
        with concurrent.futures.ThreadPoolExecutor(args.jobs) as ex:
            for r in ex.map(lambda ig: run_group(ig[0] + 1, ig[1], args), enumerate(groups)):
                results.extend(r)
    finally:
        shutil.rmtree(args.scratch, ignore_errors=True)
    results.sort(key=lambda r: (r["bug"], r["mutant"]))
    summary = {}
    for r in results:
        summary[r["verdict"]] = summary.get(r["verdict"], 0) + 1
    head = subprocess.run(["git", "rev-parse", "HEAD"], cwd=REPO, capture_output=True, text=True).stdout.strip()
    dirty = subprocess.run(["git", "status", "--porcelain"], cwd=REPO, capture_output=True, text=True).stdout != ""
    json.dump({"head": head, "dirty": dirty, "seed": args.seed, "summary": summary, "results": results},
              open(args.out, "w"), indent=1)
    print(json.dumps(summary))
    return 0 if set(summary) <= {"KILLED", "KILLED-TIMEOUT"} else 1


if __name__ == "__main__":
    sys.exit(main())
