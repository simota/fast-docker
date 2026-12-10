# Bug-fix inventory, batch F

Repo: /home/user/fast-docker (HEAD 91ffd90). Commits: 63dd5bc, e03cbcf, b1b2a64, 087c167, 6d56ba9, 8307fcd.
I read every src/ hunk with `git show <c> -- src/<file>`. I also read docs/store-consistency.md and the PR #8 review comments (`gh api repos/simota/fast-docker/pulls/8/comments`, 3 codex findings, all confirmed by the author).

Testability legend:
- **pure**: no I/O.
- **fs**: a temp dir is enough. The container-store functions take a `root` (the `*_in(root, ..)` variants); `container::store_tests` uses a `Store::new()` temp-dir fixture plus `create_in`/`update_state_in`. `watch::tests` uses `tmpdir(tag)` under `std::env::temp_dir()`, and its Watcher tests use real inotify.
- **fs+ROOT**: the function reads the global `util::root()`/`containers_root()`. Tests must run in a child process with `FDOCK_ROOT` set; the existing pattern is `ops::tests::isolated_store_case` and `managed::tests::isolated_store`.
- **system**: needs real containers, namespaces, a shim, a network or sockets.

Existing-test kinds:
- [PB]: proptest. Only two at HEAD, both 400 cases: `container::lookup_tests::indexed_lookup_matches_full_scan` and `container::live_tests::live_listing_matches_full_scan`. Both are single-threaded op sequences.
- [EX]: example-based unit test.
- [INT]: `tests/compat/store_consistency.py` (CLI+HTTP integration; methods updates/creates/deletes/errors/network_metadata/compose/indexes) or `tests/e2e_*.sh`.

---------------------------------------------------------------------------
## 63dd5bc "Preserve container metadata across concurrent writers"

Baseline defects named in docs/store-consistency.md: `save_in` both creates and replaces; config readers overwrite later changes; the state lock lives inside the directory that removal deletes; index and state read failures are treated as absence. The doc also records a baseline failure for lost swap/quota updates and HTTP 200 on malformed state.

### A. Lost updates (whole-record write from a stale snapshot, no lock)

**F-01 Lost update in `ops::update` (docker update / POST /containers/{id}/update)**
- Files/functions: src/ops.rs `update`; src/container.rs `Container::update_config[_in]`.
- Old: `Container::load(&c.id)`, mutate the spec, then `cur.save()`. The read-modify-write held no lock, so a concurrent rename, update or network connect written in between was overwritten.
- New: the mutation runs inside `c.update_config(|cur| ..)`. That takes `container_lock(root,id)` (`.locks/<id>`), re-reads the latest record, applies only the requested fields and publishes.
- Contract violated: every independently successful metadata update must persist (acceptance condition 1; Docker semantics for concurrent `docker update`).
- Testability: fs at store level (`update_config_in`); `ops::update` itself is fs+ROOT. It also applies cgroups when running, which is system.
- Property: **serializability of metadata writers**. Run N threads (or processes) applying field-disjoint mutations through a stale handle. Every successful mutation's field value is in the final record. Generator: a set of mutations over {memory, cpu_*, pids, restart, name, env push, extra_networks push}, with interleavings forced by thread barriers, plus process-level concurrency.
- Existing: `container::store_tests::parallel_mutations_keep_every_successful_change` [EX, 16 threads]; [INT] `store_consistency.py updates()`. The proptest `lookup_tests::indexed_lookup_matches_full_scan` op `StaleSave` [PB] checks newer fields survive, but serially.

**F-02 Lost update in `ops::rename`**
- File/function: src/ops.rs `rename`.
- Old: `let mut c = c.clone(); c.name = new; c.save()`. This wrote back the caller's whole stale snapshot and silently reverted any memory, restart-policy or network change committed since the handle was loaded. The "same name as current" check also compared against the stale `c.name`.
- New: the same-name and name-conflict checks run inside `update_config` on `current`, and only `name` is changed.
- Contract violated: a rename must not revert independent fields (acceptance condition 1).
- Testability: fs+ROOT (it uses the `.names.lock` and `name_holder` globals). The store-level equivalent is fs.
- Property: same as F-01, with rename in the mutation alphabet. Also: a rename result's non-name fields equal the latest record's fields.
- Existing: `store_tests::parallel_mutations_keep_every_successful_change` (rename racing 16 patches) [EX]; [INT] `updates()` "rename was overwritten"; [PB] `Op::Rename` now goes through `update_config_in`.

**F-03 Lost update and TOCTOU in `network::connect`**
- File/function: src/network.rs `connect`.
- Old: `Container::load` → `extra_networks.push(att)` → `save()`, with no lock. Concurrent connects lost each other's attachments, and an update or rename racing it was reverted. The preconditions ("already on network", host/none/container: mode) were checked only on the caller's stale `c`. Eight simultaneous connects to the same network let 6 succeed and committed duplicate attachments (doc, "Correctness").
- New: the preconditions are rechecked on `current` inside `update_config`.
- Contract violated: one endpoint per (container, network); Docker returns "endpoint ... already exists".
- Testability: config part fs+ROOT; endpoint plumbing for running containers is system.
- Property: **at-most-once precondition under concurrency**. For k concurrent identical connect requests, exactly one succeeds and `extra_networks` has no duplicate names. Generator: k ∈ 2..16, plus a mix with unrelated updates.
- Existing: [INT] `store_consistency.py network_metadata()` ("duplicate network connect succeeded", "parallel network attachments lost"). No unit test.

**F-04 Lost update and TOCTOU in `network::disconnect`**
- File/function: src/network.rs `disconnect`.
- Old: load, rewrite primary/extra networks, save, unlocked. Concurrent disconnects or updates were lost, and a second disconnect "succeeded" with no check.
- New: inside `update_config`, `!cc.on_network` → error "is not connected".
- Contract violated: same as F-03.
- Testability: fs+ROOT / system.
- Property: as F-03, for disconnect.
- Existing: [INT] `network_metadata()` ("duplicate network disconnect succeeded", "parallel disconnections lost").

**F-05 Lost update by the shim's dynamic port allocation**
- File/function: src/shim.rs `supervise` (the `if ports != c.spec.ports` branch).
- Old: `c.spec.ports = ports; c.save()` wrote the snapshot loaded when the shim started, reverting any rename or update made in between.
- New: `c.update_config(|current| current.spec.ports = ports)`.
- Contract violated: acceptance condition 1 ("shim refresh use these operations").
- Testability: system (inside supervise). No pure helper; the same store property (F-01) covers it if the port write is modelled as one more mutation.
- Existing: none specific.

### B. Deletion vs writers, incarnations, creation

**F-06 A removed container is resurrected by a late config writer; removal is not serialized with writers**
- Files/functions: src/container.rs old `Container::save_in` (now `create_in` / `write_config_in` / `update_config_in`) and `remove_dir_in` (now `remove_with_in`).
- Old: `save_in` did `fs::create_dir_all(dir)`, then indexed and wrote config.json. `remove_dir_in` took no lock. Any writer holding an old snapshot (update, rename, connect, shim) that finished after removal recreated `<id>/config.json` and the index entries. The deleted container came back without its rootfs and state.
- New: `update_config_in` requires a committed record (`current_in` → ContainerLookupError if missing) under the stable lock. `remove_with_in` takes the same lock and deletes under it.
- Contract violated: "Completed deletion is not undone by an old config/state writer" (acceptance condition 2).
- Testability: fs.
- Property: **deletion is final**. For any interleaving of remove(handle) with mutations through any handle of that incarnation: once remove has returned Ok, the directory never reappears, the record never reappears, and every later op on that handle errs with no file change. Generator: op sequences {create, update, state, remove} × thread interleavings; serial model in the proptest, real threads in a stress test.
- Existing:
  - `store_tests::removal_waits_for_metadata_transactions_and_old_handles_stay_dead` [EX]
  - [PB] `indexed_lookup_matches_full_scan` `Op::StaleSave` / `Op::Remove` (assert an error iff replaced or removed, file unchanged)
  - [INT] `store_consistency.py deletes()` ("deleted container resurrected", "late update recreated directory")

**F-07 State writer vs removal: the lock lived inside the deleted directory; a late state write recreated an orphan directory and live-index entry**
- File/function: src/container.rs `Container::update_state_in`.
- Old: `util::lock_file(dir/.lock)`. `lock_file` does `create_dir_all(parent)`, so a state update after removal recreated `<id>/` with a fresh `.lock`. It then wrote state.json and, for a running status, `index::add_live`, leaving an orphan with no config. A waiter on the old inode and a new locker held different locks (split lock).
- New: the outer stable lock `.locks/<id>` is never unlinked, and the committed config is required plus `check_incarnation`. The legacy `<id>/.lock` is still taken afterwards, before reading state, for already-running old shims.
- Contract violated: "state lock is inside the directory that removal deletes" (doc Wall); deletion must be final; the live index must not reference uncommitted records.
- Testability: fs.
- Property: as F-06, with update_state in the op alphabet. Also, after quiescence, no directory without a config.json and no live entry without a committed record. Interleavings needed.
- Existing:
  - `store_tests::state_and_removal_obey_the_stable_lock_before_legacy_locking` [EX]
  - `store_tests::an_existing_legacy_shim_and_new_state_writer_keep_both_changes` [EX] (legacy-lock compatibility)
  - `store_tests::removal_waits_for_metadata_transactions_and_old_handles_stay_dead` (update_state variant) [EX]

**F-08 Duplicate create silently overwrote a committed record**
- Files/functions: src/container.rs `Container::create_in` (callers ops::create, build.rs Builder, sbom::scan, managed::enable).
- Old: creation used `save()`, which replaces. Creating an existing ID (the deterministic managed-plugin ID, or a racing create) overwrote the committed config.
- New: under the lock, `read_json_optional(config)?.is_some()` → bail "already exists".
- Contract violated: acceptance condition 2 ("Duplicate create is rejected").
- Testability: fs.
- Property: **create is exclusive**. For any store, `create_in(c)` on an ID with a committed config errs and leaves the bytes unchanged. Concurrent creates of one ID: exactly one succeeds. Generator: IDs drawn from a small pool to force collisions.
- Existing: `store_tests::reused_id_and_timestamp_do_not_authorize_an_old_incarnation` [EX]; [PB] lookup proptest `World::create` now asserts that a create error implies a prior config and unchanged bytes.

**F-09 A re-created ID inherited leftover state and runtime files**
- File/function: src/container.rs `Container::create_in`.
- Old: `create_dir_all(dir)` kept any state.json left by an interrupted creation, by the F-07 orphan, or by a previous incarnation. The new container started with stale state (status running, pid, endpoints).
- New: `image::remove_tree(&dir)` before creating when no committed config exists.
- Contract violated: code comment, "They must never become the state of this new incarnation".
- Testability: fs.
- Property: **fresh incarnation has default state**. After create_in, load_in(id).state equals the default ("created") whatever junk existed in `<id>/` beforehand. Generator: arbitrary leftover dir contents (state.json valid or corrupt, extra files).
- Existing: none direct. `legacy_records_and_missing_initial_state_migrate_without_resetting_identity` [EX] is partial.

**F-10 A stale handle could mutate or remove a new incarnation of a reused ID**
- Files/functions: src/container.rs `check_incarnation`, `current_in`/`current`, `update_config_in`, `update_state_in`, `remove_with_in`, and the `incarnation` field. Callers switched from `Container::load(&c.id)` to `c.current()`:
  - ops `start_full`, `restart`, `wait_exit`
  - shim `supervise` loop: `cur = c.current()?`, replacing `Container::load(id)`
  - api `wait_condition`
  - compose `ops_wait`
  - swarm `start_task`, `service_remove_local`
  - managed `enable` timeout path
- Old: every lookup was by ID only. After remove + re-create of the same ID (managed plugins use a deterministic ID; timestamps can tie), an old handle or old shim updated state or config of the new container, or removed it.
- New: a random incarnation token is set at create. Ops fail when (id, created, incarnation) differ. Legacy records with an empty token are accepted.
- Contract violated: acceptance condition 2 ("old handles cannot update or delete that new incarnation").
- Testability: fs (store); callers fs+ROOT or system.
- Property: **incarnation isolation**. For any sequence create(I1), remove(I1), create(I2) at the same id/created, every op through an I1 handle errs and leaves I2's files byte-identical. Generator: op sequences with forced ID/timestamp reuse.
- Existing:
  - `store_tests::reused_id_and_timestamp_do_not_authorize_an_old_incarnation` [EX]
  - `store_tests::mutations_cannot_change_identity` [EX]: an update closure cannot change id/created/incarnation; new guard re-checked after `f`.
  - `store_tests::legacy_records_and_missing_initial_state_migrate_without_resetting_identity` [EX]
  - [PB] lookup proptest StaleSave/Remove (incarnation comparison)

**F-11 A failed start with auto-remove removed a replacement container and its anonymous volume**
- File/function: src/ops.rs `start_with_clients`.
- Old: `remove(&Container::load(&c.id).unwrap_or_else(|_| c.clone()), true, true)` reloaded by ID. If the ID now held a new incarnation, that replacement and its anonymous volumes were force-removed.
- New: `remove(c, ..)` with the original handle. `remove_with` rejects the stale incarnation, and `start_full` does `c.current()?` first.
- Contract violated: the identity of the initiating record must be retained in cleanup (doc, "Implementation").
- Testability: fs+ROOT.
- Property: F-10 (incarnation isolation) plus "no volume payload of a live incarnation is deleted by an op on another incarnation".
- Existing: `ops::tests::stale_failed_start_cannot_remove_a_replacement_or_its_volume` [EX].

**F-12 Boot recovery committed its marker before recovering, swallowed errors and adopted re-created containers**
- File/function: src/ops.rs `restore_after_boot`, new helper `prepare_after_boot`.
- Old: `write_atomic(marker)` ran first. Then `list_all().unwrap_or_default()` (a read error became zero containers), `let _ = c.update_state(..)` (errors ignored) and `Container::load(&c.id)` (follows a reused ID). On any failure, the boot was still recorded as recovered, so stale "running" states were never reset and restart-policy containers were never restarted.
- New:
  - Every record is prepared first; the first error aborts without writing the marker.
  - The marker is written only after all succeed, then restarts run.
  - `prepare_after_boot` uses `c.current()`.
- Contract violated: crash and failure ordering, "failed boot recovery does not commit its marker".
- Testability: fs+ROOT. `prepare_after_boot` is a testable unit; the marker ordering needs `restore_after_boot` with FDOCK_ROOT and a boot-id stub (it reads the current boot id, so system-ish).
- Property: **commit marker implies completed work**. For any store and any injected failure point in recovery, marker written ⇒ every record's state is non-live. Generator: stores with mixed states × fault injection (corrupt state of record k).
- Existing:
  - `ops::tests::boot_recovery_does_not_adopt_recreated_containers` [EX] (prepare_after_boot only)
  - [INT] `store_consistency.py errors()` ("failed boot recovery was marked complete")

**F-13 `docker rm` deleted anonymous volumes before checking, and removal did not recheck the latest running state under the lock**
- Files/functions: src/ops.rs `remove`, `remove_files`, new `remove_files_with_volumes`; src/container.rs `remove_with_in`.
- Old: `remove` ran `if volumes { remove_anonymous_volumes(c) }` and then `remove_files(c)`. Both used the caller's snapshot. A container that became running or restarting after the handle was loaded had its cgroup, network leases, anonymous volume data and directory deleted. Volumes were also deleted even when the subsequent `remove_dir` failed.
- New: `container::remove_with(c, |current| ..)` holds the lock, validates the incarnation, rechecks `current.running() || restarting` and bails "container is running". Only then does it release resources and volumes.
- Contract violated: Docker refuses to rm a running container without -f; "Removal validates identity and current running state before releasing resources or anonymous volumes".
- Testability: fs+ROOT (the test uses its own pid as a live process).
- Property: **destructive precondition re-validated atomically**. For any interleaving of remove(handle, force=false) with state transitions to running, either remove fails with all files and volume payload intact, or the record was non-live at the instant of deletion. Generator: states × an interleaving point.
- Existing: `ops::tests::removal_rechecks_latest_running_state_before_cleanup` [EX].

### C. Atomic replacement

**F-14 `write_atomic` temp-file collision between concurrent writers in one process (and across stems)**
- File/function: src/util.rs `write_atomic`.
- Old: `tmp = path.with_extension("tmp<pid>")`, opened with `File::create` (which truncates).
  - Two threads writing the same file used the same tmp path, so one truncated or interleaved the other's bytes and could rename a partial or mixed file into place.
  - `config.json` and `config.backup` both mapped to `config.tmp<pid>`.
  - A reused PID's leftover file was silently reused.
- New: unique `.fdock-tmp-<pid>-<seq>` siblings created with `create_new` (retry on EEXIST).
- Contract violated: acceptance condition 4 ("never share a temporary file or publish partial content").
- Testability: fs.
- Property: **atomic visibility**. Under concurrent writers (threads and processes, same path or same stem), every read of the target returns exactly one writer's complete payload, and after quiescence the directory holds only the targets. Generator: number of writers, path sets with shared stems, payload sizes; concurrent readers.
- Existing:
  - `util::tests::atomic_replacements_are_complete_across_threads_and_equal_stems` [EX]
  - `util::tests::atomic_replacements_are_complete_across_processes` [EX]
  - `util::tests::atomic_replacement_accepts_long_and_non_utf8_names_with_default_permissions` [EX]. (uncertain whether long names failed before: the old `with_extension` could push a 255-byte name over NAME_MAX; this is regression coverage of the new naming.)

**F-15 `write_atomic` leaked its temp file on write or rename failure**
- File/function: src/util.rs `write_atomic`.
- Old: a `?` on write or rename returned early, leaving `*.tmp<pid>` behind.
- New: on error the file owned by this operation is removed, and a cleanup failure is added as context.
- Contract violated: "Failed replacement cleans up its temporary file and leaves the prior target intact".
- Testability: fs (failure injected via RLIMIT_FSIZE in a child process, or by making the target a directory).
- Property: **failure atomicity**. For any injected failure (EFBIG mid-write, EISDIR on rename, ENOSPC), the target bytes are unchanged and the set of directory entries is unchanged.
- Existing:
  - `util::tests::atomic_rename_failure_preserves_target_and_removes_temporary` [EX]
  - `util::tests::atomic_partial_write_failure_preserves_target_and_removes_temporary` [EX]

### D. Read errors treated as "absent" (store core)

**F-16 A corrupt or unreadable state.json loaded as a default ("created") state**
- File/function: src/container.rs `Container::load_in`; new `util::read_json_optional`.
- Old: `util::read_json(state.json).unwrap_or_default()`. Malformed JSON, EIO, EACCES or EISDIR all looked like "never started". inspect showed "created", ps hid it, and API GET returned 200 (doc: baseline "returns HTTP 200 for malformed state").
- New: only NotFound means absent; other failures raise `StoreReadError`.
- Contract violated: acceptance condition 5.
- Testability: fs.
- Property: **fail-closed reads**. For every store file F and fault f ∈ {truncate/corrupt JSON, replace with dir, chmod 000 (if not root), replace with file for a dir}, every read API that depends on F returns Err rather than an answer computed as if F were absent. The exception is an absent optional F, which means absent. Generator: store snapshot × (file, fault) × query.
- Existing:
  - `store_tests::corrupt_state_is_not_absence_and_cannot_be_overwritten` [EX]
  - `util::tests::optional_json_only_treats_not_found_as_absence` [EX]
  - [PB] `live_tests::live_listing_matches_full_scan` (`Op::LegacyCorrupt` asserts load_in errs; end-state both-err equivalence)
  - [INT] `errors()` (HTTP 500)

**F-17 `update_state_in` overwrote a corrupt state.json with defaults (data loss)**
- File/function: src/container.rs `Container::update_state_in`.
- Old: `read_json(state).unwrap_or_default()`, then `f(&mut st)` and write. A corrupt state was replaced by default fields plus the patch, losing pid, endpoints and exit code. This also happened in the old `shim::restart_wanted` path.
- New: `read_json_optional(..)?`; errors leave the file untouched.
- Contract violated: "they cannot silently reset state".
- Testability: fs.
- Property: **read-modify-write never fabricates a base**. If the base read fails, the write must not happen (file bytes unchanged).
- Existing:
  - `store_tests::corrupt_state_is_not_absence_and_cannot_be_overwritten` [EX]
  - [PB] `live_tests::live_listing_matches_full_scan` `Op::SetState` ("corrupt ⇒ error, bytes unchanged") and `Op::LegacyCorrupt`
  - [INT] `errors()` "corrupt state was overwritten"

**F-18 Full-store listing dropped unreadable or corrupt records, and directory errors produced an empty list**
- Files/functions: src/container.rs `list_all_in`, `dir_entries`, `load_many`.
- Old: `dir_entries` used `read_dir(..)` with `Err(_) => Vec::new()`, `.flatten()` and lossy names. `load_many` used `Container::load_in(..).ok()`. A corrupt config.json simply vanished from `ps -a`, `list_all` and every consumer: name-conflict fallback, volume users, image in-use, info.
- New: everything is a Result; only NotFound means absent (`load_candidate`).
- Contract violated: acceptance condition 5. Doc: "The baseline ignores corruption in a full listing and permits reuse of a corrupted record's name".
- Testability: fs.
- Property: F-16's fail-closed property, applied to list_all_in. Also, for the full-scan oracle, a corrupt committed record makes list_all_in err.
- Existing:
  - [PB] `lookup_tests::indexed_lookup_matches_full_scan` `Op::Junk{kind:2}` (asserts list_all_in and find_in err)
  - `store_tests::corrupt_state_is_not_absence_and_cannot_be_overwritten` [EX]

**F-19 Index bucket read errors produced an empty bucket, so lookups missed real records (e.g., name reuse allowed, volume deemed unused)**
- Files/functions: src/container.rs `index::list`. Consumers:
  - `find_in`
  - `name_holder_in` (used by create/rename conflict checks)
  - `list_labeled_in`
  - `volume_users_in`
  - `list_live_in`
  - the `find_in` prefix path
- Old: `read_dir(d)` with `Err(_) => Vec::new()`, and per-record `load_in(..).ok()`. An unreadable or ENOTDIR bucket, or an indexed record directory replaced by a file, made `name_holder_in` return None (a duplicate name could be created), `volume_users_in` return [] (the volume could be removed) and `find_in` report "No such container".
- New: only NotFound means an empty bucket; other errors propagate. An indexed ID whose directory is a file gives ENOTDIR.
- Contract violated: acceptance condition 5 and acceptance condition 3 (index ≡ scan).
- Testability: fs.
- Property: **index/scan agreement including failures**. For any op sequence plus injected fault in any index directory or record, `indexed_query(q)` and `scan_query(q)` either return equal results or the indexed query errs. It must never return a strictly smaller result silently. Generator: lookup proptest ops plus a new op `CorruptIndex{bucket}`.
- Existing:
  - `store_tests::failed_index_reads_are_errors_while_missing_buckets_are_empty` [EX]
  - `store_tests::an_indexed_record_replaced_by_a_file_is_a_read_failure` [EX]
  - [INT] `errors()` ("unreadable volume index allowed data removal")

**F-20 Index markers: a non-file marker or a stat error was misread (uncertain: minor)**
- Files/functions: src/container.rs `index::ensure`, `ensure_live`, `ensure_attrs`, new `index::marker_present`.
- Old: `dir(root).join(MARKER).exists()`. A directory at the marker path counted as "indexed". EACCES or EIO on stat counted as "not indexed", triggering a re-migration attempt.
- New: is_file → true, NotFound → false, other → StoreReadError.
- Contract violated: acceptance condition 5 (doc: "all three index markers are rejected").
- Testability: fs.
- Property: F-16 fail-closed reads, with markers included in the fault domain.
- Existing: `store_tests::failed_index_reads_are_errors_while_missing_buckets_are_empty` (marker as dir; asserts StoreReadError) [EX].

**F-21 Live-index migration hid state read errors and then committed its marker, leaving a live container permanently unindexed**
- File/function: src/container.rs `index::ensure_live`.
- Old: for every directory entry (including uncommitted directories), `read_json(state).unwrap_or_default()`. An unreadable state.json of a running container was treated as not live, the marker r1 was then written, and `list_live` (`docker ps`, DNS peers) never showed that container again.
- New: only committed configs are considered; state errors propagate (no marker).
- Contract violated: "marker is written only after every existing container was indexed"; acceptance condition 3.
- Testability: fs.
- Property: **migration completeness**. If the marker exists after ensure_live, the live index ⊇ {committed records with live status}, for any fault injection during migration (errors are allowed; a silent marker is not).
- Existing:
  - `store_tests::migration_racing_current_writers_and_recreation_preserves_all_indexes` [EX] (migration interleaving)
  - [PB] `live_tests::live_listing_matches_full_scan` (old op `MigrateLive` / `LegacyCorrupt`; end check both-err)

**F-22 A record whose config ID disagrees with its directory was silently accepted or filtered (volume looked unused)**
- Files/functions: src/container.rs `Container::load_in`; consumer `volume_users_in` / `list_labeled_in` (`filter(c.id == id)`).
- Old: load_in did not check `c.id == dir`. `list_all_in` returned the mismatched record, while the indexed `volume_users_in` dropped it via `c.id == id`. So `volume rm` considered a mounted volume unused (index and scan also disagreed).
- New: mismatch → `StoreReadError`.
- Contract violated: invariant I1 (a directory is named after its ID); acceptance condition 5.
- Testability: fs.
- Property: F-19 index/scan agreement, with a "rewrite config with a different id" fault.
- Existing: `store_tests::mismatched_record_identity_is_not_an_unused_volume` [EX].

**F-23 Timestamp ties ordered differently by index and scan**
- Files/functions: src/container.rs `sort_containers`, `precedes`. Used by:
  - `list_all_in`
  - `list_live_in`
  - `list_labeled_in`
  - `volume_users_in`
  - `find_in` (exact name choice)
  - `name_holder_in`
- Old: `sort_by_key(Reverse(created))` kept directory-iteration order on ties, and `find_in`/`name_holder_in` kept the first-seen candidate (`c.created > e.created`). With equal `created`, `find_in(name)` (index order) could pick a different container than `find_among(list_all)` (scan order), and `ps` order was unstable.
- New: total order (created desc, id asc) everywhere.
- Contract violated: acceptance condition 3. Doc: baseline "ordering assertion whose ID sets were equal".
- Testability: pure for `sort_containers`/`precedes`; the queries are fs.
- Property: **deterministic total order**. For any multiset of containers, the order is a strict total order independent of input permutation. Indexed lookup ≡ scan lookup under ties. Generator: containers with created drawn from a tiny domain (to force ties) × input permutations.
- Existing:
  - `store_tests::timestamp_ties_have_the_same_order_in_all_indexes` [EX]
  - [PB] `lookup_tests::indexed_lookup_matches_full_scan` (find_in vs find_among; `clock` makes ties rare, so the generator does not target ties)

### E. Read errors authorizing destructive decisions (per subsystem)

**F-24 Network IP allocation dropped leases whose owner could not be read (duplicate IPs)**
- Files/functions: src/container.rs `holds_leases`; src/network.rs `allocate`.
- Old: `holds_leases` returned bool: `Container::load(id)` with `Err(_) => false`. `allocate` then dropped the owner's leases and could hand the same IP to a new container.
- New: `Result<bool>`, and `allocate` propagates the error.
- Contract violated: a lease is released only when its owner is known gone (acceptance condition 5: read failures cannot authorize destructive decisions).
- Testability: fs+ROOT (network lease file and containers under util::root). A pure helper could be extracted: `retain_leases(leases, cid, owner_status: Fn->Result<bool>)`.
- Property: **leases monotone under unknown owners**. For any lease map and owner-status oracle returning Err for some owners, allocate either errs or keeps every lease whose status is Err or true.
- Existing: none.

**F-25 Volume removal and prune treated a failed container read as "volume unused" (data loss)**
- Files/functions: src/ops.rs `volumes_in_use`, `volume_in_use`, `remove_volume`, `prune_volumes`.
- Old: `container::list_all().unwrap_or_default()` and `volume_users(name).unwrap_or_default()`. On a read failure (or F-18/F-19 drops), `volume rm` (non-force) and `volume prune` deleted in-use volumes.
- New: `Result`, propagated; `prune_volumes` computes `used` once and fails before any deletion.
- Contract violated: acceptance condition 5, "Volume ... deletion and pruning stop before destructive work".
- Testability: fs+ROOT.
- Property: **fail-closed destructive ops**. For any store and any injected read fault, `remove_volume(v, false)` / `prune_volumes` either err with every volume payload byte-identical, or behave exactly as on the fault-free store. Generator: volumes × container mounts × fault location (state, config, index bucket, marker).
- Existing:
  - [INT] `store_consistency.py errors()` ("unreadable volume index allowed data removal", "corrupt record authorized deletion", `volume prune --all` must fail)
  - store-level `store_tests::failed_index_reads_are_errors_while_missing_buckets_are_empty` / `mismatched_record_identity_is_not_an_unused_volume` [EX]
  - No ops-level unit test.

**F-26 Volume listing dangling filter and system df RefCount hid read errors**
- Files/functions:
  - src/api.rs GET /volumes route
  - src/cli.rs `cmd_volume` Ls
  - src/filters.rs `VolumeFilter::needs_used` (new)
  - src/api.rs `system_df` (RefCount)
- Old: `OnceCell` with `get_or_init(ops::volumes_in_use)`, which returned an empty set on error. `dangling=true` then listed in-use volumes as dangling (users then remove them); RefCount showed 0.
- New: `volumes_in_use()?` when the filter needs it.
- Contract violated: Docker's dangling semantics; acceptance condition 5.
- Testability: fs+ROOT (the route), pure for `VolumeFilter::matches` given a used-set.
- Property: F-25 fail-closed property, for queries: a query's result under a fault is either Err or the fault-free result.
- Existing: none.

**F-27 Unmounting a local volume when the live-container read failed**
- File/function: src/ops.rs `unmount_plugin_volumes`.
- Old: `!list_live().unwrap_or_default().iter().any(..)` treated an error as "no other running user" and unmounted a volume still used by running containers.
- New: Err → log and skip the unmount.
- Contract violated: acceptance condition 5.
- Testability: system (mounts). A predicate helper could be extracted (`may_unmount(live: Result<Vec<Container>>, ..) -> bool`, pure).
- Property: as F-25.
- Existing: none.

**F-28 Image untag/delete wiped repositories.json when it was unreadable**
- Files/functions: src/image.rs `untag` → `untag_in`, `delete` → `delete_in` (old `load_repos` = `read_json(..).unwrap_or_default()`).
- Old: a corrupt or unreadable repositories.json read as empty. untag/delete then saved that near-empty map, losing every tag in the store.
- New: `read_json_optional(..)?`; an error leaves everything unchanged. Note: `image::load_repos` at HEAD (used elsewhere) still swallows errors; only untag/delete were fixed.
- Contract violated: acceptance condition 5 (read failures must not authorize destruction); data loss.
- Testability: fs (`untag_in`/`delete_in` take `root` and an `emit` closure).
- Property: **read-modify-write of persisted maps never fabricates a base** (same as F-17) for any corrupt repositories.json: error, no event, store snapshot unchanged.
- Existing: `image::tests::unreadable_repositories_cannot_authorize_image_removal` [EX].

**F-29 Image variant GC deleted variants used by containers when the container read failed**
- Files/functions: src/image.rs `drop_unreferenced` / new `unreferenced_children` (from `untag_in`, `delete_in`).
- Old: `in_use = list_all().map(..).unwrap_or_default()`. A failed container read meant no image was in use, so platform variants used by containers were deleted (meta + blob). Also, repos were saved before the decision was made.
- New: the decision is made before publishing repos; container read errors abort with no change. Containers are not read when no candidate exists.
- Contract violated: acceptance condition 5 ("image ... deletion ... stop before destructive work").
- Testability: fs.
- Property: F-25 fail-closed property over (repos, containers, fault). Also a **reference-safety** invariant: after untag/delete, every image ID referenced by a tag, variant or container still has its meta and blob.
- Existing:
  - `image::tests::variant_removal_read_failure_preserves_repository_and_all_images` [EX]
  - `image::tests::variant_removal_retains_container_and_repository_references` [EX]
  - `image::tests::removal_without_unreferenced_variants_does_not_read_containers` [EX] (scope/perf, not a bug)

**F-30 `docker rmi` removed an image used by containers when the container read failed**
- Files/functions: src/cli.rs `containers_using`, `cmd_rmi`.
- Old: `list_all().unwrap_or_default()` gave no users, so rmi deleted without `-f`.
- New: `Result`, propagated.
- Contract violated: Docker's "conflict: unable to delete ... image is being used"; acceptance condition 5.
- Testability: fs+ROOT. `containers_using` could take a root.
- Property: F-25 fail-closed property for rmi.
- Existing: none.

**F-31 Plugin disable/remove proceeded when the plugin's container could not be read**
- File/function: src/managed.rs `disable` (also reached by `remove` with force).
- Old: `if let Ok(c) = Container::load(..) { remove }`. Any read error was treated as "no container", so the plugin was marked disabled (and removed) while its container still existed or ran.
- New: NotFound → ok, other errors → return Err.
- Contract violated: acceptance condition 5 ("Volume/image/plugin deletion ... stop").
- Testability: fs+ROOT.
- Property: F-25 fail-closed property: under config or state faults (corrupt or directory), disable and remove err and the whole store snapshot is unchanged; the missing-container case still succeeds.
- Existing:
  - `managed::tests::container_read_failures_prevent_plugin_disable_and_removal` [EX]
  - `managed::tests::missing_container_still_allows_plugin_disable` [EX]

### F. Read errors reported as success or "gone" (waits, lookups, frontends)

**F-32 `wait_stopped` treated any read error as "container gone"; callers ignored its result**
- Files/functions: src/ops.rs `wait_stopped`. Callers:
  - ops `stop`, `kill`, `remove`
  - checkpoint `create`
  - cli `attach_socket`
- Old: `Err(_) => { last=None; true }`, returning `Option`. `stop`/`kill`/`remove`/checkpoint discarded it.
- New: `Result<Option<_>>`; only NotFound means gone, other errors propagate, and callers use `?`.
- Contract violated: acceptance condition 5 (hidden errors).
- Testability: fs+ROOT.
- Property: **error vs absence classification**. For any loader result, `wait_*` returns Err exactly when the loader fails with a non-NotFound / non-lookup error.
- Existing: `ops::tests::waits_report_corrupt_state_without_claiming_success` [EX].

**F-33 `docker wait` (CLI) printed a stale exit code on read error**
- Files/functions: src/ops.rs `wait_exit`; cli dispatch `Cmd::Wait`.
- Old: `Err(_) => return c.state.exit_code`.
- New: only a `ContainerLookupError` returns the last exit code; other errors propagate. Also uses `c.current()` (incarnation).
- Contract violated: acceptance condition 5.
- Testability: fs+ROOT.
- Property: as F-32.
- Existing: `ops::tests::waits_report_corrupt_state_without_claiming_success` [EX].

**F-34 HTTP `POST /containers/{id}/wait` reported success (exit 0 / recorded exit) on store failure**
- File/function: src/api.rs `wait_condition`, the wait route.
- Old: `Err(_) => ops::recorded_exit(id).unwrap_or(0)`, streamed as `{"StatusCode":0,"Error":null}`.
- New: lookup miss → recorded exit; other errors → `{"StatusCode":-1,"Error":{"Message":..}}` in the already-started stream.
- Contract violated: Docker wait-response Error field; acceptance condition 5.
- Testability: system-ish (needs a conn fd for `peer_gone`; a socketpair suffices) plus fs+ROOT. A pure classifier could be extracted.
- Property: as F-32.
- Existing: [INT] `store_consistency.py errors()` ("wait masked a store failure").

**F-35 `compose up` (attach mode) treated wait read errors as exit 0 and a dead worker as completion**
- Files/functions: src/compose.rs `ops_wait`, the attach loop in `impl Compose` (`rx.recv()`).
- Old: `Err(_) => return 0`; `let Ok(..) = rx.recv() else { break }`.
- New: lookup miss → 0; other errors → Err sent through the channel. A disconnected channel → error.
- Contract violated: acceptance condition 5; `--exit-code-from` / `--abort-on-container-exit` correctness.
- Testability: fs+ROOT for ops_wait; system for the loop.
- Property: as F-32.
- Existing: none.

**F-36 The shim decided restart, checkpoint exit code and die-event from state reads whose errors were hidden**
- File/function: src/shim.rs `restart_wanted`, `supervise` (checkpointed, stop_requested, backoff `st.stopping`).
- Old:
  - `read_json(state).unwrap_or_default()`: on an error, `stopping=false`, so the container restarted despite a stop request.
  - `checkpointed` → false, so the exit code was wrong.
  - `Container::load(..).map(stop_requested).unwrap_or(false)` emitted a spurious "die".
  - `unmount_plugin_volumes(&Container::load(..).unwrap_or_else(|_| cur.clone()))` used a stale snapshot.
- New: `cur = cur.current()?` (propagate, with incarnation check) and decisions use `cur.state`.
- Contract violated: a restart policy must honor `docker stop`; acceptance condition 5.
- Testability: system for `supervise`; `restart_wanted` is now pure over `Container` (code, restarts).
- Property: **restart decision is a pure function of committed state**. For any state with `stopping=true`, `restart_wanted == false`. A fault must yield an error, not a decision.
- Existing: none.

**F-37 The shim emitted a "destroy" event even when auto-remove failed**
- File/function: src/shim.rs `supervise` (auto-remove after exit; also the failed-start branch now logs).
- Old: `let _ = ops::remove_files(&cur); events::container("destroy", ..)` was unconditional.
- New: destroy only on Ok; an error is logged.
- Contract violated: Docker event semantics (destroy means removed); hidden errors.
- Testability: system. Extractable: `remove_then_event(remove: Result) -> Option<Event>`.
- Property: **events reflect committed outcomes**: a destroy event implies the record is absent.
- Existing: none.

**F-38 The DNS peer cache published an empty peer set on a failed refresh**
- Files/functions: src/dns.rs `peers` → new `peers_with_cache`.
- Old: `list_live().unwrap_or_default()` was stored as a fresh `PeerCache{generation,..}`. Every query then returned NXDOMAIN or forwarded internal names until the generation changed.
- New: an error propagates and the old cache is kept (stale generation/age), so the next query retries.
- Contract violated: "failed refreshes preserve the old cache and are retried".
- Testability: fs (`peers_with_cache(root, networks, generation, &mut cache)` is injectable).
- Property: **caches never memoize failures**. For any sequence of refreshes with injected failures, the cache content after a failed refresh equals the content before it, and the first refresh after repair returns the fault-free answer.
- Existing: `dns::tests::failed_peer_refresh_is_not_cached_as_empty_and_retries_after_repair` [EX].

**F-39 DNS store failures forwarded the query upstream or answered from the wrong networks instead of SERVFAIL**
- Files/functions: src/dns.rs `own_networks`, `local_answer`, `answer` → new `answer_with` (shared by UDP and the TCP loop in `spawn`).
- Old:
  - `own_networks`: `load(self_id).map(..).unwrap_or_default()`. A read error fell back to the initial networks, and a missing caller was treated the same way.
  - `local_answer` returned `Option`. On a local failure the query went to `forward_udp`/`forward_tcp`, which leaked internal names upstream and could return an external answer for a container name.
- New: `Result<Option<Answers>>`; Err → rcode 2 (SERVFAIL), with no forwarding.
- Contract violated: code comment, "inability to read local records is SERVFAIL, not evidence that a name is absent".
- Testability: **pure** for `answer_with(query, local, forward)` (closures); fs for `own_networks(root, ..)`.
- Property: **answer classification**. For any well-formed query: local Ok(Some) → rcode 0 and forward not called; Ok(None) → forward result or SERVFAIL; Err → SERVFAIL and forward not called; a malformed query → None. Generator: random questions × {Ok(Some(random answers)), Ok(None), Err} × forward {Some(bytes), None}.
- Existing (all [EX]):
  - `dns::tests::own_and_peer_store_failures_return_servfail_without_forwarding`
  - `dns::tests::successful_local_absent_and_forwarded_answers_keep_their_meaning`
  - `dns::tests::initial_networks_require_readable_committed_container`

**F-40 The API mapped store read failures to 404/400 instead of 500**
- Files/functions: src/api.rs `find_container`, `status_of` (new `errdefs::StoreReadError`, `errdefs::ContainerLookupError`); src/container.rs `find_in`/`find_among` now raise ContainerLookupError.
- Old:
  - `find_container` mapped every error, including EIO or corrupt JSON, to 404 "No such container".
  - `status_of` classified by message: a read error's "No such file or directory" → 404, and a serde "invalid ..." → 400.
- New: only a lookup miss → 404; StoreReadError → 500.
- Contract violated: Docker API status semantics (404 only for missing objects); acceptance condition 5 ("Store failures return HTTP 500").
- Testability: pure for `status_of` (anyhow::Error → u16). `find_container` is fs+ROOT.
- Property: **status classification is by error type, not message**. For any error chain containing StoreReadError, status is 500 whatever the message text. Generator: random messages (including "No such", "invalid", "conflict") wrapped in each error type.
- Existing: [INT] `store_consistency.py errors()` (expects 500). No unit test of `status_of`.

**F-41 `docker inspect NAME` fell back to other object kinds on store errors**
- File/function: src/cli.rs `cmd_inspect`.
- Old: `if let Ok(c) = container::find(n)`. Any container store error fell through to an image, network or volume of the same name, so the wrong object was printed with exit 0, or the result was "No such object".
- New: only `ContainerLookupError` falls through; other errors → "Error: ..." and exit code 1.
- Contract violated: errdefs comment, "Frontends may try another object kind for these errors, but must not hide store I/O errors".
- Testability: fs+ROOT (prints to stdout). The fallthrough decision could be extracted as pure.
- Property: as F-40 (classification by type).
- Existing: [INT] `errors()` (`inspect` must fail).

**F-42 Reporting paths hid container read errors (Info counts, image manifests, network inspect)**
- Files/functions:
  - src/cli.rs `info_json` (GET /info, `docker info`)
  - src/api.rs `manifest_summaries` (GET /images/json?manifests)
  - src/inspect.rs `network` (GET /networks, /networks/{id}, `network inspect`, `docker inspect`)
- Old: `list_all()/list_live().unwrap_or_default()`, which reported 0 containers, 0 users or empty `Containers`.
- New: `Result`, propagated (500 or a CLI error).
- Contract violated: acceptance condition 5 (no hidden read errors). Non-destructive. (uncertain whether the authors consider these "bugs" vs hardening; same defect class.)
- Testability: fs+ROOT.
- Property: F-26 query fail-closed property.
- Existing: none.

**F-43 Swarm task start returned a stale handle on read error; swarm removal reloaded by ID (uncertain: low impact)**
- Files/functions: src/swarm.rs `start_task` (`Container::load(&c.id).unwrap_or(c)` → `c.current()`), `service_remove_local` (`Container::load(&c.id)` → `c.current()`).
- Old: hidden read error, and an ID reload that could follow a reused ID. Swarm task IDs are random, so reuse is theoretical.
- Contract violated: acceptance condition 2 and 5 (plugin and Swarm cleanup retain identity, per the doc).
- Testability: system.
- Property: F-10.
- Existing: none.

**F-44 Plugin enable timeout cleanup reloaded by deterministic ID (uncertain: part of F-10 class)**
- File/function: src/managed.rs `enable`.
- Old: `remove(&Container::load(&c.id)?, ..)` could remove a concurrently re-created plugin container, and a read error aborted before the timeout message.
- New: `remove(&c, ..)` with the original handle.
- Contract violated: F-10.
- Testability: system (starts a shim).
- Property: F-10.
- Existing: none.

Excluded from 63dd5bc (not src/ or not behavior fixes):
- tests/compat/cli_help_diff.py: the harness reported success when no help path was enumerated. Test-infra fix outside src/.
- tests/compat/live_stress.py and tests/mutants_*.sh: test changes.
- scripts/bench_store.py and the docs evidence files: new.
- errdefs new types, `VolumeFilter::needs_used`, `Container::current` API: plumbing for the fixes above.
- `dir_entries` now skips dot-names and non-directories: needed because of the new `.locks` directory. Previously harmless, since load errors were dropped.

---------------------------------------------------------------------------
## e03cbcf (features; fixes to pre-existing code only)

Parent is a7f6a57 (branched before 63dd5bc).

**F-45 GET /system/df `ImageUsage.TotalSize` counted shared layers once per image**
- File/function: src/api.rs `df_usage`.
- Old: `total = Σ images[i].Size`.
- New: `df["LayersSize"]` (unique layers), falling back to the sum.
- Contract violated: Docker /system/df usage (layers counted once); commit message.
- Testability: **pure** (`df_usage(&mut Value)`).
- Property: **usage totals are set-based**. For any image set with shared layers, `ImageUsage.TotalSize == LayersSize <= Σ Size`, and Reclaimable <= TotalSize. Generator: random layer sets assigned to images.
- Existing: no test of `api::df_usage`. `cli::tests::df_summary_matches_docker_rules` [EX] covers the CLI twin `df_summary`.

**F-46 Paused and restarting containers counted as inactive/reclaimable in disk usage (uncertain: not mentioned in the commit message, but an explicit behavior change with a comment)**
- Files/functions: src/api.rs `df_usage` (ContainerUsage); old CLI `SystemCmd::Df`, now `cli::df_summary`.
- Old:
  - API: `State != "running"` counted as reclaimable, so paused and restarting containers were "reclaimable".
  - Old CLI counted active as `c.running()` only.
- New: running|paused|restarting are active.
- Contract violated: Docker `system df` (paused/restarting containers hold their layer).
- Testability: **pure**.
- Property: **active + reclaimable partition**. For any container list, active count + inactive count == total, reclaimable == Σ SizeRw(inactive), and the live states {running, paused, restarting} are never reclaimable.
- Existing: `cli::tests::df_summary_matches_docker_rules` [EX] (includes a paused case for the CLI).

**F-47 `fdock system df` Build Cache row hard-coded to 0**
- Files/functions: src/cli.rs old `SystemCmd::Df` arm → `cmd_df`, `df_summary`, using `api::system_df` → `build::cache_records`.
- Old: `vec!["Build Cache","0","0","0B","0B"]`.
- New: real counts and sizes.
- Contract violated: Docker `system df` output; commit message ("the row was hard-coded to 0").
- Testability: pure (`df_summary`) plus fs+ROOT (cache_records).
- Property: **summary consistency with detail**. For any df JSON, `df_summary` rows equal aggregates over the `-v` detail items (count, Σsize, reclaimable).
- Existing: `cli::tests::df_summary_matches_docker_rules` [EX]; `tests/compat/cli_api_parity.sh` "system df summary/json" [INT].

**F-48 `system df` summary formatting differed from the docker CLI (uncertain: may be classed as a compat feature)**
- Files/functions: src/cli.rs `df_summary`/`reclaimable`; src/util.rs `human_size_prec`/`go_g` (new).
- Old: `util::human_size` with no "(NN%)" on Reclaimable.
- New: go-units `%.4g` sizes and percentages.
- Contract violated: Docker CLI output parity.
- Testability: **pure**.
- Property: **go %g compatibility**. `human_size_prec(b, p)` equals a reference implementation of Go `%.*g` + units for all u64 b and p∈1..6 (differential against a model).
- Existing: `util::tests::go_precision_sizes` [EX]; `cli::tests::df_summary_matches_docker_rules` [EX].

**F-49 POST /build/prune deleted the whole build cache, ignoring filters and keep-storage; bad filters were not rejected**
- Files/functions: src/api.rs route `("POST", ["build","prune"])`; src/build.rs new `CachePrune::from_filters`, `selects`, `select_cache`, `prune_cache`.
- Old: `remove_tree(cache_dir())`, with `CachesDeleted` = all records, then `gc_layers`. The filters (until, id, type, description, inuse...) and keep-storage / reserved-space were ignored; unknown keys were not rejected with a 400.
- New: validated filters, least-recently-used-first selection under the keep budget, and gc only if something was deleted.
- Contract violated: Docker Engine API build prune semantics; commit message.
- Testability: pure for `CachePrune::selects`/`matches` and `from_filters`; fs+ROOT for `select_cache`/`prune_cache`. A pure "select from Vec<(name, record, last_used, size)>" could be extracted from `select_cache`.
- Property: **prune selection soundness and budget**. For any record set and filter: every deleted record matches the filter; if keep_storage > 0, then either remaining size <= keep, or every remaining matching record is newer than every deleted one (LRU order). With empty filters and keep = 0, all are deleted. Generator: records (id, type, description, last_used, size) × filter sets × keep.
- Existing: `build::tests::cache_prune_filters` [EX] (matches only, not budget/LRU); parity `cli_api_parity.sh` "build prune unknown key" / "bad keep-storage" [INT].

**F-50 BuildKit `Prune` RPC (`docker buildx prune`) ignored the PruneRequest and deleted every record**
- Files/functions: src/buildkit.rs `dispatch` "Prune" arm, new `prune_request`.
- Old: `s.recv()?` discarded the request. For all `usage_records()` it removed the file, sent the record, then `gc_layers`.
- New: parses filter / keepDuration / keepBytes, removes only `select_cache` hits, and runs gc only if something was removed.
- Contract violated: BuildKit PruneRequest semantics; commit message.
- Testability: pure for `prune_request` (bytes → CachePrune), except `keepDuration` reads `util::now_nanos()` (inject a clock to make it pure). The dispatch is system (h2 stream).
- Property: F-49 selection property with protobuf-encoded requests. Round-trip: encode (filters, keepDuration, keepBytes) → `prune_request` → selected set equals a model.
- Existing: `buildkit::prune_request_tests::conditions_in_one_expression_all_hold` [EX] (added in b1b2a64).

**F-51 `system prune` did not clear the build cache**
- File/function: src/cli.rs `cmd_system` (`SystemCmd::Prune`).
- Old: images, containers, networks and volumes were pruned, but the build cache was not.
- New: `build::prune_cache` with the `until` filter passed through, and the total includes f4.
- Contract violated: Docker `system prune` also removes the build cache.
- Testability: system (whole prune), fs+ROOT for the cache part.
- Property: none general beyond "system prune ⊇ builder prune with the same until". (Weak.)
- Existing: none.

**F-52 `docker cp CTR:LINK host` followed the final symlink: copied the target's content under the target's name; dangling links failed**
- Files/functions: src/transfer.rs `cp` → `cp_with`/`cp_with_input`, new `resolve_in_root`, `last_component`, `copy_into(src, name, dst)`.
- Old: `mounts::secure_join(root, path)` resolves every component including the last. `copy_into` named the copy `src.file_name()` (the target's name). The `-` tar path used `parent.join(name)` of the resolved path. A dangling link failed with "Could not find the file".
- New: without `-L`, the final component is not followed; the copy keeps the link's name; `-L` follows but keeps the link's name.
- Contract violated: docker cp symlink semantics (commit message).
- Testability: fs (temp root) for `resolve_in_root`; pure for `last_component`.
- Property: **name preservation and no-follow**. For any path p in a temp tree with random symlinks (including dangling ones), `resolve_in_root(root, p, false)` returns the copy name `last_component(p)` and a path whose `symlink_metadata` is the link itself. With `follow=true`, the returned path stays within root. Generator: random trees with relative/absolute/dangling/looping links.
- Existing: `transfer::tests::cp_copies_links_unless_following` [EX]; `transfer::tests::cp_path_components` [EX].

**F-53 `docker cp` with a relative host path resolved inside the layer store for stopped containers**
- File/function: src/transfer.rs `cp_with` (both directions).
- Old: `std::path::absolute(dst/src)` (or a raw relative path) was evaluated inside the `with_rootfs` closure, which may chdir into the container rootfs/layer store, so `docker cp c:/f ./out` wrote under the rootfs.
- New: absolutized before `with_rootfs`.
- Contract violated: host paths are relative to the caller's cwd (commit message).
- Testability: system (with_rootfs mounts or chdir for stopped containers). A refactor could make path resolution a pure function of (cwd, arg).
- Property: **host-path resolution independent of the callee's cwd**: the result equals `cwd.join(arg)` for any relative arg.
- Existing: none (unit). Possibly compose diff cases [INT] (uncertain).

**F-54 `docker export -o relative` resolved inside the rootfs**
- File/function: src/transfer.rs `export`.
- Old: `fs::File::create(p)` with a relative p inside the `with_rootfs` closure.
- New: `std::path::absolute` first.
- Contract violated: as F-53.
- Testability: system.
- Property: as F-53.
- Existing: none.

**F-55 Exporting a running container read through its mounts (/proc hang on /proc/kmsg; volume and bind contents included)**
- Files/functions: src/transfer.rs `write_tar` (new `one_fs`), `container_mount_points`, `unescape_mountinfo`, `export`.
- Old: tar of `/proc/PID/root` descended into /proc, /sys, /dev and volume mounts. It blocked on /proc/kmsg and included mounted data.
- New: mount points from `/proc/PID/mountinfo` become empty dirs/files.
- Contract violated: docker export exports only the container filesystem; mount points are empty dirs (commit message).
- Testability:
  - pure: `unescape_mountinfo`
  - fs: `write_tar` with an injected mount set (would need a parameter extraction)
  - system: `container_mount_points`
- Property: **mountinfo unescape round-trip**: for any byte string s, unescape(escape_octal(s)) == s. **Export excludes mounted content**: for any tree and mount subset M, the tar has entries for M's paths but no descendants.
- Existing: `transfer::tests::mountinfo_paths` [EX].

**F-56 `docker export` without -o wrote a tar to a terminal (uncertain: Docker compatibility guard)**
- File/function: src/transfer.rs `export`.
- Old: the tar was written to the tty.
- New: "cowardly refusing to save to a terminal".
- Contract violated: docker CLI behavior.
- Testability: system (tty).
- Property: none general.
- Existing: none.

Excluded from e03cbcf (feature): compose cp/scale/stats/events/push/export/attach, `system df -v`/`--format`, `builder du|prune` CLI and `buildx` aliasing, `stats_loop` refactor, `cmd_attach` made pub, `api::system_df` extraction (refactor), `human_size_prec`, `cp -L`, `compose cp --all/--index`.

---------------------------------------------------------------------------
## b1b2a64 (PR #8 review fixes; the code being fixed was introduced in e03cbcf or earlier)

**F-57 A build cache hit did not refresh LastUsedAt, so age and keep-storage pruning evicted hot records**
- Files/functions: src/build.rs `Builder::cache_get` (sets mtime on a hit), `cache_records` (LastUsedAt = mtime).
- Old: a hit only read the record, so mtime (LastUsedAt) stayed at creation. `until` / keepDuration / LRU keep-storage deleted recently reused records first.
- New: `set_modified(now)` on a hit.
- Contract violated: LastUsedAt means last use (BuildKit/Docker); PR #8 review P2 finding (build.rs:789).
- Testability: fs+ROOT (Builder needs the cache dir and layer dirs). Extractable: a "touch on hit" helper over a path.
- Property: **LRU monotonicity**. After any sequence of builds with cache hits, for every record LastUsedAt >= time of its last hit. Prune with keepDuration d never removes a record hit within d. Generator: sequences of (put k | hit k | advance clock | prune(d|keep)).
- Existing: none (verified manually per the PR comment).

**F-58 CreatedAt of build cache records reported as mtime (uncertain: companion to F-57)**
- File/function: src/build.rs `cache_records`.
- Old: `CreatedAt = rfc3339(mtime)`. Before F-57 this approximated creation; once hits touch mtime it would drift.
- New: birth time (`metadata.created()`), falling back to mtime.
- Contract violated: CreatedAt is creation time.
- Testability: fs.
- Property: **CreatedAt <= LastUsedAt and CreatedAt stable across hits**.
- Existing: none.

**F-59 `compose cp - SERVICE:PATH` delivered the stdin archive only to the first replica**
- Files/functions: src/compose.rs `cmd_cp`; src/transfer.rs `cp_with_input`.
- Old: each replica called `cp_with(src="-")`, which reads `io::stdin()`. The first consumed it, and later replicas unpacked an empty stream and "succeeded".
- New: the archive is spooled once to a TempPath and replayed with `File::open` per target.
- Contract violated: compose cp writes reach every replica (e03cbcf commit message); PR #8 review P2 finding.
- Testability: system (containers). Extractable: a pure/fs "fan-out a one-shot reader to N sinks" helper.
- Property: **fan-out completeness**. For any input bytes and N targets, every target receives bytes identical to the input. Generator: N∈1..5 × random archives.
- Existing: none (manually checked per the PR comment).

**F-60 Conditions within one BuildKit prune filter expression were OR'ed instead of AND'ed**
- Files/functions: src/buildkit.rs `prune_request`; src/build.rs `CachePrune.all_of`, `selects`.
- Old: `description~=a,description~=b` became Filters {description: [a,b]}, which `selects` evaluates with `.any`, deleting records matching either.
- New: id/type/description conditions in one expression go to `all_of` (AND).
- Contract violated: BuildKit filter expression semantics, documented on `prune_request`; PR #8 review P2 finding.
- Testability: **pure** (`prune_request` on bytes plus `CachePrune::matches`).
- Property: **conjunction semantics**. For any list of conditions C in one expression and any record r, matches(r) == ∀c∈C. holds(c, r). Differential against a direct model evaluator. Generator: random condition lists over {id~=, type==, description~=} × random records.
- Existing: `buildkit::prune_request_tests::conditions_in_one_expression_all_hold` [EX].

---------------------------------------------------------------------------
## 087c167 "Add compose watch and up --watch"

No bug fixes. In build.rs, `Ignore` was made `pub(crate)` and `Ignore::parse`/`is_empty` were extracted from `load` (refactor, no behavior change). Everything else is a new feature: src/watch.rs, compose `watch` / `up --watch`, WatchSession. The next two commits fix code introduced here.

---------------------------------------------------------------------------
## 6d56ba9 (fixes to 087c167)

**F-61 The inotify debounce ended a batch during repeated writes to a path already in the batch**
- Files/functions: src/watch.rs `Watcher::wait_once`, `Inotify::read_events` (now returns `(overflow, events)`).
- Old: `Ok(changed.len() > before || overflow)`. Only paths new to the batch restarted the quiet period, so a multi-write save of one file was synced mid-way.
- New: any event restarts it (`events > 0`).
- Contract violated: "Changes are debounced" (087c167 message, docs/compose-watch.md).
- Testability: fs plus real inotify and timing. Extractable as pure: a debounce state machine `(batch, event_times, quiet) -> batch_end`.
- Property: **debounce quiescence**. For any event-time sequence, the batch ends no earlier than last_event + quiet (bounded by the max wait), regardless of whether events repeat a path. Generator: timed event streams with repeated paths (simulated clock).
- Existing: `watch::tests::repeated_writes_to_one_file_keep_the_batch_open` [EX, timing-based].

**F-62 After a rebuild recreated containers, initial_sync rules were not reapplied**
- Files/functions: src/compose.rs `WatchSession::rebuild`, `WatchSession::initial_sync(services: Option<&[String]>)`.
- Old: initial_sync ran only once, in `run`. Rebuilt containers held only the image's copy, missing the synced files.
- New: on rebuild success, `initial_sync(Some(&names))`.
- Contract violated: `initial_sync` keeps containers in step with the host (docs/compose-watch.md; Docker Compose behavior).
- Testability: system. Extractable pure predicate: which triggers to sync for a set of services.
- Property: **post-rebuild convergence**. After any action sequence (sync/rebuild/restart), for every initial_sync rule, `initial_differences(root)` of each running container is empty.
- Existing: `tests/e2e_compose_watch.sh` "rebuild reapplies initial sync" [INT].

**F-63 With an `include` list, the deletion or move-away of a directory was filtered out**
- File/function: src/watch.rs `Trigger::matches`.
- Old: `if !p.is_dir() && !inc.excluded(rel)` returned false. `is_dir()` is false for a nonexistent path, so a deleted or moved directory looked like a non-included file and never reached sync; the container kept the old files.
- New: only an existing non-directory is filtered.
- Contract violated: 6d56ba9 message, "a directory deleted or moved away still reaches the sync".
- Testability: fs (temp dir; `parse` helper + `route`).
- Property: **deletions are never filtered out of an include rule**. For any include patterns and any path that existed under the rule's path and was then removed, `route` contains the rule. Generator: random trees × include globs × delete/rename ops.
- Existing: `watch::tests::include_rule_removes_included_files_of_a_moved_away_directory` [EX] (asserts the route); `ignore_include_dockerignore_and_editor_files_filter_changes` [EX] (adjusted to create files).

**F-64 Syncing a deleted path under an `include` rule removed the whole destination, including non-included (image) files (uncertain: before F-63 this was reachable only when the deleted directory's own name matched an include pattern)**
- Files/functions: src/watch.rs `Trigger::sync_into` (NotFound branch), new `remove_included`.
- Old: `remove_any(&dest_path)` did a recursive `remove_dir_all`, deleting container files the rule never synced.
- New: `remove_included` removes only included files and directories left empty.
- Contract violated: an include rule only manages included files (6d56ba9 message).
- Testability: fs (`sync_into(root, p)` with a temp root; `remove_included` is fs).
- Property: **sync only touches the rule's domain**. For any include set, container tree and host deletion, the files under dest not matched by include are byte-identical before and after `sync_into`.
- Existing: `watch::tests::include_rule_removes_included_files_of_a_moved_away_directory` [EX] (keep.txt survives).

---------------------------------------------------------------------------
## 8307fcd (fix to 087c167)

**F-65 A watch root directory that was deleted and recreated was no longer watched**
- File/function: src/watch.rs `Watcher::start_inotify`.
- Old: only the root tree was watched (`add_tree`). After `rm -rf src && mkdir src`, the inotify watch on the old inode died and edits under the new src were never reported (inotify mode; polling was unaffected).
- New: the root's parent is also watched, so the recreation is seen and the tree re-added.
- Contract violated: watch keeps containers in step with host files (087c167 message; commit message).
- Testability: fs plus real inotify.
- Property: **inotify ≡ poll equivalence**. For any sequence of fs ops (create/write/delete/rename/rmdir/recreate root), the routed change set reported by the inotify watcher equals that of the polling watcher (modulo batching). Generator: random fs op sequences, including root removal and recreation.
- Existing: `watch::tests::recreated_root_directory_is_watched_again` [EX]. `watch_roundtrip(false/true)` in `inotify_watcher_reports_changes_in_new_directories_and_deletions` / `polling_watcher_reports_the_same_changes` [EX] covers a fixed sequence of the equivalence idea.

---------------------------------------------------------------------------
## Summary of general properties (and which bugs each would catch)

- P1 **Serializability of metadata writers** (threads/processes, stale handles): F-01..F-05, F-07.
- P2 **Deletion is final / incarnation isolation** (op sequences with forced ID+timestamp reuse, interleavings): F-06..F-11, F-43, F-44.
- P3 **Fail-closed reads**: for any store, any injected read fault (corrupt JSON, ENOTDIR, EISDIR, EACCES, ID mismatch, marker-as-dir) and any operation, result = Err with no fs change, or = fault-free result. Absent optional files remain absence. Catches F-12, F-16..F-22, F-24..F-42.
- P4 **Index ≡ scan with ties and failures** (extend the existing proptest with tie-heavy clocks and a CorruptIndex op): F-19, F-21..F-23.
- P5 **Atomic write visibility and failure atomicity**: F-14, F-15.
- P6 **Commit-marker implies completed work** (crash/fault injection): F-12, F-21.
- P7 **Pure classifiers**: DNS answer_with, API status_of, wait classifiers: F-32..F-34, F-39, F-40.
- P8 **Prune selection soundness, LRU budget, AND semantics, timestamp monotonicity**: F-49, F-50, F-57, F-60.
- P9 **df aggregates** (set-based totals, partition): F-45..F-47.
- P10 **Watch: inotify ≡ poll; debounce quiescence; include-domain confinement; deletions never filtered**: F-61, F-63..F-65.

## Counts

| Commit | Bug fixes | Of which uncertain |
| --- | --- | --- |
| 63dd5bc | 44 (F-01..F-44) | 4 (F-20, F-42, F-43, F-44) |
| e03cbcf | 12 (F-45..F-56) | 3 (F-46, F-48, F-56) |
| b1b2a64 | 4 (F-57..F-60) | 1 (F-58) |
| 087c167 | 0 (feature + refactor) | 0 |
| 6d56ba9 | 4 (F-61..F-64) | 1 (F-64) |
| 8307fcd | 1 (F-65) | 0 |
| **Total** | **65** | **9** |

63dd5bc by class:

| Class | Bugs |
| --- | --- |
| Lost update | 5 (F-01..F-05) |
| Deletion, incarnation, creation | 8 (F-06..F-13) |
| Atomic write | 2 (F-14, F-15) |
| Store-core hidden reads, index/record disagreement, ordering | 8 (F-16..F-23) |
| Destructive decisions on failed reads | 8 (F-24..F-31) |
| Waits, lookups, frontends, DNS, shim, reporting | 13 (F-32..F-44) |

Testability (approximate, primary unit):

| Testability | Count | Bugs |
| --- | --- | --- |
| pure | 9 | F-23 (sort), F-39, F-40, F-45, F-46, F-47, F-48, F-50, F-60 |
| fs (temp dir, root-parameterized) | 22 | F-01..F-02 store part, F-06..F-10, F-14..F-22, F-28, F-29, F-38, F-52, F-63, F-64 |
| fs+ROOT (FDOCK_ROOT child) | 19 | F-02, F-11..F-13, F-24..F-26, F-30..F-33, F-35, F-41, F-42, F-49, F-51 (cache part), F-57, F-58 |
| system | 15 | F-03..F-05 (running part), F-27, F-34, F-36, F-37, F-43, F-44, F-53..F-56, F-59, F-62, plus the timing/inotify-dependent F-61, F-65 |

Existing coverage at HEAD:

| Coverage | Count |
| --- | --- |
| Covered by some test | 46 |
| Covered by a proptest | 10: F-01, F-02, F-06, F-08, F-10, F-16, F-17, F-18, F-21 (serial op-sequence models only, no interleavings or fault injection beyond corrupt JSON), and F-23 weakly (the ties are rarely generated) |
| Covered only by integration (store_consistency.py / e2e / parity) | 6: F-03, F-04, F-34, F-40, F-41, F-62. F-12 and F-25 have unit coverage only for parts (prepare_after_boot; store-level volume users). |
| No test at all | 19: F-05, F-09, F-24, F-26, F-27, F-30, F-35, F-36, F-37, F-42, F-43, F-44, F-51, F-53, F-54, F-56, F-57, F-58, F-59 |
