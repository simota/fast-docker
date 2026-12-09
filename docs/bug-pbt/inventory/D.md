# Bug-fix inventory, batch D

Commits: bd7becf, a98ddec, cfd7e10, 4eee383, ae1e044, 94aded9, 9e56adc, 8b4cb76.
Docs: docs/performance/log-history.md and docs/performance/repository-efficiency.md. Review: PR #1 comments.
Repo at HEAD 91ffd90. Every function named below still exists at HEAD under the same name unless the entry says otherwise.
"Old" means the parent of the commit. "API" means the Engine API in src/api.rs. "CLI" means src/cli.rs.

Bugs found:
- bd7becf, cfd7e10: none. Their changes are features, refactors or build changes.
- a98ddec: D-01.
- 4eee383: D-02..D-21.
- ae1e044: D-22..D-29.
- 94aded9: D-30..D-33.
- 9e56adc: D-34.
- 8b4cb76: D-35, D-36.

---

## a98ddec — Require every label filter to match when listing containers

### D-01 API container list treated several `label` filters as alternatives
- File and function: src/api.rs `filters_match_container`. It was removed in 4eee383. The logic now lives in src/filters.rs `ContainerFilter::matches` and `Filters::labels_match`.
- Old behavior: `by_key.values().all(|alts| alts.iter().any(...))` applied to every key, `label` included. Example: `GET /containers/json?filters={"label":["app=x","tier=web"]}`, with lbl1 labeled app=x,tier=web and lbl2 labeled app=x,tier=db, returned both. `docker compose logs web` therefore listed every container in the project.
- New behavior: `if *key == "label" { alts.iter().all(matches) } else { alts.iter().any(matches) }`. Only lbl1 is returned.
- Contract violated: moby's `MatchKVList` requires every label pair to match.
- Testability: pure. At HEAD, use `ContainerFilter::compile_with` with stub lookups and then `matches`.
- Property: label filters are monotone. Adding a label value never enlarges the selected set. Equivalently, matches(F ∪ {label=l}) ⇒ matches(F).
  - Generator: random label maps on containers (0–5 keys, with shared keys/values and empty values).
  - Filter values: `k`, `k=v`, `k=` (empty value), and `k=v=w` (value containing `=`). Include repeated identical values.

---

## 4eee383 — Share one implementation of list and prune filters between CLI and API

Before this commit the CLI and the API each had their own filter code: `cli::container_matches`, the inline closures in `cmd_network`/`cmd_volume`, `cli::image_rows`, `api::parse_filters`, `api::filters_match_container`, the inline network/volume/image closures in `api::route`, `api::image_time_filter`, `ops::PruneFilter::{from_map,from_args}` and `events::Filter::parse`. All of these were replaced by src/filters.rs (`Filters`, `ContainerFilter`, `ImageFilter`, `NetworkFilter`, `VolumeFilter`, `PruneFilter`) and `events::Filter::new`. Each divergence is listed below as its own bug.

### D-02 CLI `ps` combined several values of one key with AND
- File and function: src/cli.rs `container_matches` (removed). Now `filters::ContainerFilter::matches`, called from `cli::cmd_ps`.
- Old behavior: `filters.iter().all(|f| ...)` over every `k=v` flag. Example: `fdock ps -a --filter status=exited --filter status=running` returned nothing. `name=a --filter name=b`, `ancestor=x --filter ancestor=y` and `id=..`, `network=..`, `volume=..`, `exited=0 --filter exited=1` also always returned nothing.
- New behavior: `f.any("status", ...)` and similar. Values of one key are alternatives. Only `label` requires every value.
- Contract violated: moby `filters.Args` semantics, and parity with the API, which already used OR.
- Testability: pure.
- Property: for any non-label key k, adding a value is monotone non-decreasing: matches(F) ⇒ matches(F ∪ {k=v}).
  - Also a parity property: the CLI and API front ends give the same result for the same filter multiset.
  - Generator: keys from CONTAINER_KEYS, with 1–3 values per key, some duplicated. Containers in every state in CONTAINER_STATES.

### D-03 API `exited=N` matched containers that had not exited
- File and function: src/api.rs `filters_match_container` (removed). Now `ContainerFilter::matches` uses `self.exited` and checks `c.state.status == "exited"`.
- Old behavior: `"exited" => c.state.exit_code.to_string() == v`. Example: `?all=1&filters={"exited":["0"]}` also returned created and running containers, because their exit_code defaults to 0.
- New behavior: a container matches only when `c.state.status == "exited" && self.exited.contains(&exit_code)`. The CLI already behaved this way.
- Contract violated: moby `exited` selects exited containers only. This was also a CLI/API inconsistency.
- Testability: pure.
- Property: for every container c with status ≠ exited and every N, `exited=N` does not match c.
  - Generator: status across all 7 states, exit codes {0, 1, -1, 125, 137, 255, i32::MAX}, and a filter N equal to the exit code.

### D-04 API `ancestor` did not resolve image references
- File and function: api.rs `filters_match_container` (removed). Now `ContainerFilter::compile_with` resolves `ancestors` through `image_id_of`, and `matches` compares the resolved ID.
- Old behavior: `"ancestor" => c.spec.image == v || c.spec.image_id.contains(v)`. Example: a container created from `alpine` (spec.image "alpine") was not matched by `ancestor=alpine:latest` or `ancestor=docker.io/library/alpine`. The CLI version also called `image::resolve(v)`.
- New behavior: the reference is resolved once, and a container matches when its image ID equals the resolved ID.
- Contract violated: docker `ancestor` accepts any reference to the image. This was also a CLI/API inconsistency.
- Testability: pure. `compile_with` takes the resolver as a closure.
- Property: ancestor matching is invariant under reference normalization. If r1 and r2 resolve to the same ID, they match the same containers.
  - Generator: equivalent spellings (`name`, `name:latest`, `docker.io/library/name:latest`, the full ID, a 12-character ID prefix, and `sha256:` with and without the prefix).

### D-05 Container filter keys `health`, `publish`, `expose`, `isolation` and `is-task` were silently ignored (CLI and API)
- File and function: the `_ => true` arm in cli `container_matches` and in api `filters_match_container`. Now `ContainerFilter::matches`, which has `health`, `publish`, `expose`, `isolation` and `is_task` arms, plus `port_match` and `exposed_ports`.
- Old behavior: `fdock ps --filter health=unhealthy` and `?filters={"publish":["80"]}` returned every container.
- New behavior: each key is evaluated.
- Contract violated: docker documents these filter keys for `ps` and `/containers/json`. An accepted option was silently ignored.
- Testability: pure. `port_match` is a pure helper.
- Property: a filter on key k never selects a container that the key's predicate rejects.
  - For ports, compare with an oracle: `port_match(f, p, proto)` ⇔ p ∈ [lo, hi] ∧ proto == (given or "tcp").
  - Generator: ports 0, 1, 65535, lo == hi, lo > hi, a missing `/proto`, `udp`/`sctp`, and non-numeric ranges.

### D-06 Unknown filter keys were silently ignored on every list command and endpoint
- Files and functions: cli `container_matches`, `cmd_network` Ls, `cmd_volume` Ls, `image_rows`, events `Filter::parse`, `registry::search_filtered`, and api list routes. Now `Filters::validate(&KEYS)`, used inside each `*Filter::compile`, `events::Filter::new` and `search_filtered`.
- Old behavior: a misspelled key such as `--filter lable=x` or `?filters={"stauts":["running"]}` was ignored, and the full unfiltered list came back. The API images endpoint also accepted `label!`.
- New behavior: the error `invalid filter '<key>'` is returned as InvalidParameter, which maps to HTTP 400.
- Contract violated: moby rejects unsupported filter keys with `invalid filter`. The commit message says "Unknown keys were silently ignored everywhere."
- Testability: pure.
- Property: for every key k not in the resource's accepted set, compile returns an InvalidParameter error that names k.
  - Generator: random keys plus near-misses: case variants (`Label`, before lowercasing in from_cli), plurals (`labels`), `label!` on list endpoints, the empty key `""`, and keys accepted by a different resource (e.g. `driver` on containers).

### D-07 API prune endpoints ignored unknown filter keys, so prunes were broader than requested
- File and function: `ops::PruneFilter::from_map` (removed), which the API used for `/containers/prune`, `/images/prune`, `/networks/prune` and `/volumes/prune`. Now `filters::PruneFilter::compile(f, extra)` followed by `ops::prune_*`.
- Old behavior: `from_map` only read `label`, `label!` and `until`. `POST /containers/prune?filters={"lable":["keep"]}` therefore deleted every stopped container. The CLI path (`from_args`) already rejected unknown keys.
- New behavior: the API returns 400 `invalid filter 'lable'` and deletes nothing.
- Contract violated: moby validates prune filters with `invalid filter`. This was also a CLI/API inconsistency, and it can cause data loss.
- Testability: pure for `PruneFilter::compile`. The deletion itself is fs/system in `ops::prune_*`.
- Property (safety): prune with filter F deletes a subset of what prune with no filter deletes. If F has an unaccepted key, it deletes nothing (compile fails before anything is listed).
  - Generator: key sets drawn from PRUNE_KEYS ∪ extras ∪ typos.

### D-08 An unparsable `until` was silently dropped, so prune ignored age (CLI and API)
- File and function: `ops::PruneFilter::from_map`, `until: filters.get("until")...and_then(parse_time)` (removed). Now `PruneFilter::compile` (and `ImageFilter::compile_with`) use `ok_or_else(invalid_parameter("invalid filter 'until=…'"))`.
- Old behavior: `fdock container prune --filter until=yesterday` or `until=10x` parsed to `None`, and every stopped container was pruned whatever its age.
- New behavior: the error `invalid filter 'until=10x'` is returned and nothing is pruned.
- Contract violated: moby rejects an invalid `until` timestamp. This is data loss.
- Testability: pure.
- Property: for every string u, compile with `until=u` either fails, or yields Some(t) with t == events::parse_time(u). It never silently yields None.
  - Generator: durations (`1h`, `0s`, `-1h`, `1.5h`), RFC3339 with and without zone, unix seconds and fractional seconds, empty string, garbage, overflow (`99999999999999999999`).

### D-09 Invalid filter values were silently accepted instead of rejected
- Files and functions: old cli and api matchers. Now `ContainerFilter::compile_with` (`status`, `health`, `exited`, `is-task`), `Filters::bool_value` (`dangling` on images, networks and volumes, plus API prune `dangling`/`all`), and `NetworkFilter::compile` (`type`).
- Old behavior:
  - `status=bogus` returned an empty list.
  - `exited=x` returned an empty list.
  - Volume and network `dangling=maybe` were treated as false, so the result was inverted.
  - Network `type=foo` was compared as non-custom, so builtin networks came back.
  - API image prune `dangling=0` was not treated as "false/all", because it only looked for "false".
- New behavior: `invalid filter 'status=bogus'`, `strconv.Atoi: parsing "x": invalid syntax`, `invalid filter 'dangling=maybe'` and `invalid filter: 'type'='foo'`, all as InvalidParameter (400).
- Contract violated: moby validates these values.
- Testability: pure.
- Property: for every key with an enumerated or boolean domain D and every value v ∉ D, compile fails. For v ∈ D, compile succeeds.
  - Generator: domain members, case variants (`True`, `RUNNING`), whitespace-padded values, the empty string, and `1`/`0` for booleans.

### D-10 A malformed `filters` query parameter was treated as "no filters"
- File and function: api `parse_filters` (removed). Now `Filters::from_query`. This applies to every list, prune, events and search endpoint, and also to `swarm_route` through `.to_hash_map()`.
- Old behavior:
  - `serde_json::from_str(s).ok()`: invalid JSON such as `{bad` gave an empty map, and the full list came back (or everything was pruned).
  - A non-list value (`{"status":"running"}`) became an empty list, so the filter was ignored.
- New behavior: 400 with `invalid filter: …` or `values of 'k' must be a list`.
- Contract violated: moby returns 400 for an unparsable `filters` value. For the prune endpoints this can cause data loss.
- Testability: pure.
- Property: `from_query` is total. It returns Ok exactly for JSON objects whose values are arrays of strings or objects of bools.
  - Round-trip property: from_query(to_json(from_cli(args))) == from_cli(args).
  - Generator: arbitrary JSON (null, numbers, nested arrays, arrays containing non-strings), whitespace-only and empty input.

### D-11 CLI `--filter` without `=` was silently ignored on most commands
- Files and functions: cli `container_matches`, network/volume Ls closures and events `Filter::parse`, all of which used `split_once('=').unwrap_or((f,""))`. Now `Filters::from_cli`, which returns the client error `bad format of filter (expected name=value)`.
- Old behavior: `fdock ps -a --filter nokey` listed everything. Prune and search already rejected this input.
- New behavior: the client error above.
- Contract violated: docker CLI `opts.ParseFlag`. This was also inconsistent between the CLI's own subcommands.
- Testability: pure.
- Property: for every arg without `=`, `from_cli` returns Err. For every arg with `=`, it returns Ok.
  - Generator: strings with zero, one and several `=`, a leading `=`, and a trailing `=`.

### D-12 CLI filter keys and values were not normalized
- File and function: same old parsers. Now `Filters::from_cli`: `f.add(&k.trim().to_lowercase(), v.trim())`.
- Old behavior: `--filter Status=running` or `--filter " status = running"` matched the `_ => true` arm and was ignored.
- New behavior: the key is lowercased and trimmed, and the value is trimmed, as in docker's `ParseFlag`.
- Contract violated: docker CLI ParseFlag normalization.
- Testability: pure.
- Property: from_cli(["K=V"]) == from_cli([lower(trim(K)) + "=" + trim(V)]).
  - Generator: mixed case, Unicode case, surrounding whitespace and tabs.

### D-13 A `before`/`since` reference that cannot be resolved returned an empty list instead of an error
- Files and functions: cli/api `container::find(v).is_ok_and(...)` and api `image_time_filter`, which used `...is_some_and(...)`. Now `ContainerFilter::compile_with` and `ImageFilter::compile_with`, which propagate `No such container: x` / `No such image: x`. The API maps these to 404.
- Old behavior: `ps --filter before=missing` gave an empty list. `/images/json?filters={"before":["missing"]}` excluded every image.
- New behavior: an error.
- Contract violated: moby fails the request when the reference container or image does not exist.
- Testability: pure (the lookup is injected).
- Property: if any `before`/`since` reference fails to resolve, compile fails. Otherwise, matching equals the oracle created < min(before) ∧ created > max(since).

### D-14 CLI `images` ignored every filter except `dangling=true`
- File and function: src/cli.rs `image_rows` (still present). Old code: `let dangling_only = filters.iter().any(|f| f == "dangling=true")`. Now `ImageFilter::compile(...)`, `filter.matches(i)`, and row-level `filter.reference_match(format!("{}:{}", r, t))`.
- Old behavior: `fdock images --filter reference=alpine`, `label=x`, `before=img`, `since=img`, `until=1h` and `dangling=false` all listed every image. The API honored most of these.
- New behavior: every IMAGE_KEYS filter is applied. A `reference` filter also hides tag rows that do not match.
- Contract violated: docker `images --filter`. This was also a CLI/API inconsistency.
- Testability: pure for `ImageFilter`. Row expansion in `image_rows` reads the image store (fs), but the row/reference logic could be extracted into a pure function over `(Image, filter)`.
- Property: CLI/API parity. The set of image IDs from `image_rows(filters)` equals the set the API selects for `from_query(json(filters))`.
  - Generator: images with 0–3 tags (including the same repo with different tags), labels, creation times equal to the reference time (boundary for strict `<`/`>`), and glob references (`ali*`, `alpine:3*`).

### D-15 API `/images/json` ignored `until`
- File and function: api route `("GET", ["images","json"])`. The old code never read `until`. Now `ImageFilter.until`.
- Old behavior: `?filters={"until":["1h"]}` returned every image.
- New behavior: images created before the `until` time.
- Contract violated: moby's image list accepts `until` (API ≥1.40).
- Testability: pure.
- Property: the until filter selects exactly the images with created < parse_time(u).
  - Generator: the boundary created == t.

### D-16 CLI `network ls` matched labels by key only, ignored `scope`/`type`/`dangling`, and ANDed repeated values
- File and function: cli `cmd_network` Ls closure (replaced by `NetworkFilter::matches`).
- Old behavior:
  - `"label" => n.labels.contains_key(v.split('=').next())`: `--filter label=env=prod` also listed networks labeled env=dev.
  - `scope`, `type` and `dangling` fell into `_ => true`.
  - `all()` over repeated keys meant `name=a --filter name=b` returned nothing.
  - The API version already handled all of these correctly.
- New behavior: shared `NetworkFilter`.
- Contract violated: docker `network ls --filter`. This was also a CLI/API inconsistency.
- Testability: pure.
- Property: CLI/API parity, plus the label-monotonicity property from D-01.
  - Generator: label values that share a key but differ in value.

### D-17 CLI `volume ls` matched labels by key only, ignored `driver`, treated `dangling=1` as false, and ANDed repeated values
- File and function: cli `cmd_volume` Ls closure (replaced by `VolumeFilter::matches`).
- Old behavior:
  - `"dangling" => (val == "true") == volume_in_use(..).is_none()`: `dangling=1` listed in-use volumes, the opposite of what was asked.
  - The label check had the same key-only problem as D-16.
  - `driver` was ignored.
- New behavior: shared `VolumeFilter`, with `bool_value` for `dangling`.
- Contract violated: docker `volume ls --filter`. This was also a CLI/API inconsistency.
- Testability: pure (`in_use` is a closure).
- Property: equivalent boolean spellings give equal results: `dangling=1` ≡ `dangling=true` and `dangling=0` ≡ `dangling=false`. In addition, dangling=true and dangling=false partition the volume set.

### D-18 API `/volumes` treated several `label` filters as alternatives; an empty value list excluded everything
- File and function: api route `("GET", ["volumes"])`. The old closure `ok(key, pred) = filters.get(key).map(|vs| vs.iter().any(pred))` was also used for `label`. Now `VolumeFilter::matches` through `Filters::labels_match` and `Filters::any`, which returns true for an empty list.
- Old behavior: `?filters={"label":["env=prod","env=dev"]}` returned both volumes, where moby returns none. `{"name":[]}` returned nothing, because any over an empty list is false.
- New behavior: labels are ANDed. An empty value list means no constraint.
- Contract violated: moby `MatchKVList`. The network endpoint was already correct, so this was also internally inconsistent.
- Testability: pure.
- Property: label monotonicity (D-01). The empty-list case: from_query(`{"k":[]}`) selects the same set as no filter.

### D-19 Events: several `label` filters were treated as alternatives (CLI and API)
- File and function: src/events.rs `Filter::matches` (still present). The old code used `vals.iter().any(...)` for every key, `label` included.
- Old behavior: `fdock events --filter label=app=x --filter label=app=y` matched an event with app=x.
- New behavior: `self.f.values("label").iter().all(label_ok) && …any…`. The commit added the test `!f(["label=app=x","label=app=y"]).matches(&ev)`.
- Contract violated: moby's events filter uses `MatchKVList` for labels.
- Testability: pure.
- Property: label monotonicity over event attribute maps.
  - Generator: event JSON with random Type/Action/Actor.Attributes, including attributes that collide with `name` and `image`.

### D-20 API image prune left out `Untagged` entries in its report
- File and function: api route `("POST", ["images","prune"])`. Now `ops::prune_images` returns `Vec<ImagePruned>`, which the API maps to `{"Untagged": t}` / `{"Deleted": id}`.
- Old behavior: `deleted.push(json!({"Deleted": img.id}))` only. `docker image prune -a` through the API printed no "untagged:" lines, while `fdock image prune` did print them.
- New behavior: one Untagged entry per tag, followed by Deleted.
- Contract violated: moby's `ImageDeleteResponseItem` list includes Untagged entries. This was also a CLI/API inconsistency.
- Testability: fs. It needs an image store under a temporary FDOCK_ROOT and calls container::list_all, image::list, image::delete and gc_layers. A pure planner `(images, used_ids, all, pf) -> Vec<ImagePruned>` could be extracted.
- Property: for every pruned image with tags T, the report contains exactly T as Untagged entries, then one Deleted entry with its ID. The CLI lines are a bijection of the API entries.

### D-21 Name filter had no exact-match fallback (uncertain: probably unobservable for valid names)
- File and function: old cli/api used `util::filter_regex_match(v, name)` only. Now `filters::name_match` returns `pattern == name || regex`.
- Old behavior: a pattern that is an invalid regex, or whose regex does not match itself, never matched the identical name.
- New behavior: an exact match always matches, as in moby's `Args.Match`, which calls `ExactMatch` first.
- Uncertainty: docker name charsets (`[a-zA-Z0-9][a-zA-Z0-9_.-]`) contain no regex metacharacters that fail to self-match, so this may not be reachable with valid names.
- Testability: pure.
- Property: reflexivity. For every name n, name_match(n, n) holds.
  - Generator: arbitrary strings including `+`, `[`, `(`, `\`, `*`.

---

## ae1e044 — Validate create requests the same way for run/create and the API

Before this commit the daemon-side checks lived only in `api::create_from_api`. They now live in `ops::validate_create`, which `ops::create` always calls.

### D-22 CLI accepted a relative `--workdir`
- File and function: `ops::validate_create` (new), called from `ops::create`. The old check existed only in api `create_from_api`.
- Old behavior: `fdock run -w rel alpine` created the container.
- New behavior: `the working directory 'rel' is invalid, it needs to be an absolute path` (InvalidParameter).
- Contract violated: Docker rejects a relative WorkingDir. This was also a CLI/API inconsistency.
- Testability: pure (`validate_create(&CreateOpts)`).
- Property: CLI/API validation parity. For every CreateArgs a, validate_create(create_opts(a)) has the same Ok/Err result (and message) as the API for the docker-CLI-equivalent JSON body.
  - Generator: workdir values: "", "/", "rel", "./x", "/a/../b", and a leading space.

### D-23 CLI `--runtime` was parsed and dropped, so any runtime name was accepted
- File and function: `cli::create_opts` now sets `o.runtime`, and `validate_create` checks it.
- Old behavior: `fdock run --runtime kata alpine` succeeded silently.
- New behavior: `unknown or invalid runtime name: kata`.
- Contract violated: Docker rejects an unknown runtime. The flag was silently ignored.
- Testability: pure.
- Property: the parity property from D-22, plus: validate accepts the runtime iff runtime ∈ {"", runc, io.containerd.runc.v2, fdock}.
  - Generator: case variants and whitespace.

### D-24 CLI accepted `-p`/`-P` together with `--network container:X`
- File and function: `validate_create`.
- Old behavior: `fdock run -p 80 --network container:web alpine` was accepted.
- New behavior: `conflicting options: port publishing and the container type network mode`.
- Contract violated: Docker rejects this combination. This was also a CLI/API inconsistency.
- Testability: pure.
- Property: parity (D-22).
  - Generator: publish lists that are empty or non-empty, publish_all, and network values `container:`, `container:x`, `containerx`, `bridge`.

### D-25 API: `AutoRemove` together with a restart policy returned 409 instead of 400
- Files and functions: api `create_from_api`, old `bail!("conflicting options: …")`. `status_of` mapped the message to 409 because it contains "onflict". Now `validate_create` returns `invalid_parameter(...)`, and `status_of` maps InvalidParameter to 400.
- Old behavior: `{"HostConfig":{"AutoRemove":true,"RestartPolicy":{"Name":"always"}}}` returned HTTP 409.
- New behavior: HTTP 400.
- Contract violated: moby returns InvalidParameter (400). The commit message says the 409 was "inferred from the word 'conflict'".
- Testability: pure. Both `validate_create` and `status_of` are pure.
- Property: every error from validate_create has status_of(e) == 400, whatever its wording.
  - Generator: every validate_create failure case.

### D-26 CLI `--rm` with `--restart`: wrong message and wrong error class
- File and function: `cli::create_opts`. The old code used `bail!("Conflicting options: --restart and --rm")`. The new code returns `client_err("conflicting options: cannot specify both --restart and --rm")`.
- Old behavior: the message was printed as `fdock: Error response from daemon: Conflicting options: --restart and --rm`.
- New behavior: the docker CLI's client-side wording, framed as a flag error (exit 125, `--help` hint).
- Contract violated: docker CLI (29) message and framing.
- Testability: pure for `create_opts` (check the error type and message). The framing itself is system-level; see D-27.
- Property: for every args with rm ∧ restart ∉ {none, "no", "no:N"}, create_opts returns a ClientError with exactly that message.
  - Generator: restart values `no`, `no:3`, `always`, `on-failure:0`, `bogus`.

### D-27 CLI `create`/`run` errors were framed wrongly
- File and function: `cli::main` error handling, which is still `pub fn main() -> i32`.
- Old behavior:
  - `create` daemon errors printed `fdock: Error response from daemon: …` plus `Run 'fdock run --help'`, naming the wrong subcommand, and exited 125.
  - Client (flag) errors in run/create were printed bare, with no `prog: ` prefix and no `--help` hint.
- New behavior:
  - Client errors print `prog: msg`, then `Run 'prog <sub> --help'`, and exit 125.
  - `create` daemon errors print `Error response from daemon: msg` and exit 1.
  - `run` daemon errors keep the hint.
- Contract violated: docker 29 CLI output and exit codes, as stated in the commit message.
- Testability: system. It prints and returns a process exit code. A pure `frame_error(subcmd, &err) -> (String, i32)` could be extracted cleanly from the match.
- Property: for each (subcmd ∈ {run, create, other}) × (error class ∈ {Reported, ClientError, other}), the output is fully determined. Any hint names subcmd itself.

### D-28 `--pull never` with a missing image named it differently from the API
- File and function: `ops::ensure_image`.
- Old behavior: `fdock run --pull never nosuch` printed `No such image: nosuch`.
- New behavior: `Reference::parse(name).familiar_string()` gives `No such image: nosuch:latest`, matching the API's earlier message.
- Contract violated: Docker/API message consistency.
- Testability: fs, since `image::resolve` needs a store. The formatting is pure (`Reference::familiar_string`).
- Property: for every unresolvable reference r, the CLI and API error messages are equal.
  - Generator: references with and without a tag, a digest, a registry, or a `library/` prefix.

### D-29 Error precedence: the API checked image existence before the settings checks (uncertain: low impact)
- File and function: old `create_from_api`, which ran log-driver validation, then image resolution (404), then workdir/runtime/etc. Now `ops::create` runs `validate_create` before `ensure_image`.
- Old behavior: a request with both a missing image and a relative WorkingDir returned 404.
- New behavior: 400. This matches moby, where `verifyContainerSettings` runs before the image lookup.
- Uncertainty: the commit message does not state this.
- Testability: fs.
- Property: for a request with an invalid setting, the status is 400 whether or not the image exists.

Not a bug, noted: the commit message says the CLI accepted unavailable `--cpuset-mems`. The CLI had no `--cpuset-mems` or `--blkio-weight` flag until 94aded9, so this check was not reachable from the CLI at ae1e044. Swarm `start_task` now also passes through `validate_create`; that is a side effect, not a reported fix.

---

## 94aded9 — Give fdock run/create the options and normalization the API path has

### D-30 CLI `--oom-kill-disable` was parsed and dropped
- Files and functions: `cli::create_opts` now sets `o.oom_kill_disable = Some(a.oom_kill_disable)`; `ops::create_warnings`; `ops::create` sets `spec.oom_kill_disable = opts.oom_kill_disable.map(|_| false)`. The old API code did this inline.
- Old behavior: `fdock create --oom-kill-disable` printed no warning, and `HostConfig.OomKillDisable` was null in inspect. Every CLI-created container showed null, where the API (as used by the docker CLI) stores false.
- New behavior: the warning `Your kernel does not support OomKillDisable. OomKillDisable discarded.` is printed, and the field is false.
- Contract violated: an option was silently ignored, and inspect differed between the CLI and API paths, as the parity test shows.
- Testability: pure for `create_opts` and `create_warnings`. The spec field is set in `ops::create` (fs/system); a pure `finalize_spec` could be extracted.
- Property: CLI/API create parity. For every args a, `create_opts(a)` produces the same CreateOpts/Spec and the same create_warnings as `create_from_api(docker_cli_body(a))`.
  - Generator: boolean flags on/off, memory swappiness -1, 0, 100, 101.

### D-31 CLI did not normalize capability names
- File and function: `cli::effective_caps` (new), used by `create_opts`.
- Old behavior: `--cap-add net_admin --cap-add NET_ADMIN` stored `["net_admin","NET_ADMIN"]`. The docker CLI sends `["CAP_NET_ADMIN"]`.
- New behavior: names are uppercased and get a `CAP_` prefix (except `ALL`), then deduplicated and sorted.
- Contract violated: docker CLI 29 normalization. Inspect differed between the CLI and API paths.
- Testability: pure.
- Property: the output is sorted and duplicate-free, and every element is `ALL` or starts with `CAP_`. effective_caps is idempotent and invariant under input permutation and case.
  - Generator: names with mixed case, already-prefixed names (`cap_kill`, `CAP_kill`), `all`/`ALL`, duplicates, the empty string, non-ASCII.

### D-32 CLI did not print the create warnings the API returns
- Files and functions: `ops::create_warnings` (new), printed by `cli::cmd_run`. It was previously inline in the api `POST /containers/create` route.
- Old behavior: `fdock run --link db alpine` on the default bridge printed no deprecation warning. `docker run` through the API did.
- New behavior: the same warnings are printed as `WARNING: …`.
- Contract violated: CLI/API parity of create warnings. The parity script compares stderr.
- Testability: pure.
- Property: the parity property from D-30, restricted to warnings.
  - Generator: network values "", default, bridge, custom; link lists empty and non-empty.

### D-33 CLI lacked API-supported create options, and clap took the unknown flag as the image name (uncertain: could be classed as a feature)
- File and function: `cli::CreateArgs` gained `--cpuset-mems`, `--blkio-weight(-device)`, `--device-{read,write}-{bps,iops}`, `--device-cgroup-rule`, `--memory-swappiness`, `--annotation` and `--link-local-ip`. New helpers: `parse_weight_device`, `parse_throttle_device`, `validate_device_cgroup_rule`.
- Old behavior: `fdock run --cpuset-mems 0 alpine`. Because of `trailing_var_arg`/`allow_hyphen_values` on the IMAGE positional, `--cpuset-mems` was taken as the image name. The user got a confusing image error, or the command ran wrongly.
- New behavior: the options are parsed as the docker CLI parses them.
- Uncertainty: strictly speaking these are new CLI options. Also, the misparse of unknown flags in general is not fixed.
- Testability: pure (`Cli::try_parse_from` plus `create_opts`, and the pure parse helpers).
- Property: parity (D-30), plus parser oracles. For example, parse_weight_device accepts `/dev/X:w` iff w == 0 or 10 ≤ w ≤ 1000. Boundaries: 9, 10, 1000, 1001, 65535, 65536, a missing `:`, and a path outside `/dev/`.

---

## 9e56adc — Apply every before/since reference in list filters

This is the before/since bug the PR #1 review reported (codex P2 on src/filters.rs at 94aded9). The author confirmed it was fixed in 9e56adc.

### D-34 `before`/`since` kept only the last value, so the result depended on value order
- File and function: src/filters.rs `time_bounds` (new), used by `ContainerFilter::compile_with` and `ImageFilter::compile_with`.
- Old behavior: `f.values(key).last().map(created_of)`. `before=[older,newer]` returned images created between the two references, and reversing the order changed the result.
  - This was a regression introduced by 4eee383. Before that, API images (`image_time_filter`) required every reference, API containers ORed them, and the CLI ANDed them.
- New behavior: every reference is resolved. `before` uses min(times), `since` uses max(times). Tests check both orders.
- Contract violated: the result must not depend on value order, and must stay consistent with the pre-4eee383 image endpoint (all references apply).
- Testability: pure.
- Property: matches is invariant under permutation of filter values. Adding a `before` or `since` value is monotone non-increasing.
  - Generator: 1–4 references with times that are equal, adjacent (±1 ns), and equal to the candidate's created time (strict-inequality boundary). Include one unresolvable reference.

---

## 8b4cb76 — Bound log-history memory with validated file snapshots

### D-35 Follow could replay a log file twice when rotation raced the reopen
- File and function: src/logs.rs `read` follow loop, and the same fix in `read_buffered` (both present at HEAD).
- Old behavior: `if md.ino() != ino { if let Ok(f) = File::open(path) { ino = md.ino(); … } }`. The code recorded the inode from the path stat, not the inode of the file it opened.
  - If a second rotation happened between the stat and the open, the follower opened file C but recorded inode B.
  - On the next poll it saw C ≠ B, reopened C from offset 0, and emitted C's records a second time.
- New behavior: `if let Ok(opened) = f.metadata() { if opened.ino() != ino { ino = opened.ino(); … } }`.
- Contract violated: `logs -f` must emit each record once. This is a race that duplicates data. log-history.md states it as "a limited race fix".
- Testability: fs, but it needs a deterministic hook between the stat and the open. A pure state-machine helper could be extracted cleanly, e.g. `next_follow(cur_ino, stat_ino, opened_ino) -> Switch|Stay`.
- Property: for any interleaving of writer appends/rotations with follower polls, the concatenated follower output equals the sequence of records written after the follow start. No duplicates and no loss.
  - Generator: rotation bursts (0, 1, 2 rotations between polls), max_file ∈ {1, 2, 3}, and records sized at max_size−1, max_size and max_size+1.

### D-36 Single-file rotation (max-file=1) truncated the live inode in place
- File and function: src/logs.rs `LogWriter::rotate` and `replace_log_file` (both new code paths, still present).
- Old behavior: `OpenOptions::new().create(true).write(true).truncate(true).open(&self.path)` on the same inode.
  - A follower at offset P saw no inode change. It kept seeking to P past the new EOF, so the records written after the rotation were lost until the file grew past P. It then resumed in the middle of a record, and that record was dropped as unparsable.
  - A reader in the middle of a replay could have its data erased.
  - If the reopen failed, `self.file = None`, and `write()` returned early from then on, silently dropping all later logs.
- New behavior:
  - A new file is prepared in the same directory with the same mode, uid/gid, ACL and xattrs, then renamed over the old one. Followers switch inodes.
  - If preparation fails, the old writer is kept, so the file may exceed max-size but logs are not lost.
  - The test comment says: "In-place truncation breaks snapshot replay and the inode-based follow protocol."
  - Tests: `single_file_rotation_preserves_attributes_old_readers_and_follow` and `initial_replay_survives_single_file_writer_rotation`.
- Contract violated: `docker logs -f` must not lose records across rotation, and logging must not silently stop.
- Uncertainty: the commit frames this as keeping snapshots valid, but the old follow loss and the stop-on-failure behavior were real bugs in the baseline. When max-file > 1 and the reopen fails, the file=None path is unchanged.
- Testability: fs (tempdir; ACL parts need xattr support).
- Property: same follower-equivalence property as D-35, with max_file=1 and max_size ∈ {1, record_len−1, record_len, record_len+1}.
  - Also: after any rotation, path metadata (mode, uid, gid, xattrs) equals the metadata before it. With an injected failure in replace_log_file, every written record still lands in some file.

Excluded from 8b4cb76:
- Bounded memory (no longer `Vec<String>` of the whole history): a performance change, not a correctness bug.
- The descriptor reservation and fallback to `read_buffered`: a new mechanism.
- `UnexpectedEof` on a truncated snapshot: belongs to the new snapshot design.
- A non-follow read no longer emits records appended during the initial read: a snapshot semantics change, neither path wrong.
- `api.rs` `log_benchmark`: test-only.
- The `xattr` dependency.
- Benchmark scripts.

---

## Defects that log-history.md documents in intermediate (uncommitted) attempts

These were never in a commit. They are listed for completeness, marked INTERMEDIATE.
- I-1 (INTERMEDIATE): the first streaming implementation, combined with in-place single-file truncation, could erase an already validated snapshot inode before replay, giving a short replay reported as success. The committed fix is D-36's replacement plus the UnexpectedEof check in `read`.
- I-2 (INTERMEDIATE): reacting to `EMFILE` only after retaining many descriptors timed out in a 99-rotation, four-reader, soft-limit-32 API check (results/fd-pressure-debug.json). The committed fix is `SnapshotReservation`: reserve up front, capped at min(RLIMIT_NOFILE/4, 1024), with fallback to `read_buffered`.
- I-3 (INTERMEDIATE, uncertain): followers kept their full history reservation. The committed code does `reservation.shrink(2)` ("release follow reservations"); test `follow_releases_history_reservations`.
- Process and measurement defects, not product code:
  - A shared Cargo target reused the wrong binary.
  - tmpfs was mistaken for the ext4 fixture mount.
  - An ACL fixture used an unmapped UID (EINVAL).
  - The missing default TMPDIR in tests was fixed via target/test-tmp.
  - wait4 RSS masked the writer's VmHWM.

repository-efficiency.md documents no committed production bug fixes. Every production candidate was reverted:
- format.rs borrowed lookup
- filters.rs image-label borrow
- swarm.rs task/node load skip
- vmproto.rs frame copy

Only regression tests and benchmark scripts remain. The production `--help` exits 1 when `newuidmap` is absent; this is pre-existing and environmental, and was not fixed.

---

## Excluded hunks (not bug fixes)

- **bd7becf (feature, build or refactor):**
  - The macOS VM: new modules machine.rs, vmguest.rs, vmproto.rs, the `/init` and `__vmagent` dispatch in main.rs, and target_os gating. This is a feature.
  - `RawMode`/`is_tty` moved from term.rs to tty.rs: a refactor with identical code.
  - The call sites in cli.rs, exec.rs and transfer.rs: a refactor.
  - security.rs: `libc::SYS_kexec_file_load` was replaced by a local constant with the same numbers (320 on x86_64, 294 on aarch64). This is a build portability change for cross targets, with no runtime change.
  - build.rs: skip docker-init on non-Linux and pass `RUSTC_LINKER`. A build or cross-compile fix, not a runtime behavior change.
  - Cargo target-specific dependencies.
- **cfd7e10:**
  - `fdock compose` (compose.rs, the `Cmd::Compose` dispatch, `run_attached` made `pub(crate)`): a feature.
  - api.rs `server_state`/`serve_stream`/`connect_in_process`: a refactor. The SIGPIPE/subreaper/reaper setup moved into a `OnceLock`, and `incoming().flatten()` is equivalent to the old `Err(_) => continue`.
- **4eee383:**
  - errdefs.rs `InvalidParameter`, and the `status_of` mapping to 400: infrastructure. Filter errors did not exist before, but it is behaviorally relevant for D-25.
  - Moving prune loops into `ops::prune_containers/images/networks/volumes`, `network_is_custom` and `image_prune_lines`: a refactor. The selection conditions are identical; the report difference is D-20.
  - `registry::search_filtered` signature change: a refactor. Unknown keys are covered in D-06.
  - Prune `until` with several values went from `.first()` to `.last()`. This is a behavior change, but not clearly a bug fix: moby rejects more than one `until`, and neither version does. (uncertain)
- **ae1e044:**
  - `CreateOpts::for_image`, which replaced `cli::create_opts(&CreateArgs{…})` in create_from_api. Equivalent defaults; a refactor.
  - `blkio_weight` `as u16` became `try_from().unwrap_or(MAX)`: same outcome after validation.
  - The log-driver error now uses `{:#}`, so the error chain text may differ. Cosmetic, uncertain.
  - The swarm `start_task` `runtime` field.
  - Swarm tasks are now validated by validate_create: a side effect.
- **94aded9:**
  - The API warning computation moved into `ops::create_warnings`; equivalent for the API.
  - The new CLI flags are a feature where not counted under D-33.
  - The swarm `..Default::default()` change.
- **9e56adc:** none beyond D-34. Tests only otherwise.
- **8b4cb76:** see the list under D-36.
- **a98ddec:** the e2e test only.

## Observations at HEAD (not fixed; outside the scope of this batch)

- `ImageFilter::matches` uses `self.dangling != Some(true) || i.dangling()`, so `dangling=false` does not exclude dangling images. moby lists only non-dangling images in that case.
- `bool_value` accepts `1`/`0` for image `dangling`, where moby accepts only `true`/`false`.
- Unknown long flags placed before IMAGE in `run`/`create` are still taken as the image name, because of `trailing_var_arg` and `allow_hyphen_values`.

## Counts

- Bugs in total: **36** (D-01..D-36). Of these, 4 are marked uncertain: D-21, D-29, D-33, and D-36 in its framing. The count is 32 if those are excluded.
- By commit:

  | Commit | Bugs |
  |---|---|
  | a98ddec | 1 |
  | 4eee383 | 20 |
  | ae1e044 | 8 |
  | 94aded9 | 4 |
  | 9e56adc | 1 |
  | 8b4cb76 | 2 |
  | bd7becf | 0 |
  | cfd7e10 | 0 |

- By testability:

  | Testability | Count | Bugs |
  |---|---|---|
  | pure | 30 | D-01–D-19, D-21–D-26, D-30–D-34 |
  | fs | 5 | D-20, D-28, D-29, D-35, D-36 |
  | system | 1 | D-27, with an extractable pure `frame_error` |

- Intermediate-attempt defects (not counted): 3 (I-1..I-3).
