# AGENTS.md

- Setup and commands: [README.md](README.md) (Requirements, Verify, Tests, Source map)
- Find a feature's code, tests and narrowest test command: [docs/feature-map.md](docs/feature-map.md)
- Check before reporting a change: `make check` (on macOS also `scripts/dev.sh make check` when Linux code changed); container runtime changes also the matching suite under Tests in [README.md](README.md), inside `scripts/dev.sh bash`
- Commit subjects: `type(scope): summary` (`feat`, `fix`, `docs`) or `area: summary` (`api:`, `compat:`), as in `git log`
- Repository paths named in `*.md` files and `docs/` paths in source comments must exist: `scripts/check_refs.py`
- A past-bug property test is recorded in `tests/bug_pbt/bugs/*.json` and checked by `tests/bug_pbt/ledger.py`: [tests/bug_pbt/README.md](tests/bug_pbt/README.md)
- A new `src/` module is listed under Source map in [README.md](README.md): `scripts/check_refs.py`
- Paths in `.github/CODEOWNERS` (dependencies, the gate, `src/security.rs`, `src/swarm_ca.rs`, `src/compose-spec.json`) need a person before the change; review rules: [REVIEW.md](REVIEW.md)
- Pull requests fill `.github/pull_request_template.md` with the commands run and their results

## Discipline: nothing checks these
- No test is deleted, skipped or loosened to pass; a new clippy warning is fixed, not given a new `#[allow]`
- A pull request with a failing check is not merged
- No secret or credential is printed, committed or written into a file
- Code comments only for a cited outside constraint, a tool directive, a licence header or a test oracle id; no `TODO`/`FIXME` note and no hedge in code or docs
