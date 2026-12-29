#!/usr/bin/env python3
"""Fails when a repository path named in a doc or a source comment does not exist, or
when a module is missing from the Source map in README.md.

Checked: relative Markdown links and backticked repository paths (src/, tests/,
scripts/, docs/, init/, .github/, .cargo/) in tracked *.md files, and docs/ paths in
comments of tracked sources and in JSON data. Prints one line per broken reference: FILE:LINE: PATH.
Every tracked src/**/*.rs is named in the Source map, itself or by a listed directory.
"""
import os
import re
import subprocess
import sys

REPO = os.path.abspath(os.path.join(os.path.dirname(__file__), ".."))
ROOTS = ("src/", "tests/", "scripts/", "docs/", "init/", ".github/", ".cargo/")
LINK = re.compile(r"\]\(([^)#\s]+)(?:#[^)]*)?\)")
TICK = re.compile(r"`([^`\s]+)`")
DOCREF = re.compile(r"(?<![\w/.:-])(docs/[\w./-]+\.(?:md|json))")
SOURCE_EXT = (".rs", ".py", ".sh", ".yml", ".toml", ".json")


def tracked():
    out = subprocess.run(["git", "ls-files"], cwd=REPO, capture_output=True, text=True, check=True).stdout
    return [p for p in out.splitlines() if os.path.exists(os.path.join(REPO, p))]


def exists(base, ref):
    ref = ref.rstrip(".,;:")
    ref = re.sub(r":\d+$", "", ref)
    if any(c in ref for c in "*<>{}$[]"):
        return True
    cand = os.path.normpath(os.path.join(REPO, ref)) if ref.startswith(ROOTS) else os.path.normpath(os.path.join(REPO, base, ref))
    return os.path.exists(cand)


def unlisted(paths):
    readme = open(os.path.join(REPO, "README.md"), encoding="utf-8").read()
    source_map = re.search(r"^## Source map$(.*?)(?=^## |\Z)", readme, re.M | re.S).group(1)
    named = TICK.findall(source_map)
    dirs = tuple(n for n in named if n.startswith("src/") and n.endswith("/"))
    return [p for p in paths if p.startswith("src/") and p.endswith(".rs") and p not in named and not p.startswith(dirs)]


def main():
    broken = []
    paths = tracked()
    for path in paths:
        full = os.path.join(REPO, path)
        base = os.path.dirname(path)
        if path.endswith(".md"):
            for no, line in enumerate(open(full, encoding="utf-8"), 1):
                for ref in LINK.findall(line):
                    if "://" not in ref and not ref.startswith("mailto:") and not exists(base, ref):
                        broken.append(f"{path}:{no}: {ref}")
                for ref in TICK.findall(line):
                    if ref.startswith(ROOTS) and not exists("", ref.split("::")[0]):
                        broken.append(f"{path}:{no}: {ref}")
        elif path.endswith(SOURCE_EXT):
            for no, line in enumerate(open(full, encoding="utf-8", errors="replace"), 1):
                comment = re.search(r"(//|#)(.*)$", line)
                text = line if path.endswith(".json") else (comment.group(2) if comment else "")
                for ref in DOCREF.findall(text):
                    if not exists("", ref):
                        broken.append(f"{path}:{no}: {ref}")
    missing = unlisted(paths)
    for b in broken:
        print(b)
    for m in missing:
        print(f"README.md: Source map does not list {m}")
    print(f"check_refs: {len(broken)} broken reference(s), {len(missing)} unlisted module(s)")
    return 1 if broken or missing else 0


if __name__ == "__main__":
    sys.exit(main())
