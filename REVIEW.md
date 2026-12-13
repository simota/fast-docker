# REVIEW.md

## Important
- A change under a path in `.github/CODEOWNERS`: dependencies (`Cargo.toml`, `Cargo.lock`), the gate (`Makefile`, `.github/`, `scripts/check_refs.py`, `tests/bug_pbt/ledger.py`), capabilities and seccomp (`src/security.rs`), swarm certificates (`src/swarm_ca.rs`), the vendored schema (`src/compose-spec.json`)
- A test deleted, skipped, or its assertion loosened or its expected value rewritten
- A record in `tests/bug_pbt/bugs/` removed, or its mutant anchor changed without the code change it follows

## Not reported
- What `make check` fails on: clippy warnings, broken repository paths in `*.md`, ledger errors

## Always checked
- Each rule of `AGENTS.md`, by name
- A new `src/` module is listed under Source map in `README.md`
- A comment in code is a cited outside constraint, a tool directive, a licence header or a test oracle id; no note or hedge
