# fdock

Daemonless, Docker-compatible container engine in Rust (Linux; macOS through a VM). README.md has the commands and a source map (which module owns which feature).

- Verify with `scripts/check.py`: the CI check job (doc references, bug records, clippy `-D warnings`, `cargo test`) with a short report; full logs in `target/check/`. `scripts/check.py FILTER` limits the tests and reports `partial`; `scripts/check.py --status` says whether the last result still matches the tree. Work is verified only by a `PASS` for the current tree.
- Tests needing root and cgroup2 are ignored by `cargo test` and count as not run; say so when they cover your change (`scripts/bug_pbt_system.sh`, `tests/e2e*.sh`).
