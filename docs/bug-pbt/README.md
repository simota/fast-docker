# Past bugs as property-based tests: results

Goal: every bug that this repository's history shows as fixed is pinned by a
property-based test, and each test is shown to *detect* that bug.

- **Population**: every fix in the history up to `91ffd90` (50 non-merge commits), the
  review comments on PRs #1–#9, and fixes recorded in `docs/`. It was enumerated hunk by hunk
  in [`inventory/`](inventory/) (A–F), with features excluded by a written rule.
  That gives **237 bug IDs**.
- **Per bug**: the record is `tests/bug_pbt/bugs/<ID>.json` (format:
  [`tests/bug_pbt/README.md`](../../tests/bug_pbt/README.md)). Each record holds:
  - the contract;
  - one or more proptest properties checked against an independent model;
  - an `<id>_example_*` regression test with the original reproduction, where one could be written;
  - one or more mutants.
- **Detection power**: each mutant is checked on a scratch copy of the final tree.
  1. The baseline must pass with no mutant applied.
  2. The mutant's edit is applied.
  3. The property must fail. If it does, the mutant counts as KILLED.

  There are two kinds of mutant. `revert` re-applies the pre-fix logic at HEAD, adapted only as far
  as HEAD's types require. `analog` re-introduces the same kind of error where the old code
  no longer fits. **Neither one is a run of the historical commit.**

## Results (tree `f0fa807` + docs)

| | |
|---|---|
| Bug IDs in the population | 237 |
| Covered by a property (`pbt`) | 235 |
| Reclassified `not-a-bug` | 1: A-30, a review comment whose "fix" kept the behavior Docker has |
| `not-pbt` (reason in the record) | 1: F-43, see below |
| Properties / example tests | 262 / 212 |
| Mutants | 307 in total: 300 revert and 7 analog. 252 are unprivileged and 55 are system. |
| Mutant verdicts on the final tree | see [`mutants-results.json`](mutants-results.json) and the summary below |
| `cargo test` (debug, all targets) | 543 passed, 0 failed, 20 ignored. The 20 are 18 "fails at HEAD" properties and 2 that were already ignored. |
| System tests (`scripts/bug_pbt_system.sh`) | 75 in total. All pass except the "fails at HEAD" ones below. |
| `cargo clippy --all-targets -- -D warnings` | clean |
| Baseline before this work (`91ffd90`, `cargo test --release`) | 157 passed, 2 ignored |

The production code changed only in two ways:
- `#[cfg(test)]` module lines and test hooks.
- Pure extractions of existing logic into helpers, so that a property can call them.

All of them are listed in the `refactor` field of the records. An independent review of
`git diff 91ffd90 HEAD -- src ':!src/bug_pbt'` found no hunk that changes non-test
behavior. That review is a reading of the code, not a proof; the evidence that runs is
the full test suite.

### Not covered, or only partly covered

- **F-43** (`not-pbt`): the read error sits between `ops::start` and a reload inside a
  single call, and there is no point where a fault can be injected. In
  `service_remove_local`, the old and new code differ only when a random swarm task ID is
  reused.
- **Partial coverage**, with the scope stated in each record:
  - F-35 covers the store-read half only.
  - F-36 is covered only in part.
  - F-44 covers the "read error must not replace the timeout" half only.
  - C-10 is tested through the API field, because the CLI flag did not exist at the fix.
- **Not testable on this host**:
  - IPv6 binding (A-59): the kernel has no IPv6.
  - The pids cgroup controller (B-17 system half): unavailable on this hybrid cgroup
    host. The unit property covers B-17.
- **Not asserted**:
  - Real cgroup numbers (C-24).
  - Image IDs of rebuilt metadata-only build steps. Their timestamp is "now", so the ID
    changes on every rebuild.

## Bugs present at HEAD

Writing models for the fixed bugs exposed defects that are still present. Each one is kept as
an `#[ignore = "fails at HEAD: …"]` property, with its counterexample in the doc comment.
They were **not fixed** here. Fixing them is product work outside this goal.

Unit (`cargo test --bin fdock bug_pbt -- --ignored`: all 18 failed on each of 3 runs):

| Test | Defect |
|---|---|
| `d07_prop_volume_prune_rejects_until` | `volume prune --filter until=…` is accepted and ignored |
| `d08_prop_until_rejects_float_only_spellings` | `until=inf`, `NaN` and `1e3` are accepted (f64 parsing) |
| `c05_prop_malformed_memory_node_lists_are_rejected` | a malformed `CpusetMems` (`3-1`, `a`, `0,,1`) is accepted |
| `b17_prop_cli_update_pids_limit_zero_lifts_the_limit` | `update --pids-limit 0` keeps the old limit |
| `d26_prop_rm_with_empty_restart_is_accepted` | `run --rm --restart ""` is refused |
| `a60_prop_host_derived_resolv_keeps_the_same_layout` | `--dns-search` without `--dns` writes `search` before the host's nameservers |
| `b25_prop_explicit_ipv6_subnets_never_overlap` | overlapping explicit IPv6 subnets are accepted |
| `a04_prop_every_head_response_has_no_body_on_the_wire` | unrouted and version-rejected `HEAD` requests get a body |
| `b33_prop_push_after_load_of_saved_pull_keeps_original_bytes` | `load` recompresses layers, so a push after the load regenerates the manifest |
| `c22_prop_load_save_round_trip_keeps_digests` | `save(load(x))` changes the top digest |
| `c02_prop_loaded_descriptors_point_at_present_blobs_incl_flat_manifests` | for a flat index entry, the manifest blob is not stored |
| `b34_prop_load_registers_present_platforms_of_docker_lists` | the platforms of a Docker manifest list are not registered |
| `c16_prop_push_targets_are_the_local_tags_of_the_repository` | for docker.io names, push without a tag pushes only `latest` |
| `c20_prop_complete_index_pushes_the_original_index` | a complete multi-platform index is pushed as the host manifest only |
| `f25_prop_volume_prune_is_all_or_nothing` | prune removes earlier candidates and then fails on a later re-check |
| `d35_prop_follower_outputs_exactly_the_records_written_after_start` | `logs -f` drops records across a rotation |
| `c21_prop_details_escape_attrs_like_docker` | `--details` does not query-escape attributes (Docker reference unverified) |
| `f65_prop_watch_handles_removal_and_recreation_in_one_batch` | compose watch leaves the files of a directory that was deleted and re-created in the same batch |

System (`scripts/bug_pbt_system.sh <test>`):

| Test | Defect |
|---|---|
| `a61_prop_local_ro_bind_volume_refuses_writes` | an `o=bind,ro` local volume is writable |
| `a17_prop_running_put_archive_destination_kinds` | `PUT archive` into a running container's directory that is absent on the host fails, because tar canonicalizes `/proc/<pid>/root` against the host |
| `f59_prop_any_archive_reaches_every_replica` | the same defect, through `cp -` |
| `a42_prop_failure_names_the_real_endpoint_id` | the port-binding error names an endpoint ID that differs from inspect's |
| `a02_example_cli_version_minimum_matches_api` | `fdock version` says the minimum API version is 1.24, but the API enforces 1.40 |
| `b23_prop_attached_rm_container_never_left_behind` | attached `run --rm -p <busy port>` leaves the container behind |
| `f44_prop_timeout_stops_the_plugin_process` | a timed-out `plugin enable` leaves the plugin process running. This was probably introduced by the F-44 fix. |
| `b11_prop_restart_reported_after_start` | the `restart` event can come before `start` (a race; fails intermittently) |

## Reproduce

```sh
cargo test bug_pbt                                   # unprivileged properties and examples
scripts/bug_pbt_system.sh                            # system properties: root; also runs the ignored "fails at HEAD" ones
python3 tests/bug_pbt/mutants.py --all --jobs 3 --timeout 3600 --out docs/bug-pbt/mutants-results.json
python3 tests/bug_pbt/ledger.py --results docs/bug-pbt/mutants-results.json   # writes ledger.md
```

proptest options:
- `PROPTEST_RNG_SEED=<n>` fixes the random seed.
- `PROPTEST_CASES=<n>` sets the case count. It applies where a test does not set its own count.

Failure persistence is disabled, so a counterexample is recorded in the test's doc comment
or its `example` instead.

The system tests need root. When the host has a hybrid cgroup hierarchy, they run in a private
mount namespace with cgroup2 mounted. They build their image from host binaries and need no
registry or network.
