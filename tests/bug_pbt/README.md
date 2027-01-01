# Past bugs as property-based tests

Every bug fixed in this repository's history has a record in `bugs/<ID>.json`.
`audit.py` checks that claim against the history: each commit that changes the product
is named by a record, or has a reason in `audit.json` why it fixed no bug. A fix is
committed first and its record, which names that commit, in a second commit.

```json
{
  "id": "D-34",
  "commits": ["9e56adc"],
  "introduced": "4eee383",
  "title": "before/since kept only the last value",
  "contract": "every before/since reference constrains the result; value order is irrelevant",
  "status": "pbt",                      // pbt | not-pbt | not-a-bug (reclassified, with evidence in "reason")
  "reason": "",                         // required when status != pbt
  "tests": ["filters::bug_pbt::d34_prop_time_bounds_use_every_reference"],
  "examples": ["filters::bug_pbt::d34_example_pr1_review"],
  "mutants": [
    {
      "name": "d34_last_value_wins",
      "kind": "revert",                 // revert: the pre-fix logic restored at HEAD; analog: same kind of error re-introduced
      "test": "filters::bug_pbt::d34_prop_time_bounds_use_every_reference",
      "system": false,                  // true: integration test in tests/bug_pbt_system (root + cgroup2)
      "edits": [{"file": "src/filters.rs", "old": "...", "new": "..."}]
    }
  ]
}
```

- `tests` are property tests (proptest) over a generated domain; `examples` keep the
  original reproduction as a fixed regression case.
- A mutant is *killed* when its `test` fails on a scratch copy with the edits applied.
  `revert` mutants restore the pre-fix code (adapted only as far as HEAD's types
  require); `analog` mutants re-introduce the same class of error where the original
  code can no longer be expressed at HEAD. Neither is a run of the historical commit.

Commands:

- `cargo test bug_pbt` — all properties and examples that need no container (root: image layers are unpacked with their owners).
- `scripts/bug_pbt_system.sh [FILTER]` — system properties (root; mounts cgroup2 in a private mount namespace when the host has a hybrid hierarchy).
- `python3 tests/bug_pbt/mutants.py [--system] [ID...]` — detection power: baseline must pass, each mutant must be killed. Writes `target/bug-pbt/mutants.json`.
- `python3 tests/bug_pbt/ledger.py [--out FILE] [--results target/bug-pbt/mutants.json]` — checks every record (tests exist, mutants listed, each mutant anchor occurs exactly once; run in CI); `--out` also writes a Markdown ledger.
- `python3 tests/bug_pbt/audit.py` — every commit that changes the product is accounted for. Needs the whole history, which CI checkouts do not have, so it is not part of `make check`; run it before a pull request that fixes a bug.
