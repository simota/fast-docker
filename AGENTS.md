# AGENTS.md

- Setup and commands: [README.md](README.md) (Requirements, Verify, Tests, Source map)
- Check before reporting a change: `make check`; container runtime changes also the matching suite under Tests in [README.md](README.md), inside `scripts/dev.sh bash`
- Commit subjects: `type(scope): summary` (`feat`, `fix`, `docs`) or `area: summary` (`api:`, `compat:`), as in `git log`
- Repository paths named in `*.md` files and `docs/` paths in source comments must exist: `scripts/check_refs.py`
- A past-bug property test is recorded in `tests/bug_pbt/bugs/*.json` and checked by `tests/bug_pbt/ledger.py`: [tests/bug_pbt/README.md](tests/bug_pbt/README.md)
- A new `src/` module is listed under Source map in [README.md](README.md)
