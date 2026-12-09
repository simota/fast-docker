# Bug-fix inventory, group E

Commits covered: e19f0cd, 97b21eb, fa0e328, 90c88e0, 6f741f1, 9f10659, 7fbb8e0, 77a6070, 73ec823.
Docs covered: docs/performance/container-lookup.md, live-listing.md, stored-containers.md.
Also covered: the PR #4 review comment "Serialize index deletion with concurrent container saves".
Every `src/` hunk was read with `git show <c> -- src/`.

Summary: in this commit set, only **73ec823** fixes a bug in code that was already committed (E-01). Every other commit is a performance change, a refactor, a test-only change or a new feature, and each keeps the same behavior. Two more defects in code from this set were fixed later in **63dd5bc**, which is outside the set. They are listed as E-02 (the PR #4 race) and E-03 (timestamp-tie order) because the task asked about them.

---

## Bug fixes

### E-01: `ps --filter label=k=v` / `GET /containers/json?filters={"label":..}` listed stopped containers without `-a` / `all`
- **Fixing commit:** 73ec823 ("Fix ps --filter label listing stopped containers without -a").
- **Where it was introduced:** the commit message names 77a6070, but that is not quite right. At 77a6070, `candidates()` returned every labeled container, and `cmd_ps`/the API route then kept only live ones with `.filter(|c| every || c.running() || c.state.status == "restarting")`. So 77a6070 behaved correctly. The **merge dda3c6f** took main's `list_live` from 7fbb8e0, which had removed that post-filter in cli.rs and api.rs because `list_live` already filters. The label branch of `candidates()` did not filter, so from dda3c6f (and in PR #6 / a7f6a57) the bug was live.
- **Files and functions:** `src/filters.rs` `ContainerFilter::candidates`, which now delegates to the new `ContainerFilter::candidates_in(root, all)` (both at HEAD, filters.rs:192/201). Callers: `src/cli.rs` `cmd_ps` (cli.rs:1377) and `src/api.rs` route `GET /containers/json` (api.rs:562). In `src/container.rs` the wrapper `list_labeled()` was removed; `list_labeled_in` remains.
- **Old behavior:** a store has container A (label p=a, running) and container B (label p=a, exited). `fdock ps --filter label=p=a` (no `-a`) printed both A and B. The same happened for `GET /containers/json?filters={"label":["p=a"]}`, and for docker compose ps/exec/attach and fdock compose exec, which use label filters. Those treated exited containers as running.
- **New behavior (hunk in filters.rs):** `let list = list_labeled_in(root,&labels)?; return Ok(if all { list } else { list.into_iter().filter(Container::live).collect() });`. Only A is listed. With `-a`, both are listed.
- **Contract violated:** `ps`/`containers/json` without `all` must show only running or restarting containers (Docker semantics and the unindexed path), whatever filters are given.
- **Testability:** **fs**. The test needs a temp store root, `Container::save_in`/`create_in` plus `update_state_in`, and a live pid (the test process's own pid and start time, as the existing tests do). The decision itself is pure given the loaded containers: `all || c.live()`. `Container::live` reads /proc through `is_alive`, so a "live" container needs the test's own pid.
- **Candidate property:** for every store reachable through the writers, and for every filter set F (label clauses with and without `=`, several labels, label plus status, labels nobody has) and `all ∈ {false, true}`, the following must hold. `candidates_in(root, all).filter(F.matches)` equals `list_all_in(root).filter(|c| all || c.live()).filter(F.matches)`, as the same ID sequence in the same order. In short, candidate pruning must be invisible.
  - Generator domain: the `lookup_tests` op sequences (Create with label bitsets, SetState over all 7 state kinds including running with a dead pid, restarting with or without a monitor, and paused; CrashState; Remove; LegacyState before the index; LabelLookup/ActiveLookup migration points).
  - Filters: drawn from `LABELS`, including the keys and values containing `=` and the empty value.
  - `all`: both values.
  - Near-boundary cases: a "running" status with a dead pid (it loads as exited), "restarting" without a monitor, and paused.
- **Existing coverage:** `src/filters.rs::tests::label_filtered_candidates_respect_all` (added in 73ec823). It is an example-based regression test, not a property test, and it compares the label path with the unindexed path for both `all` values. The `lookup_tests::indexed_lookup_matches_full_scan` proptest checks `list_labeled_in` against a scan, but only for "all containers". It has no `all=false`/liveness dimension, which is why it missed this bug.

### E-02: `rm` racing a concurrent save left a resurrected container permanently unfindable by name or short ID (PR #4 review comment)
- **Status:** this was **fixed in 63dd5bc** ("Preserve container metadata across concurrent writers"), which is outside the assigned set. Nothing between e19f0cd and 63dd5bc touched it. `git log e19f0cd..63dd5bc -- src/container.rs` shows only the perf commits, and none of them changes the ordering in `remove_dir_in` or `save_in`. 2385eca, the commit the comment was posted on, is docs-only.
- **Introduced by:** e19f0cd, in `remove_dir_in` (remove_tree, then `index::remove`) and `save_in` (create_dir_all, then `index::add`, then config.json). Directory resurrection itself (the base race) predates e19f0cd.
- **Files and functions:** `src/container.rs`. `Container::save_in` was **removed** at HEAD and replaced by `Container::create_in` (explicit create; it fails if a config exists) and `Container::update_config_in` (read-modify-write under the lock; it fails with "No such container" if the record is gone). `remove_dir_in` now calls `remove_with_in`. All of these take `container_lock(root,id)`, which is a stable lock file at `containers/.locks/<id>` that is never unlinked. They also check the incarnation through `check_incarnation`.
- **Old behavior:** process 1 runs `rm` and completes `remove_tree(<id>)`. Process 2 (`ops::update`, `network connect`, or any writer of a stale snapshot) calls `save_in`: this recreates `<id>/`, adds `n/<name>/<id>` and `p/<abc>/<id>`, and writes config.json. Process 1 then runs `index::remove`, which deletes those new entries. Result: `ps -a` and a full-ID lookup find the container, but `find_in("<name>")` and `find_in("<short id>")` return "No such container". This breaks invariant I2 (completeness) and I3 (`find_in` = `find_scan`) permanently.
- **New behavior:** removal and every config/state write are serialized under the same stable lock. A write through an old handle after removal fails, because `current_in` finds no record and the directory is not re-created. A reused ID gets a new incarnation, so old handles are rejected.
- **Contract violated:** completed removal must not be undone by a stale writer, and indexed lookup must agree with a full scan (I2/I3 in container-lookup.md).
- **Testability:** **fs**. A temp root is enough.
  - The old bug can be reproduced deterministically in one thread by running the steps in the racy order by hand: `image::remove_tree(root/id)`, then `c.save_in(root)`, then `index::remove(root,name,id)`. After that, `find_in(name) != find_among(list_all_in, name)`.
  - At HEAD, the existing tests use threads and channels.
  - A step-level helper could be extracted: split `remove_with_in` and `write_config_in` into step closures that a scheduler interleaves. The current `crash_point` hooks are the natural seams.
- **Candidate property:** for any interleaving of the steps of one removal with the steps of N concurrent writers (save, update_state, rename), the store at quiescence must satisfy three conditions:
  - (a) if the removal reported success, the record does not exist;
  - (b) `find_in(k) == find_scan(k)` and `name_holder_in(k)` equals a scan, for all keys `k`;
  - (c) every successful update is reflected in the stored record.
  - Generator domain: a schedule given as a permutation of the per-operation step lists. Operations include stale snapshots, renames that move the name, and removal of the already-removed record. Near-boundary schedules: the save lands exactly between `remove_tree` and `index::remove`, and the save lands between index add and the config write.
- **Existing coverage (HEAD, all thread-based or example-based, none property-based):**
  - `src/container.rs::store_tests::removal_waits_for_metadata_transactions_and_old_handles_stay_dead`
  - `store_tests::state_and_removal_obey_the_stable_lock_before_legacy_locking`
  - `store_tests::reused_id_and_timestamp_do_not_authorize_an_old_incarnation`
  - `store_tests::parallel_mutations_keep_every_successful_change`
  - The `lookup_tests` proptest has `StaleSave`/`Remove` ops (whose doc says "must fail if that incarnation was removed"), but they are applied atomically per op. The test cannot interleave steps inside a removal, so it would not have caught this race.

### E-03: equal `created` timestamps were ordered differently by the indexed and scan paths (uncertain: latent, outside set)
- **Status:** introduced by e19f0cd (`find_in`), fa0e328 (`name_holder_in`) and 77a6070 (`list_labeled_in`/`volume_users_in` sort). It was fixed in **63dd5bc**, outside the set, which added `sort_containers` (created desc, then id asc) and `precedes()`. The comment on that fix reads: "Timestamp ties are possible. Directory iteration order is unspecified and differs between index directories and the full-store directory."
- **Old behavior:** take two containers with the same `created` that both match a key, for example both named "x" (possible after races or legacy writes) or one with ID == k and one with name == k.
  - `find_in` and `name_holder_in` kept the first candidate in index-directory readdir order, using the strict `c.created > e.created` comparison.
  - `find_among` and `list_all_in` (a stable sort over root readdir order) picked the first in containers-directory order.
  - So the two paths could return different containers, and listings could differ in order.
- **Contract violated:** the indexed lookup must equal the full-scan lookup (I3), and order must be deterministic.
- **Testability:** **fs**, using a store with forced equal `created` values. The pure core is `precedes`/`sort_containers` at HEAD.
- **Candidate property:** this is the I3 differential with the generator's clock allowed to repeat values. The committed proptests use a strictly increasing `clock`, so they never generate ties.
- **Existing coverage:** `src/container.rs::store_tests::timestamp_ties_have_the_same_order_in_all_indexes` (example-based, added in 63dd5bc).
- **Why uncertain:** it is outside the assigned set, ties need nanosecond-equal timestamps, and the old scan was itself readdir-dependent. It may belong to whoever covers 63dd5bc.

---

## Defects found only in intermediate (uncommitted) attempts

Neither the docs nor `proptest-regressions` describe any defect in previously COMMITTED code. What they do record:

1. **`proptest-regressions/container.txt`** (added in fa0e328). It holds two shrunk failing seeds of `lookup_tests::indexed_lookup_matches_full_scan` from development of the `name_holder_in` check. The committed code passes both seeds, so they are failures of intermediate versions. Neither the docs nor the commit message says which defect they exposed. My interpretation (uncertain):
   - Seed 1: `CrashSave(step 1)` twice on the same ID, then `Create` of that ID, then `Rename`, then `Lookup`. This looks like an interrupted save (a directory with no config) followed by a rename leaving a stale name entry. It probably caught a holder that did not re-check `c.name == name`, or did not handle an index directory without a config.
   - Seed 2: `Legacy` "web.1", then `Lookup` (index build), then `Create` "web.1" again. This probably caught a holder that returned the first entry rather than the newest, or a migration gap.
2. **stored-containers.md:** "An earlier rename-based version [of the generation token] cost 0.5 ms and regressed `create --name` at N = 10"; "The first generation token regressed small stores." This was a performance regression in an intermediate version, not a correctness defect.
3. **stored-containers.md:** "Put mutant crash points *between* the two steps whose order matters, otherwise the mutant is not exercised." This was a defect in an intermediate mutation-test harness, not product code.
4. **container-lookup.md / live-listing.md:** the mutant lists (for example "first exact match instead of newest", "entry removed while live", "`restarting` not indexed") are mutations injected on purpose to measure detection power. They are not bugs. The survivors (`unchecked_prefix_hit`, `unchecked_volume_candidate`, `keep_entry_on_exit`, `stale_entry_on_rm`) are argued to be equivalent. Both docs list "known limits" that were **not** fixed in these commits: older fdock writers leave containers unindexed, and the rm-vs-stale-save resurrection race, which became E-02 and was fixed in 63dd5bc.

---

## Excluded: performance or refactor changes that keep behavior identical

| Commit | Hunk | Why excluded |
| - | - | - |
| e19f0cd | `container.rs` `find` becomes `find_in` (index) + `find_scan`/`find_among` | The rule is unchanged. `find_among` is the old body verbatim, and the differential proptest asserts `find_in == find_among`. The "newest wins" comment describes the old behavior, since `list_all` was sorted newest first. Tie handling is the only difference (E-03, latent). |
| e19f0cd | `save`→`save_in`, `load`→`load_in`, `list_all`→`list_all_in` | Root parameterization; same behavior. |
| e19f0cd | `remove_dir`/`remove_dir_in` replace `image::remove_tree(&c.dir())` in build.rs, sbom.rs, ops.rs `remove_files` | New index maintenance. The directory removal itself is the same. |
| e19f0cd | `index` module, `crash_point` | New feature or test hook. |
| e19f0cd | `#[command(defer = true)]` on Subcommand enums (cli.rs, compose.rs, stack.rs, swarm_cli.rs); explicit `about` on `Cmd::Compose` | Startup-time performance. The `about` attribute keeps help output the same under `defer` (it is not a fix of earlier behavior). `tests/compat/cli_help_diff.py` checks parity. |
| e19f0cd | inspect.rs loads the image once (`stored_image`) | Performance. The output is the same unless the image changes between two loads within one call. |
| 97b21eb | filters.rs, format.rs, vmproto.rs | **Test-only**: every hunk is inside `mod tests`, with no production-code change. It pins existing behavior: `image_label_borrow_matches_clone_based_filter`, `image_label_filters_preserve_empty_and_negation_contracts`, `lookup_matches_clone_based_oracle_for_json_types_and_paths`, `variable_lookup_matches_clone_based_oracle`, `borrowed_lookup_preserves_template_output_and_owned_results`, `strict_lookup_preserves_error_text_and_byte_offsets`, and `frame_*` (partial writes, EINTR, zero write, flush errors). These are oracle and example tests, not proptest. |
| fa0e328 | api.rs, cli.rs `cmd_ps`: `list_active()` when not `all` | `list_active` is a superset of the live set, and the post-filter still applied in this commit. `list_active_keeps_every_running_or_restarting_container` checks it. |
| fa0e328 | `ps_row(want)` + `format::plain_fields` | Builds only the referenced fields. `plain_fields` returns `None` (build every field) for json, `{{.}}`, functions, pipelines and nested paths. A missing field is missing in both versions, so output is the same. |
| fa0e328 | `cmd_ps -q` buffers output, then one `print!` | Same output. |
| fa0e328 | `format::lookup`/`lookup_checked` borrow instead of clone | Same values and error offsets, pinned by the 97b21eb tests. |
| fa0e328 | `list_all_in` via `load_many` (threads) + `dir_entries` | Entry order is kept and the sort is the same. |
| fa0e328 | `name_holder`/`name_holder_in`; `ops::create` and `ops::rename` conflict checks; `generate_name` | Same answer as `list_all().find(name)`, checked by an assertion in the proptest. Rename used to call `list_all` twice, so the holder ID could be empty if the holder vanished between the two calls. That edge is now gone, but no one reported it and it only affects message text (uncertain; excluded). |
| fa0e328 | `network::allocate` lease GC via `holds_leases` + memo | Same predicate: `is_alive \|\| created`, with `v != cid` still excluded. |
| 90c88e0 | `.gen` token, `bump_generation` in `save_in`, `update_state`, `remove_dir_in`; `dns::peers` cache | Performance. Per-query liveness and network re-check, plus a 1 s maximum age. `tests/compat/dns_freshness.sh` shows the same answers. |
| 6f741f1 | `ops::volumes_in_use` (computed once) in api `system/df`, `GET /volumes`, `volume ls`, `system df`, `prune_volumes` | Same predicate, computed once per command instead of once per volume. `prune_volumes` now uses one snapshot; `remove_volume` re-checks. A container created mid-prune could turn a skip into an error (race-only; not a fix). |
| 6f741f1 | `inspect::network`, `network::remove_network`, `ops::unmount_plugin_volumes` use `list_active` | `endpoints()` is empty unless the container is running, and the callers filter on `running()`. Same result. |
| 9f10659 | `compose::Project::levels`; compose stop/restart/down run one level at a time, concurrently within a level | Concurrency for performance. Behavior changes: services in the same level are now stopped in parallel. In a subset selection (`stop web db` where web→api→db and api is not selected), web and db land in the same level and stop concurrently, where before they stopped in order. This could be a regression, not a fix (uncertain). It is not a bug fix either way. |
| 7fbb8e0 | `list_live`/`list_live_in`, `index::*_live`, `update_state_in`, `Container::live`; api, cli `cmd_ps`, dns `peers` use `list_live`; post-filter removed; `Container::lock()` removed | Performance with the same output (`live_tests::live_listing_matches_full_scan`). The removed post-filter is what made E-01 possible after the merge. |
| 77a6070 | `ContainerFilter::required_labels`/`candidates`; `list_labeled(_in)`, `volume_users(_in)`; `ops::volume_in_use` via index | Same results as a scan, with the post-filter still in place in this commit (proptest oracles). `volume_in_use` still returns the newest user. |
| 77a6070 | Running index `r/` in `list_active_in`; `update_state_in` mark/unmark; `ensure_running` | Performance. Later replaced by main's `list_live` in merge dda3c6f. |
| 77a6070 | Attribute index `a/` (`add_attrs`, `remove_attrs`, `ensure_attrs`, `attr_key`) in `save_in`/`remove_dir_in` | New index. |
| 77a6070 | `NetworkFilter::needs_used`; `GET /networks`, `network ls` compute `used` only when needed | `matches` reads `used` only for `dangling`. Same output. |
| 73ec823 | removal of the `container::list_labeled` wrapper; `candidates` → `candidates_in(root, ..)` | Refactor that goes with E-01. |

---

## Counts
- Bug fixes in the assigned commits: **1** (E-01, 73ec823).
- Defects in this set's code fixed later, outside the set: **2** (E-02 = the PR #4 race, fixed in 63dd5bc; E-03 = timestamp-tie order, fixed in 63dd5bc, uncertain).
- Intermediate or uncommitted defects recorded: 3 kinds (2 proptest regression seeds, uncertain; the generation-token performance regression; the mutant crash-point placement), plus intentional mutants, which are not bugs.
- Excluded behavior-changing hunks: 26 rows above (performance, refactor, feature, test-only), 2 of them marked uncertain (the 9f10659 ordering change, the empty holder ID in the old `rename`).
- Existing property-based tests touching these areas: `container::lookup_tests::indexed_lookup_matches_full_scan` and `container::live_tests::live_listing_matches_full_scan`. Neither covers E-01 (no `all` dimension), E-02 (no step interleaving) or E-03 (no timestamp ties). The regression tests that do cover them are example-based or thread-based.
