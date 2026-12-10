#!/usr/bin/env python3
"""The CI checks with a short report: reference check, bug-record check, clippy, tests.

  scripts/check.py              every step (what CI's check job runs)
  scripts/check.py FILTER...    every step, tests limited to FILTER (result: partial)
  scripts/check.py --status     is the last result still valid for the current tree?
  scripts/check.py --stop-hook  Claude Code Stop hook (.claude/settings.json): blocks the
                                first stop when the tree has changes without a PASS for it

Full output of each step goes to target/check/<step>.log; the report shows status,
counts, failing tests with their panic message, and compiler diagnostics. The result
is stored with a fingerprint of the tree (HEAD, staged/unstaged diff, untracked
files), so a result from an older tree is reported as stale, never as a pass.
Exit status: 0 pass, 1 fail, 2 partial pass (filtered tests), 3 no valid result.
"""
import hashlib
import json
import os
import re
import subprocess
import sys
import time

REPO = os.path.abspath(os.path.join(os.path.dirname(__file__), ".."))
OUT = os.path.join(REPO, "target", "check")
LAST = os.path.join(OUT, "last.json")
MAX_LINES = 12


def git(*args):
    return subprocess.run(["git", *args], cwd=REPO, capture_output=True).stdout


def fingerprint():
    h = hashlib.sha256()
    h.update(git("rev-parse", "HEAD"))
    h.update(git("diff", "HEAD", "--binary"))
    for path in git("ls-files", "--others", "--exclude-standard", "-z").split(b"\0"):
        if path:
            h.update(path)
            try:
                h.update(open(os.path.join(REPO, path.decode()), "rb").read())
            except OSError:
                pass
    head = git("rev-parse", "--short", "HEAD").decode().strip()
    return f"{head}:{h.hexdigest()[:12]}"


def run(name, cmd, env=None):
    t = time.time()
    log = os.path.join(OUT, f"{name}.log")
    with open(log, "w") as f:
        rc = subprocess.run(cmd, cwd=REPO, stdout=f, stderr=subprocess.STDOUT, env=env).returncode
    return rc, round(time.time() - t, 1), log, open(log, errors="replace").read()


def clip(lines):
    if len(lines) > MAX_LINES:
        return lines[:MAX_LINES] + [f"... {len(lines) - MAX_LINES} more lines in the log"]
    return lines


def diagnostics(text):
    out = []
    lines = text.splitlines()
    for i, line in enumerate(lines):
        if re.match(r"^(warning|error)(\[\w+\])?: ", line) and not re.match(r"^(warning|error): (\d+ warnings? emitted|could not compile|aborting|build failed)", line):
            loc = next((l.strip() for l in lines[i + 1:i + 3] if l.strip().startswith("-->")), "")
            out.append(f"{line} {loc}".rstrip())
    return out


def test_report(text):
    totals = {"passed": 0, "failed": 0, "ignored": 0}
    for m in re.finditer(r"^test result: \w+\. (\d+) passed; (\d+) failed; (\d+) ignored", text, re.M):
        for k, v in zip(totals, m.groups()):
            totals[k] += int(v)
    failed = re.findall(r"^test (\S+) \.\.\. FAILED", text, re.M)
    panics = {}
    for m in re.finditer(r"^---- (\S+) stdout ----\n(.*?)(?=^---- |^failures:$|\Z)", text, re.M | re.S):
        msg = [l for l in m.group(2).splitlines() if l.strip() and not l.startswith("note:")]
        panics[m.group(1)] = msg[:4]
    reasons = re.findall(r"^test \S+ \.\.\. ignored(?:, (.*))?$", text, re.M)
    root = sum(r.startswith("system: needs root") for r in reasons)
    known = sum(r.startswith("fails at HEAD") for r in reasons)
    lines = [f"{totals['passed']} passed, {totals['failed']} failed, {totals['ignored']} ignored = not run"
             f" ({root} need root+cgroup2: scripts/bug_pbt_system.sh; {known} known failures marked 'fails at HEAD'; {len(reasons) - root - known} other)"]
    for name in failed:
        lines.append(f"FAILED {name}")
        lines.extend(f"    {l}" for l in panics.get(name, []))
    if not re.search(r"^test result:", text, re.M):
        lines.append("no test result: the build or the test binary failed")
        lines.extend(diagnostics(text) or text.strip().splitlines()[-8:])
    return totals, lines


def status():
    try:
        last = json.load(open(LAST))
    except (OSError, ValueError):
        print("check: no stored result; run scripts/check.py")
        return 3
    now = fingerprint()
    if last["tree"] != now:
        print(f"check: STALE - last result ({last['result']}) was for tree {last['tree']}, the tree is now {now}; run scripts/check.py")
        return 3
    print(f"check: {last['result'].upper()} for the current tree {now} ({last['when']})")
    for s in last["steps"]:
        print(f"  {s['name']:<7} {s['status']}")
    return {"pass": 0, "fail": 1, "partial": 2}[last["result"]]


def stop_hook():
    try:
        event = json.load(sys.stdin)
    except ValueError:
        event = {}
    if event.get("stop_hook_active"):
        return 0  # blocked once already: let the agent report whatever it found
    dirty = bool(git("status", "--porcelain", "--untracked-files=normal").strip())
    try:
        last = json.load(open(LAST))
    except (OSError, ValueError):
        last = None
    if last is None and not dirty:
        return 0  # nothing changed and nothing was checked: not a code change session
    if last and last["tree"] == fingerprint():
        if last["result"] == "pass":
            return 0
        why = f"the last scripts/check.py result for this tree is {last['result'].upper()}"
    else:
        why = "there is no scripts/check.py result for the current tree (changed since the last run)" if last else "the tree has changes and scripts/check.py has not run"
    print(f"Stop check: {why}. Run scripts/check.py without a filter and base your final report on its result; "
          "if it cannot pass, say which step fails and why.", file=sys.stderr)
    return 2


def main(argv):
    if argv[:1] == ["--status"]:
        return status()
    if argv[:1] == ["--stop-hook"]:
        return stop_hook()
    if any(a.startswith("-") for a in argv):
        print(__doc__)
        return 3
    os.makedirs(OUT, exist_ok=True)
    tree = fingerprint()
    steps = []

    def step(name, cmd, report, env=None):
        rc, secs, log, text = run(name, cmd, env)
        ok = rc == 0
        lines = report(text, ok)
        steps.append({"name": name, "status": "pass" if ok else "fail", "seconds": secs, "log": os.path.relpath(log, REPO), "detail": lines})

    step("refs", [sys.executable, "scripts/check_refs.py"], lambda t, ok: [] if ok else clip(t.strip().splitlines()))
    step("ledger", [sys.executable, "tests/bug_pbt/ledger.py"], lambda t, ok: [] if ok else clip([l for l in t.splitlines() if l.startswith("ERROR")]))
    step("clippy", ["cargo", "clippy", "--all-targets", "--", "-D", "warnings"], lambda t, ok: [] if ok else clip(diagnostics(t) or t.strip().splitlines()[-MAX_LINES:]))
    totals = {}

    def tests(text, ok):
        nonlocal totals
        totals, lines = test_report(text)
        return lines[:1] + clip(lines[1:])

    step("test", ["cargo", "test", "--", *argv], tests)
    failed = any(s["status"] == "fail" for s in steps)
    result = "fail" if failed else ("partial" if argv else "pass")
    if fingerprint() != tree:
        result, note = "fail", "the tree changed while the checks ran; run again"
    else:
        note = f"tests limited to {' '.join(argv)}; run without a filter before calling the work done" if argv and not failed else ""
    record = {"tree": tree, "result": result, "when": time.strftime("%Y-%m-%dT%H:%M:%S"), "filter": argv, "tests": totals, "steps": steps}
    json.dump(record, open(LAST, "w"), indent=1)
    print(f"check: {result.upper()} for tree {tree}" + (f" - {note}" if note else ""))
    for s in steps:
        print(f"  {s['name']:<7} {s['status']:<5} {s['seconds']:>6}s" + (f"  {s['log']}" if s["status"] == "fail" or s["name"] == "test" else ""))
        for line in s["detail"]:
            print(f"    {line}")
    return {"pass": 0, "fail": 1, "partial": 2}[result]


if __name__ == "__main__":
    sys.exit(main(sys.argv[1:]))
