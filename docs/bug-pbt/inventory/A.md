# Bug-fix inventory: commit 08a175a ("Close Docker compatibility gaps found by differential testing")

Scope: every hunk in build.rs, init/, src/ of `git show 08a175a` (parent = 08a175a^). Tests and scripts were read only for context.
The commit message says every change came from a difference against dockerd 29.10.1 (tests/compat/diff.py). So "contract" here means Docker CLI/Engine API behaviour as observed there.

Classification rule used (applied the same way throughout):
- **Bug**: code or an option that fdock *already accepted* (a CLI flag clap parsed, an API query param or body field that was read or silently dropped, a Dockerfile flag that the generic flag parser accepted, a driver option that was stored) behaved wrongly. This includes wrong JSON shape and wrong error text on existing endpoints.
- **Feature (excluded)**: an endpoint, subcommand or CLI flag that did not exist before (clap rejected it, or it returned 404), plus API-version-gated response fields for versions above the 1.47 that fdock advertised before.
- Where the commit message calls something a "feature" but the rule above makes it a bug, the entry is marked "(uncertain: …)".

Function names are given as they are at HEAD. Filters were moved into `src/filters.rs` at HEAD (`filters_match_container` and `container_matches` no longer exist; `ops::PruneFilter` became `filters::PruneFilter`; name matching is `filters::name_match` → `util::filter_regex_match`).

---

## A. Engine API transport and versioning (src/api.rs, src/cli.rs)

### A-01: Repeated query parameters were collapsed (only the last one kept)
- Commit 08a175a; src/api.rs `Conn::read_request`, `Request::q` (both still present).
- Old: `query: HashMap<String,String>`, so `query.insert(k, v)` overwrote. `GET /images/get?names=a:1&names=a:2` → only `a:2` saved. `POST /build?t=a&t=b` → only `b` tagged. The `names` collector (`req.query.iter().filter(k=="names")`) could never see more than one value.
- New: `query: Vec<(String,String)>` keeps every pair in order. `q()` returns the last one (`.iter().rev().find(...)`); multi-value consumers iterate.
- Contract: Engine API array parameters (`names`, `t`, `changes`) are sent as repeated keys and all values must be honoured.
- Testability: pure in logic. It is embedded in `read_request` over a `UnixStream`, but can be driven with `UnixStream::pair()` (no root). A pure `parse_target(&str) -> (path, Vec<(k,v)>, version)` helper could be cleanly extracted.
- Property: for any list of (k,v) pairs (including duplicate keys, empty values, `=` inside values, percent-encoded keys), parse(encode(pairs)) == pairs (order and multiplicity kept), and `q(k)` == the last v for k. Generator: 0–5 keys, 1–4 repeats each, values containing `&`, `=`, `%`, `+`, and empty strings.

### A-02: API version prefix was parsed loosely and never validated
- Commit 08a175a; src/api.rs `Conn::read_request` (version extraction), `route` (range check); src/cli.rs `version_json` (`MinAPIVersion` changed from "1.24" to "1.40").
- Old: only `/v1.` was stripped, with whatever followed up to the next `/` (`/v1.abc/containers/json` was accepted). `/v2.0/...` was not stripped, so the route did not match and the request got a 404. Any version was served: `/v1.12/...` and `/v1.99/...` were both accepted. `MinAPIVersion` was reported as 1.24.
- New: `/v<major>.<minor>` is parsed only when both parts are u32. Versions below 1.40 → 400 "client version X is too old. Minimum supported API version is 1.40…"; above API_VERSION → 400 "client version X is too new…". MinAPIVersion is "1.40".
- Contract: dockerd rejects out-of-range API versions with 400 and reports a MinAPIVersion that it actually enforces.
- Testability: pure for parsing (same helper as A-01). The range check is a pure comparison on tuples.
- Property: for any `(maj,min)`, the request is accepted iff (1,40) <= (maj,min) <= API_VERSION. Malformed prefixes (`/v1.`, `/v1.x`, `/v.1`, `/version`) are not treated as versions. Boundary cases: 1.39, 1.40, 1.57, 1.58, 2.0, 0.99, large u32 values, and leading zeros like `1.040`.

### A-03: Experimental was always reported as enabled
- Commit 08a175a; src/api.rs `Conn::send` (`Docker-Experimental` header); src/cli.rs `version_json` (`Experimental`, `Components[].Details.Experimental`), `info_json` (`ExperimentalBuild`). New global `cli::EXPERIMENTAL`, set by `system service --experimental`.
- Old: header `Docker-Experimental: true`, version `"Experimental": true`, and info `"ExperimentalBuild": true`, for every daemon.
- New: all three follow `experimental()`. The `Experimental` key in version is present only when it is true.
- Contract: Docker reports experimental only when the daemon runs with `--experimental`.
- Testability: pure (`version_json` reads `/proc/sys/kernel/osrelease`, which is fine without root; toggle the atomic).
- Property: for each flag value b, header value == b, `version_json().Experimental` is present iff b, and `info.ExperimentalBuild == b`.

### A-04: HEAD requests that failed got a JSON body
- Commit 08a175a; src/api.rs `handle_conn` (error branch).
- Old: `conn.error(code, &msg)` wrote a body even for `HEAD`, for example `HEAD /containers/nope/archive`. Clients do not read a HEAD body, so the stray bytes were taken as the start of the next response (desync on keep-alive).
- New: for `HEAD` it sends `conn.send(code, "", b"", &[])`, with no body.
- Contract: HTTP/1.1 (RFC 9110 §9.3.2) forbids a body in a HEAD response.
- Testability: fs. `handle_conn` over `UnixStream::pair()`. Error routes such as `find_container` read the store, so a temp `util::root()` is needed.
- Property: for every route and every outcome, a HEAD response has zero body bytes on the wire. Generator: HEAD on existing and missing resources, plus paths that lead to 4xx and 5xx errors.

### A-05: Connections were closed without announcing `Connection: close`
- Commit 08a175a; src/api.rs `Conn::start_stream` (adds `Connection: close`), `image_save` (header added), `route` arms for `containers/{id}/stats` (now keep-alive when `stream=false`) and `GET|HEAD containers/{id}/archive` (no longer returns `Next::Close`).
- Old: these handlers returned `Next::Close` and the server dropped the socket, but the response headers did not say so. Clients that pool connections (docker CLI, compose) reused the socket and got EPIPE ("broken pipe"), as the commit message says.
- New: every response that ends in a close carries `Connection: close`. Responses with a Content-Length (non-streaming stats, archive) keep the connection alive.
- Contract: HTTP/1.1 persistent connections. A server that closes after a response must send `Connection: close` (RFC 9112 §9.6).
- Testability: pure for header emission (`Conn::start_stream` over `UnixStream::pair()`). The keep-alive behaviour of each route is fs/system (stats and archive need a container).
- Property: for any route, if the handler returns `Next::Close`, the response headers contain `Connection: close`. Equivalently, a client that issues a second request on the same socket after a response without that header always gets a response.

### A-25: 404 body text differed from Docker
- Commit 08a175a; src/api.rs `route` (default arm), `image_routes` (default arm), `swarm_route` (default arm).
- Old: `"page not found: {METHOD} {path}"`. New: `"page not found"`.
- Contract: dockerd's 404 message for unknown routes is exactly "page not found".
- Testability: pure (via `UnixStream::pair()`, request to an unknown path, no store access).
- Property: for any unknown method/path, the body `.message` == "page not found".

---

## B. Prune and list filters (data safety)

### A-06: Prune endpoints ignored `filters` and deleted objects that should have been kept
- Commit 08a175a; src/api.rs `route` arms `POST containers/prune`, `POST images/prune`, `POST networks/prune`, `POST volumes/prune`; new `ops::PruneFilter` (at HEAD `filters::PruneFilter::{matches, labels_match}`, and `ops::prune_containers/prune_images/prune_networks/prune_volumes`). The CLI side (src/cli.rs `prune_containers`, `prune_images`, NetworkCmd/VolumeCmd/SystemCmd prune) got a new `--filter` flag. That flag did not exist before (clap rejected it), so on the CLI it is a feature; see the excluded list.
- Old: `filters` (label, label!, until) was never read on the container, image and network prune endpoints. `POST /containers/prune?filters={"label":["keep=no"]}` removed every stopped container. Volume prune read neither `label` nor `all=true`: it removed all unused anonymous volumes whatever the label, and `all=true` (docker CLI `volume prune -a`) did not include named volumes.
- New: candidates must also satisfy `pf.matches(labels, created)` (labels: all `label` match, no `label!` match; `until`: created < until). Volume prune uses `(anonymous || all) && labels_match`.
- Contract: the prune API deletes only objects that match the given filters (commit message: "deleted objects the filter should have kept").
- Testability: pure for the predicate (`filters::PruneFilter` at HEAD, on a `BTreeMap` of labels and an i128 timestamp). Endpoint wiring is system.
- Property: for any label map L, created time t and filter set F, prune deletes x ⇒ `matches(F, L, t)`, and adding a non-matching `label=` filter never enlarges the deleted set (monotonicity: more filters → subset). Generator: label keys and values including empty values, `k=` vs `k`, `label!` combined with `label`, `until` exactly equal to created (boundary: strict `<`), and RFC3339, unix-seconds and duration forms of `until`.

### A-07: `name` filters used substring matching instead of a regular expression
- Commit 08a175a; src/api.rs `filters_match_container` (removed at HEAD → `filters::ContainerFilter::matches`/`name_match`), the `GET networks` filter; src/cli.rs `container_matches` (removed at HEAD), `cmd_network` ls, `cmd_volume` ls. New `util::filter_regex_match`.
- Old: `c.name.contains(v.trim_start_matches('/'))`, `n.name.contains(v)`, `v.name.contains(val)`. So `name=^pids$` matched nothing (a literal `^`), and `name=pids` matched "pidsrc".
- New: `regex::Regex::new(pattern).is_match(name)`. For containers it is also tried against `/name`.
- Contract: Docker's `name` filter is a Go regexp match against the name (for containers, with a leading `/`).
- Testability: pure (`util::filter_regex_match`, `filters::name_match`).
- Property: for any name n and regex r, filter(r) contains n ⇔ Regex(r) matches n or "/"+n. Specific checks: `^n$` keeps exactly n, and an invalid regex never matches (it does not panic). Generator: names from `[a-zA-Z0-9][a-zA-Z0-9_.-]*`, patterns that are anchored, unanchored, invalid (`(`), or contain `.`.

### A-08: `GET /volumes` ignored `filters` entirely
- Commit 08a175a; src/api.rs `route` arm `("GET", ["volumes"])` (at HEAD `filters::VolumeFilter::matches`).
- Old: `ops::list_volumes().iter().map(inspect::volume)`, with no filtering. `docker volume ls -f dangling=true` through the API listed every volume.
- New: name (regex), driver, dangling and label (`k` or `k=v`) are applied.
- Contract: Engine API `GET /volumes` honours `filters`.
- Testability: pure (`filters::VolumeFilter::matches(v, in_use)` at HEAD).
- Property: the result equals the subset of volumes that satisfy every filter key (AND across keys, OR within a key). Generator: volumes with random labels and in-use flags, and filter maps with 0–3 keys.

### A-23: Image list with a `reference` filter returned all tags of the matched images
- Commit 08a175a; src/api.rs `route` arm `GET images/json`, new `ref_match` (at HEAD `filters::ImageFilter::reference_match`).
- Old: an image matched on any tag, then its full `RepoTags`/`RepoDigests` were returned. With `reference=alpine:3*`, an image tagged `alpine:3.20` and `myalpine:x` showed both tags.
- New: when reference filters are present, `RepoTags` and `RepoDigests` are narrowed to the entries that match.
- Contract: dockerd's image list narrows RepoTags/RepoDigests to the references that match the filter.
- Testability: pure (`ref_match`/`reference_match` plus `image_summary` on an `Image` value).
- Property: with reference filters R, every returned tag matches some r ∈ R, and every tag of the image that matches some r is returned. Generator: tags with and without a registry, digests, glob patterns `*`, `?`, `[..]`, and a pattern without a tag (implicitly `:*`).

---

## C. Container endpoints and JSON shape

### A-09: `size=1` on container list was ignored, and system df containers lacked SizeRw/SizeRootFs
- Commit 08a175a; src/api.rs `route` arms `GET containers/json` and `GET system/df`.
- Old: `containers/json?size=1` returned no `SizeRw`/`SizeRootFs`. df containers had none either.
- New: `inspect::add_size` is applied when `size` is true, and always for df.
- Contract: Engine API container list with `size=true` includes SizeRw/SizeRootFs.
- Testability: fs (needs the container upper dir; `add_size` reads the image store).
- Property: `size=1` ⇒ every item has integer SizeRw <= SizeRootFs. `size=0` ⇒ neither key is present.

### A-10: `system df` reported constant or placeholder numbers
- Commit 08a175a; src/api.rs `GET system/df` with new `df_images` (+ `df_usage`, version-gated, which is a feature); src/cli.rs `cmd_system` `SystemCmd::Df`.
- Old (API): `"LayersSize": 0`, images with `SharedSize: -1` and `Containers: -1`, `"BuildCache": []`. Old (CLI): the image total summed the `*.size` files in layers_root, active images were counted by `used.contains(&i.id)`, and Images and Local Volumes RECLAIMABLE were hard-coded `"0B"`.
- New: LayersSize is the sum of unique diff_id layer sizes. Per image, SharedSize is the sum of layers used by more than one image, and Containers is a real count (including variant and display-id matches). BuildCache comes from `build::cache_records()`. CLI reclaimable = Σ(size − shared) over images with 0 containers, and Σ unused volume sizes.
- Contract: dockerd df reports real layer, shared and usage numbers (the e2e asserts LayersSize > 0, SharedSize >= 0, Containers >= 0).
- Testability: fs (`df_images` reads the image and container stores). The arithmetic could be extracted as a pure function over (images with diff_ids, layer sizes, container→image ids).
- Property: LayersSize == Σ size(unique layers); for each image, 0 <= SharedSize <= Size; Σ_images Containers >= number of containers whose image is listed; reclaimable <= total. Generator: images that share 0..n layers, duplicate diff_ids inside one image (the BTreeSet dedup), and containers that reference ids by variant.

### A-11: `POST /build/prune` always reported `CachesDeleted: []`
- Commit 08a175a; src/api.rs `POST build/prune`; new `build::cache_records`.
- Old: the cache was wiped but the response listed nothing. New: the IDs of the records collected before deletion are listed.
- Contract: the API reports the deleted cache record IDs.
- Testability: fs (cache dir under a temp root).
- Property: CachesDeleted == the IDs of the cache records that existed before the call; after the call, cache_records() is empty.

### A-12: Container create never returned the legacy-links warning
- Commit 08a175a; src/api.rs `POST containers/create` (at HEAD `create_from_api` returns the warnings).
- Old: `"Warnings": []` always. New: when `HostConfig.Links` is non-empty and NetworkMode is ""/"default"/"bridge", the response includes "Links on the default bridge network are deprecated…".
- Contract: dockerd 29 returns this warning for links on the default bridge.
- Testability: pure (the predicate depends only on the body JSON and can be extracted).
- Property: the warning is present ⇔ (Links non-empty ∧ NetworkMode ∈ {"", default, bridge}).

### A-13: Container create accepted invalid HostConfig/Config values
- Commit 08a175a; src/api.rs `create_from_api`. There are four distinct missing validations:
  - (a) relative `WorkingDir`. Old: accepted. New: 400 "the working directory 'x' is invalid, it needs to be an absolute path".
  - (b) unknown `HostConfig.Runtime`. Old: ignored. New: 400 "unknown or invalid runtime name: X" unless it is ""/runc/io.containerd.runc.v2/fdock.
  - (c) PortBindings or PublishAllPorts with `NetworkMode=container:*`. Old: accepted. New: 400 "conflicting options: port publishing and the container type network mode".
  - (d) unknown `RestartPolicy.Name`. Old: stored verbatim. New: 400 "invalid restart policy: unknown policy …".
- Contract: dockerd validates these at create time with 400 and these messages.
- Testability: system as written (`create_from_api` creates the container). A pure `validate_create(body) -> Result<()>` can be cleanly extracted because all four checks read only the body.
- Property: for any body, create succeeds ⇒ WorkingDir is empty or absolute, Runtime is in the allowed set, ¬(publishes ∧ container-netmode), and the restart name is in {no, always, unless-stopped, on-failure}. Boundaries: `WorkingDir="."`, `"/"`, an empty runtime string, `PublishAllPorts=true` with empty PortBindings, `NetworkMode="container:"`.

### A-14: Container create ignored the `Config.Volumes` map (anonymous volumes)
- Commit 08a175a; src/api.rs `create_from_api`.
- Old: only `HostConfig.Binds` became volumes, so `{"Volumes":{"/data":{}}}` created no anonymous volume. New: each key of `Volumes` that is not already a bind destination is added as an anonymous volume spec.
- Contract: the Engine API `Config.Volumes` declares anonymous volumes (used by compose and the docker CLI for `-v /path`).
- Testability: system in situ. The merge of `Binds` + `Volumes` keys is a pure extractable function.
- Property: the set of destinations == dst(Binds) ∪ keys(Volumes), with no duplicate destination. Generator: Binds with `src:dst[:opts]` forms, and Volumes keys that overlap or do not.

### A-15: `GET /containers/{id}/top` on a stopped container returned an empty list
- Commit 08a175a; src/api.rs `route` arm `GET containers/{id}/top`.
- Old: 200 with `Processes: []`. New: error "container <id> is not running".
- Contract: dockerd returns 409 "container … is not running" for top on a stopped container.
- Testability: system (container state; the cgroup is consulted otherwise). The check is trivial.
- Property: top succeeds ⇒ the container is running.

### A-16: `top` ps arguments were ignored
- Commit 08a175a; src/api.rs `route` arm `top` + new `top_ps`. The CLI `Top { ps_args }` already existed and was passed through as the API param. (uncertain: the commit message lists "top ps_args" under features, but the CLI accepted it and the API silently ignored it.)
- Old: a fixed `UID PID PPID C STIME TTY TIME CMD` table, whatever `ps_args` was (for example `-o pid,comm`). New: runs `ps <args> -q <pids>`, parses the header, keeps only the container's PIDs, and errors if there is no PID column.
- Contract: dockerd runs `ps` with ps_args and returns its columns.
- Testability: system (runs `ps` on real PIDs). The parsing loop in `top_ps` (splitting into `titles.len()` fields with the last field taking the rest of the line, and filtering by the PID column) is cleanly extractable as `parse_ps(text, pids)`.
- Property: for any ps-like output, each row has exactly `titles.len()` fields, the last field keeps its internal spaces, and only rows whose PID ∈ pids are kept. Generator: CMD values with spaces, empty lines, a PID column at varying positions, a header without a PID column (error).

### A-17: PUT archive to a non-existent destination gave the wrong error and status
- Commit 08a175a; src/api.rs `route` arm `PUT containers/{id}/archive`.
- Old: "extraction point is not a directory" (status from text matching, not 404). New: 404 "Could not find the file <path> in container <name>".
- Contract: dockerd returns 404 with this message.
- Testability: system (`with_rootfs` mounts the overlay for a stopped container or uses /proc/pid/root).
- Property: dest missing ⇒ 404; dest is a file ⇒ 400/500 "not a directory"; dest is a dir ⇒ 200.

### A-18: Archive GET/HEAD followed a symlink in the last path component, and its error lacked the container name
- Commit 08a175a; src/api.rs `archive_get`.
- Old: `secure_join(root, p)` resolves symlinks in every component, including the last (src/mounts.rs `secure_join` uses `read_link` on each component). So `docker cp c:/link .` stat'ed and archived the link *target* instead of the link, and the stat header reported the target. The not-found message was "Could not find the file X in container" (no name).
- New: only the parent is securely joined and the basename is appended unresolved, so `symlink_metadata` sees the link. The message includes the container name.
- Contract: `docker cp` copies a symlink as a symlink when it is the last component (and `X-Docker-Container-Path-Stat` describes the link).
- Testability: fs (`secure_join` over a temp dir containing symlinks). The path computation is cleanly extractable as `archive_target(root, p)`.
- Property: for any rootfs tree and path p whose last component is a symlink, the stat's `linkTarget` is non-empty and the mode has the symlink bit. For any p, the result stays inside root. Generator: absolute and relative symlinks, `..` segments, trailing `/`, `p="/"`, chains of links.

### A-19: Exec on a paused container was allowed at create (API), and the error named the ID instead of the name
- Commit 08a175a; src/api.rs `POST containers/{id}/exec` (new paused check); src/exec.rs `spawn` (message uses `c.name`).
- Old: `POST /containers/x/exec` succeeded on a paused container, and the failure surfaced later at start. The message was "Container <64-hex id> is paused…".
- New: create is rejected with "Container <name> is paused, unpause the container before exec".
- Contract: dockerd rejects exec creation on a paused container with this message (per the diff test).
- Testability: system (needs a paused container). The check itself is trivial.
- Property: for a paused container, exec create fails, and the message contains the container name.

### A-20: Exec inspect emitted `ProcessConfig.user` when no user was set
- Commit 08a175a; src/api.rs `GET exec/{id}/json`.
- Old: `"user": null` (or `""`) was always present. New: the key is present only for a non-empty user.
- Contract: dockerd uses omitempty for `ProcessConfig.user`.
- Testability: pure (JSON shaping; extractable `exec_json(&ExecRecord)`).
- Property: the `user` key is present ⇔ opts.user is Some(non-empty).

### A-21: Exec start failed with an HTTP error instead of streaming the error and recording the exit code
- Commit 08a175a; src/api.rs `exec_start`.
- Old: when `exec::spawn` failed with exit code 126/127 (binary not found, not executable), the client got an HTTP error before the upgrade, and the exec record stayed `Running`/`ExitCode: null`. `docker exec c nosuchcmd` therefore printed a daemon error and exited 1 (not 127), and `exec inspect` showed no exit code.
- New: for attached execs with a non-125 code, the exec record is set to `running=false, exit_code=code`, the connection is upgraded, and the message is written into the (multiplexed or raw) stream.
- Contract: dockerd upgrades, writes the OCI error into the stream, and the exec's ExitCode is 126/127.
- Testability: system.
- Property: for any exec whose spawn fails with code c ≠ 125, the exec inspect ExitCode == c and Running == false, and the response status is 101.

### A-22: OCI exec failure message had a trailing ": unknown"
- Commit 08a175a; src/exec.rs `spawn`.
- Old: "OCI runtime exec failed: exec failed: unable to start container process: <text>: unknown". New: the suffix is dropped.
- Contract: Docker 29's message has no ": unknown".
- Testability: system as written (the message is formatted only on a failed exec). It is a trivial string.
- Property: the message ends with the underlying error text.

### A-26: Fields removed in API ≤1.47 were still emitted
- Commit 08a175a; src/api.rs `image_summary` (`VirtualSize` removed); src/inspect.rs `image` (`VirtualSize` removed) and `container` (`NetworkSettings.HairpinMode`, `LinkLocalIPv6Address`, `LinkLocalIPv6PrefixLen`, `SecondaryIPAddresses`, `SecondaryIPv6Addresses` removed); `info_json` (top-level `Arch` removed).
- Old: these keys were present while fdock advertised API 1.47. Docker removed them in API 1.44.
- Contract: an API ≥1.44 response must not include fields that were removed in 1.44.
- Testability: pure (`image_summary(&Image)`, `inspect::container(&Container)`; the store lookup fails soft). (uncertain: `inspect::container` reads some paths under `util::root()`, but tolerates them being absent.)
- Property: for any object and any requested version v, the response key set == Docker's schema key set for v. Specifically, no key from the removed-in-1.44 list appears for v ≥ 1.44.

### A-27: Container inspect emitted null or empty values for omitempty fields
- Commit 08a175a; src/inspect.rs `container`.
- Old: `Config.ExposedPorts: null`, `Config.StopSignal: null`, `Config.StopTimeout: null`, `Config.OnBuild: null`, `HostConfig.Init: false`, `HostConfig.Sysctls: {}`, `HostConfig.Tmpfs: {}` were always present.
- New: each is present only when it is set or non-empty (`Init` only when true; `OnBuild` was removed from the container Config).
- Contract: Docker's container JSON uses `omitempty` on these fields, and templates like `{{.Config.StopSignal}}` give "<no value>" vs a value accordingly.
- Testability: pure.
- Property: for any ContainerSpec, key present ⇔ the field is non-default. Generator: specs with each field empty, default or set, and Sysctls/Tmpfs maps with 0 or more entries.

### A-28: Container inspect HostConfig was missing keys that Docker always emits
- Commit 08a175a; src/inspect.rs `container`.
- Old: there was no `OomKillDisable`, `BlkioWeightDevice`, `BlkioDevice{Read,Write}{Bps,IOps}`, `ConsoleSize`, `CpuCount`, `CpuPercent`, `CpuRealtime{Period,Runtime}`, `DeviceCgroupRules`, `DeviceRequests`, `IOMaximum{Bandwidth,IOps}` or `MemorySwappiness`. So `inspect -f '{{.HostConfig.CpuCount}}'` printed "<no value>", which differs from Docker's `0`. With the new strict templates (A-36) it is an error.
- New: these keys are emitted with Docker's zero values.
- Contract: dockerd always serialises these HostConfig keys (no omitempty).
- Testability: pure.
- Property: the key set of HostConfig ⊇ Docker's always-present HostConfig key set, for any spec.

### A-29: Image inspect `Config` lacked Docker's default keys
- Commit 08a175a; src/inspect.rs `image` (new `image_config`), plus `typed_view` for templates.
- Old: `serde_json::to_value(&cfg.config)` gave only the keys that the stored OCI config had. So `Hostname`, `Domainname`, `AttachStdin`, `Tty`, `OnBuild`, `Image` and others were missing, and `{{.Config.Tty}}` printed "<no value>".
- New: the defaults are filled in (`""`, `false`, `null`) and the actual fields overlaid. For API < 1.50 this is the full shape. (For ≥1.50 the OCI-only shape is version-gated, a feature.) `typed_view` adds null OCI keys so that strict templates do not error on typed-nil fields.
- Contract: dockerd image inspect (API < 1.50) emits the full container-config shape.
- Testability: pure (`image_config`, `typed_view`).
- Property: for any ImageConfig (with any subset of fields set), the Config key set ⊇ the default key set, and set fields keep their values.

### A-30: Storage driver reported as overlay2 with host paths (uncertain)
- Commit 08a175a; src/inspect.rs `container` (`Driver`, `GraphDriver`), `image` (`GraphDriver`); src/cli.rs `info_json` (`Driver`, `DriverStatus`), `cmd_info` ("Storage Driver").
- Old: `"Driver": "overlay2"`, GraphDriver.Data with LowerDir/UpperDir/MergedDir/WorkDir, info "Backing Filesystem native". New: `overlayfs`, `GraphDriver.Data: null`, info `driver-type io.containerd.snapshotter.v1`.
- Contract: matches Docker 29 with the containerd image store (the reference daemon).
- (uncertain: Docker with the classic graph driver does report overlay2. This aligns fdock with one reference configuration rather than fixing a universal contract violation.)
- Testability: pure.
- Property: the Driver strings in container inspect, image inspect and info are equal to each other (internal consistency), and GraphDriver.Data is null.

### A-31: Endpoint `Aliases` included the short container ID, and `DNSNames` omitted user aliases
- Commit 08a175a; src/inspect.rs `endpoint_json`.
- Old: on user-defined networks, `Aliases` = user aliases + `id[..12]`, and `DNSNames` = [name, id12]. An empty alias list rendered as `[<id12>]`.
- New: `Aliases` = user aliases only (null when empty). `DNSNames` = [name, aliases…, id12].
- Contract: since API 1.45, Docker no longer puts the short ID in Aliases, and DNSNames lists the name, aliases and short ID.
- Testability: pure (Container, Network and NetAttach values).
- Property: for user-defined n, DNSNames == [name] ++ aliases ++ [id12] and Aliases == aliases (null iff empty). For non-user-defined n, both are null.

### A-32: Network inspect showed `bridge.name` on every bridge network, and `IPAM.Options` was null
- Commit 08a175a; src/inspect.rs `network`.
- Old: `if n.driver == "bridge" { options["com.docker.network.bridge.name"] = n.bridge }`. Every user bridge network showed `fdk-<id>`, which overwrote a user-supplied value in the displayed Options. `IPAM.Options: null`.
- New: the option is injected only for the default network (user-supplied options are shown as stored), and `IPAM.Options: {}`.
- Contract: Docker shows `bridge.name` in Options only when it was set (or for the default bridge), and IPAM.Options is `{}`.
- Testability: fs (`inspect::network` lists containers from the store to fill `Containers`). The Options shaping could be extracted as pure.
- Property: for user networks, inspect Options == the options given at create time (round-trip).

### A-33: Volume inspect emitted `Labels: {}` instead of `null`
- Commit 08a175a; src/inspect.rs `volume`.
- Old: an empty map. New: `null` when empty.
- Contract: dockerd volume JSON gives `null` for no labels.
- Testability: pure.
- Property: Labels is null ⇔ labels is empty; otherwise it equals the map.

### A-34: `info` key set differed from Docker (uncertain)
- Commit 08a175a; src/cli.rs `info_json`.
- Old: missing `CDISpecDirs`, `Containerd`, `GenericResources`, `HttpProxy`, `HttpsProxy`, `NoProxy`, `ContainerdCommit`, `RuncCommit`, `InitCommit`, and an extra `Arch` (see A-26). New: these keys are added. (`Expected` subkeys, `FirewallBackend` and `BridgeNf*` are version-gated: feature.)
- Contract: Docker's /info always has these keys.
- (uncertain: some keys may be omitempty in some Docker versions; the classification relies on the diff test.)
- Testability: fs (reads the container and image stores and /proc).
- Property: the info key set ⊇ Docker's required key set for the requested version.

---

## D. Error messages on existing paths (wrong text relative to Docker)

### A-35: Invalid restart policy message
- Commit 08a175a; src/cli.rs `create_opts`; src/ops.rs `update`; src/api.rs `create_from_api` (see A-13d).
- Old: "invalid restart policy <name[:max]>". New: "invalid restart policy: unknown policy '<name>'; use one of 'no', 'always', 'on-failure', or 'unless-stopped'".
- Contract: Docker's error text.
- Testability: pure (`create_opts(&CreateArgs)`).
- Property: for any policy string with an unknown name part, the message names exactly the name part (without `:max`).

### A-36: `inspect --format` silently printed `<no value>` for missing keys (uncertain: the commit message lists "inspect templates failing on missing keys" among features)
- Commit 08a175a; src/format.rs (`Template::missing_key_error`, `lookup_checked`, `at_span`, `render`, `parse` offsets); src/cli.rs `print_inspect` (+ `Reported`, `main`).
- Old: `{{.State.Nope}}` rendered "<no value>" and exited 0. A parse error was reported without the "template parsing error:" prefix.
- New: for inspect, rendering uses Go's `missingkey=error` semantics, giving `template: :1:10: executing "" at <.State.Nope>: map has no entry for key "Nope"`, printed after "template parsing error: ". Every item is still attempted and the exit status is non-zero. Parse errors are wrapped as client errors.
- Contract: docker inspect uses `missingkey=error` with Go's error format, including line:col.
- Testability: pure (`format::Template`).
- Property: for any JSON v and dotted path p, a strict render of `{{.p}}` fails ⇔ some prefix of p resolves to an object lacking the next key. The reported column == the byte offset of the missing key's token within its line (+1 convention). Generator: nested objects, paths that hit arrays or null (no error under the current implementation: `_ => Value::Null`), `{{- ` trim markers (offset shift), multi-line templates, `$var.path`, `if`/`with`/`range` actions.

### A-37: Rename conflict message
- Commit 08a175a; src/ops.rs `rename`.
- Old: `Conflict. The container name "/x" is already in use`. New: `Error when allocating new name: Conflict. The container name "/x" is already in use by container "<id>". You have to remove (or rename)…`.
- Contract: Docker's message.
- Testability: fs (container store in a temp root).
- Property: the message contains the holder container's ID.

### A-38: Kill with an invalid signal message
- Commit 08a175a; src/ops.rs `kill`.
- Old: the raw `signal_number` error. New: "cannot kill container: <name>: invalid signal: <sig>".
- Contract: Docker's message.
- Testability: system (requires a running container before parsing). The fix is in the message wrapping. `signal_number` itself is pure.
- Property: for any string s that `signal_number` rejects, the error is exactly that format.

### A-39: Removing a running container: message had an extra `/`
- Commit 08a175a; src/ops.rs `remove`.
- Old: `cannot remove container "/name": container is running…`. New: `"name"`.
- Contract: Docker 29 text.
- Testability: system (needs a running container).
- Property: the message contains `"<name>"` without a leading slash.

### A-40: Invalid container name message
- Commit 08a175a; src/container.rs `validate_name`.
- Old: "Invalid container name (x), only [a-zA-Z0-9][a-zA-Z0-9_.-] are allowed". New: "invalid container name (x): only …".
- Contract: Docker 29 text.
- Testability: pure.
- Property: for any name not matching `^/?[a-zA-Z0-9][a-zA-Z0-9_.-]+$` (per the function's own rule), the error has the new prefix. For matching names, Ok.

### A-41: Container start failures with 126/127 lacked the OCI runtime prefix
- Commit 08a175a; src/runtime.rs new `start_error`, used in `launch`; src/cli.rs `run_attached`; src/ops.rs `start_full`.
- Old: just "<text>" (for example `exec: "nosuch": executable file not found in $PATH`). New: "failed to create task for container: failed to create shim task: OCI runtime create failed: runc create failed: unable to start container process: error during container init: <text>". The ExitCodeHint is kept.
- Contract: Docker's message for an entrypoint that cannot be executed.
- Testability: pure (`runtime::start_error`).
- Property: start_error(c, t) carries exit code c. For c ∈ {126, 127} and t not already prefixed, the message ends with t and starts with the prefix. Otherwise the message == t. Boundary: t that already starts with "failed to create task" (no double prefix), c = 125, c = 128.

### A-42: Port-binding failure message
- Commit 08a175a; src/shim.rs `supervise`.
- Old: "driver failed programming external connectivity on endpoint <name>: <err:#>". New: "failed to set up container networking: driver failed programming external connectivity on endpoint <name> (<endpoint id>): <err>".
- Contract: Docker 29 text.
- Testability: system.
- Property: the message contains the endpoint id == `random_id_stable(c.id, network)` (consistent with inspect EndpointID).

### A-43: Network removal with active endpoints message
- Commit 08a175a; src/network.rs `remove_network`.
- Old: "…network X id <id> has active endpoints". New: "…network X has active endpoints (name:"<c>" id:"<id12>")".
- Contract: Docker 29 text.
- Testability: system (running container on the network).
- Property: the message names an attached running container.

---

## E. Runtime / process / storage correctness

### A-44: Numeric `--user` with no passwd entry got gid = uid instead of 0
- Commit 08a175a; src/security.rs `resolve_user`.
- Old: `(None, Ok(n)) => (n, n, "/", "")`, so `--user 1234` ran with gid 1234. New: gid 0.
- Contract: Docker (runc user lookup) defaults the primary gid to 0 when the uid is not in /etc/passwd.
- Testability: system as written (reads `/etc/passwd` and `/etc/group` by absolute path inside the container mount ns). A pure `resolve_user_from(passwd_lines, group_lines, spec, group_add)` can be cleanly extracted, because `parse_db` is the only I/O.
- Property: for any spec "N" (numeric, no passwd entry) → gid 0. For "N:G" → gid G. For a name in passwd → that entry's gid. Generator: random passwd/group DBs, uids present or absent, `u:g` forms, empty user part, names that are numeric strings.

### A-45: Env merge order differed from Docker
- Commit 08a175a; src/ops.rs `merge_env`.
- Old: image env order kept, with overrides replaced in place or appended: base `[PATH=…, A=1]` + `[B=2, A=3]` → `[PATH=…, A=3, B=2]`. New: overrides first (deduplicated by key, later wins in place), then base entries whose key is not overridden: `[B=2, A=3, PATH=…]`.
- Contract: dockerd's `merge(userConf, imageConf)` produces user Env followed by the image Env entries not present in user Env (visible in `inspect .Config.Env` and `env` order).
- Note: new behaviour also collapses duplicate keys inside the overrides. Docker keeps user duplicates verbatim. (uncertain whether that matters for any observed case.)
- Testability: pure.
- Property: result == dedup_keep_last_in_place(resolved overrides) ++ [b ∈ base | key(b) ∉ keys(overrides)]. Keys are unique in the result. A `KEY` without `=` takes its value from the process env or is dropped. Generator: overlapping key sets, `=` inside values, empty values `K=`, bare `K`.

### A-46: `volume rm -f` of a missing volume failed
- Commit 08a175a; src/ops.rs `remove_volume`.
- Old: "get X: no such volume" even with force. New: `Ok(())` when force is set.
- Contract: `docker volume rm -f` ignores missing volumes.
- Testability: fs (temp volumes root; `list_volumes` also consults managed plugins, so an empty plugin list is needed).
- Property: remove_volume(name, true) never errors for a name absent from list_volumes().

### A-47: `wait` could report 137 for a container that had just exited normally
- Commit 08a175a; src/container.rs `Container::load` (reconcile; at HEAD in `load_in`); new `util::process_live`.
- Old: if status was running/restarting and the init PID was gone, load set status exited and exit_code 137 with finished_at = now, before the shim (monitor) recorded the real code. `docker wait` racing the exit saw 137 (the e2e loops 60× expecting 42).
- New: the reconcile is skipped while `state.monitor_pid` is a live, non-zombie process.
- Contract: wait/inspect must report the process's actual exit code (commit message).
- Testability: system as written (checks /proc). The predicate `should_reconcile(status, is_alive, monitor_live)` is a pure extraction. `process_live` parses /proc/pid/stat (pure on a string after extraction).
- Property: for any interleaving of {process exits, shim records code, load()}, the final exit_code == the process's code whenever the shim is alive. Reconcile happens ⇔ status ∈ {running, restarting} ∧ ¬alive ∧ ¬monitor_live. Also, `process_live` treats state 'Z' after the last ')' as dead, including for comm values containing ')' or spaces.

### A-48: `--pid container:<x>` did not join the target's PID namespace
- Commit 08a175a; src/runtime.rs `launch`.
- Old: any pid_mode other than "host" → `CLONE_NEWPID` (a fresh namespace), so `ps` inside showed only its own processes. New: for `container:<x>`, open `/proc/<pid>/ns/pid` of the running target and `setns(CLONE_NEWPID)` before forking init. A non-running target → "cannot join PID of a non running container".
- Contract: Docker `--pid container:<name>` shares the PID namespace.
- Testability: system.
- Property: for a container B with `--pid container:A`, the set of PIDs visible in B ⊇ A's processes, and /proc/self/ns/pid inode equality holds.

### A-49: Repeated layer diff_ids produced overlay lowerdir duplicates (ELOOP)
- Commit 08a175a; new `image::Image::overlay_lowers`, used in src/runtime.rs `launch` and `restore` and src/transfer.rs `with_rootfs`.
- Old: lowers = diff_ids reversed, e.g. `[e, x, e]` for two identical empty RUN layers. Overlay mount fails with ELOOP when one lower dir is listed twice.
- New: reversed with first-seen dedup (keeps the topmost occurrence).
- Contract: images whose layers repeat (legal in OCI) must run (commit message: "repeated empty layers made overlay mounts fail with ELOOP").
- Testability: pure (`Image::overlay_lowers` on an `Image` value).
- Property: output has no duplicates, as a set == {d.trim("sha256:")}, the order is a subsequence of reverse(diff_ids), and each element sits at its first occurrence in the reversed list. Generator: diff_id lists with repeats at various positions, all identical, empty list, ids with and without the `sha256:` prefix (note: `sha256:abc` and `abc` dedupe together).

### A-50: Files injected at start (hosts, resolv.conf, hostname, docker-init) were treated as container changes
- Commit 08a175a; new `transfer::init_only`, `transfer::write_upper_tar`; used in src/transfer.rs `diff` and `commit`, src/api.rs `changes`, src/build.rs RUN layer capture (`write_tree_tar` → `write_upper_tar`).
- Old: `docker diff` listed `C /etc`, `A /etc/hosts`, `/etc/resolv.conf` and so on for an untouched container. `docker commit` and every Dockerfile `RUN` layer baked in the runtime-generated /etc/hosts, resolv.conf, hostname (and /sbin/docker-init with `--init`).
- New: paths that are exactly these files, or directories that contain only such files (recursively), are skipped.
- Contract: Docker excludes these init-layer files from diff, commit and build layers.
- Testability: fs (`init_only` reads directories; temp dir).
- Property: for any upper tree U, diff(U) == diff(U minus the init files and their now-empty ancestor dirs). Adding or removing only init files never changes diff, commit or build-layer output. Boundary: `etc/` holding init files plus one user file (it must then be reported), `sbin/` holding only docker-init, an init path that is a directory instead of a file.

### A-51: Container size (SizeRw) counted apparent bytes, double-counted hardlinks, and included init files
- Commit 08a175a; src/inspect.rs `add_size` (now `transfer::rw_disk_usage`).
- Old: `util::dir_size(upper)`. New: Σ st_blocks*512 over unique (dev, ino), skipping init-only files, plus the root directory's blocks.
- Contract: Docker's SizeRw is disk usage of the RW layer excluding the init layer. (uncertain: exact accounting in Docker 29's containerd snapshotter is "du"-like; the change aligns fdock with the diff test.)
- Testability: fs.
- Property: for any tree, the usage is invariant to adding hardlinks of existing files and to adding or removing init-only files, and is >= 0.

### A-52: `save` of several tags of the same image wrote duplicate manifest entries
- Commit 08a175a; src/transfer.rs `save_to`.
- Old: `fdock save a:1 a:2` (same id) → two SaveItems → two manifest.json/index entries for one image. Blobs were deduplicated by `written`, but the manifests were not.
- New: items are merged by id with the union of tags (order kept), then emitted once.
- Contract: `docker save` with several tags of one image yields one manifest entry with all RepoTags.
- Testability: fs (needs the image store). The merge step is a pure extractable function.
- Property: the number of manifest entries == the number of distinct image IDs among the arguments, and each entry's RepoTags == the union of the requested tags for that id. Generator: tag lists with repeats, the same tag twice, interleaved ids.

### A-53: Concurrent starts on one network got duplicate IPs (leases of "created" containers were reclaimed)
- Commit 08a175a; src/network.rs `allocate`.
- Old: `live` = containers that are alive or == cid, so a container still in `created` (starting, not yet alive) lost its freshly written lease to a concurrent allocation, and both got the same IP (e2e: 6 parallel `run -d` → expects 6 distinct IPs).
- New: containers with status "created" also keep their leases.
- Contract: IP allocation must be unique per network (internal consistency / race).
- Testability: fs (reads the container store and lease file; `is_alive` checks /proc, which returns false for a fake pid). The lease-retain predicate is cleanly extractable as pure.
- Property: for any set of containers with statuses and liveness, allocate never returns an address held by a lease whose owner is alive, created, or a live swarm owner. Model test: sequential interleavings of N allocations without starts → N distinct IPs.

### A-54: Network removal raced with bridge creation (bridge recreated for a deleted network)
- Commit 08a175a; src/network.rs `remove_network` (metadata file removed under `net_lock` *before* tearing down the bridge and iptables), `ensure_bridge_local` (re-checks that the network still exists with the same id before creating the bridge).
- Old: the bridge was deleted first and the JSON removed later. A concurrent container start could call `ensure_bridge_local`, see no bridge, and recreate it (and the NAT rules) for a network that was about to vanish, leaking a bridge interface.
- New: the metadata is removed first under the lock, and bridge creation refuses if the network is gone or replaced.
- Contract: no resource leak; removal is atomic with respect to start.
- Testability: system (netlink, iptables).
- Property: after `network rm` completes, for any concurrent start, no interface named n.bridge exists once all operations finish.

### A-55: Built-in network IDs all shared the same 12-character short ID
- Commit 08a175a; src/network.rs `builtin`, `default_bridge` → new `builtin_id`.
- Old: `format!("{:0>64}", hex::encode(name))` gave "000…0686f7374" etc. The short IDs of host, none and bridge were all "000000000000", so `network ls -q` showed indistinguishable IDs and short-ID lookup was ambiguous.
- New: `random_id_stable(name, root)` (a 64-hex hash).
- Contract: network IDs must be distinct, including in their 12-char short form (Docker CLI truncation).
- Testability: pure.
- Property: for the built-in names, IDs are 64 hex characters and their 12-char prefixes are pairwise distinct (and stable across calls).

### A-56: Bridge driver options name/enable_icc/enable_ip_masquerade were accepted but ignored (uncertain: the commit message lists them as features; the options were already accepted and stored in `n.options`)
- Commit 08a175a; src/network.rs `create_local` (bridge name from `com.docker.network.bridge.name`, validated as length 1–15 and unique), `iptables_nat` (masquerade off → no MASQUERADE rule; icc=false → FORWARD -i br -o br DROP); src/swarm.rs `init` (docker_gwbridge created with name, icc=false and masquerade=true options, as Docker does).
- Old: `-o com.docker.network.bridge.name=br0` still produced `fdk-<id>`. `enable_icc=false` still allowed inter-container traffic. `enable_ip_masquerade=false` still NATed.
- Contract: Docker bridge driver options control the interface name, ICC and masquerade.
- Testability: system (iptables, netlink). Bridge-name validation is pure-extractable (len 1–15, uniqueness against a list).
- Property: for any created bridge network with option name=b (valid), the interface name == b and inspect shows b. icc=false ⇒ a DROP rule exists while the network is up, and none after removal. Boundaries: name of length 15 vs 16, empty name, duplicate name.

### A-57: `swarm leave` deleted `docker_gwbridge`
- Commit 08a175a; src/swarm.rs `leave`.
- Old: `network::remove("docker_gwbridge")`. New: it is kept.
- Contract: Docker leaves docker_gwbridge in place after `swarm leave` (reference diff).
- Testability: system.
- Property: the network list after leave ⊇ the network list before leave minus the swarm-scoped networks.

### A-58: Bridge networks were created lazily (on first container), not at `network create` (uncertain: the commit message lists "eager bridge creation" as a feature; it changes the observable behaviour of an existing command)
- Commit 08a175a; src/network.rs `create` (calls `ensure_bridge`, and rolls the network back if that fails).
- Old: `network create` wrote metadata only. Bridge or iptables failures surfaced at the first `run`, and the host had no interface until then.
- New: the bridge is created immediately, and create fails cleanly (removing the metadata) if that is impossible.
- Contract: dockerd creates the bridge at network create and reports driver errors there.
- Testability: system.
- Property: `network create` succeeds ⇔ the bridge interface exists afterwards. On failure, no network metadata remains.

### A-59: Ports published without a host IP were not bound or reported on IPv6 (uncertain)
- Commit 08a175a; src/network.rs `bind_ports` (+ `bind_v6only`); src/container.rs `PortBinding::host_ips`, `bracket_ip`, `ports_string`; src/inspect.rs `port_map`; src/api.rs `container_summary`; src/cli.rs `Cmd::Port`.
- Old: `-p 8080:80` listened only on 0.0.0.0, and ps, port and inspect showed a single `0.0.0.0` entry. New: it also binds `[::]` (IPV6_V6ONLY) when possible, and reports both `0.0.0.0:8080` and `[::]:8080` (IPv6 bracketed).
- Contract: Docker publishes on both IPv4 and IPv6 wildcard addresses by default and lists both.
- (uncertain: a new `ipv6` field was added, and the behaviour depends on host IPv6. It could be read as a feature, but the existing `-p` produced output different from Docker.)
- Testability: binding is system. `host_ips`/`bracket_ip`/`ports_string`/`port_map` formatting is pure.
- Property: for any PortBinding, entries == host_ips(p) × {port}. An IPv6 literal is always bracketed in `ip:port` text and never bracketed in JSON `HostIp`. Empty host_ip with ipv6 gives exactly ["0.0.0.0", "::"].

### A-60: resolv.conf had `search` before `nameserver`
- Commit 08a175a; src/network.rs `host_resolv` (when `--dns` is given), `embedded_resolv`.
- Old: `search …\nnameserver …` (host_resolv with dns) and `search …\nnameserver 127.0.0.11\noptions ndots:0` (embedded). New: nameserver lines first, then search, then options.
- Contract: Docker writes nameserver, search, options in this order (diffed `cat /etc/resolv.conf`).
- Testability: pure (`embedded_resolv(upstream, search, …)`; `host_resolv` with non-empty dns does not read host files).
- Property: for any dns/search lists, every `nameserver` line precedes every `search` line, which precede `options`. Lines are not duplicated. Upstream `search` is used only when search is empty.

### A-61: Local-driver volume options `type`/`device`/`o` were stored but ignored (uncertain: the commit message lists them as features; `volume create -o …` already accepted and persisted them in `VolumeMeta.opts`)
- Commit 08a175a; src/ops.rs new `mount_local_volume`, `unmount_local_volume`, `is_mountpoint`, plus changes in `unmount_plugin_volumes` (unmount after the last running user) and `remove_volume` (unmount before `remove_tree`); src/runtime.rs `launch` (mount before use).
- Old: `-o type=none -o o=bind -o device=/host/dir` gave an empty `_data` dir. tmpfs options gave a plain directory.
- New: mounts the device with the flags and data at first use, unmounts when no running container uses it, and unmounts before deletion, so `volume rm` no longer recursively deletes the host directory through a bind. That last part is the "data safety" item in the commit message, and it exists only because of the new mount.
- Contract: Docker local volume options mount the given device or filesystem.
- Testability: system (mount). Option-to-flags parsing is pure-extractable as `parse_mount_opts(o) -> (flags, data)`.
- Property: parse(o) maps each known flag word to its MS_ bit and keeps unknown words in order in data. Removing a volume never deletes files under `device`. Generator: comma lists with empty items, repeated flags, `ro` with `bind`, unknown `size=1m`.

---

## F. Build (src/build.rs, src/buildkit.rs)

### A-62: An unknown Dockerfile instruction was detected late, with a non-Docker message
- Commit 08a175a; src/build.rs `parse_dockerfile` (new `INSTRUCTIONS` check).
- Old: parsing accepted any keyword. The build loop failed only on reaching it, with "unknown instruction: NOTACMD", after the earlier steps had run (a first-line typo before FROM gave "no build stage…"). New: the parse fails up front with "dockerfile parse error on line N: unknown instruction: <keyword as written>".
- Contract: the Docker/BuildKit parser rejects unknown instructions with this message before any step runs.
- Testability: pure.
- Property: for any Dockerfile, parse succeeds ⇒ every instruction keyword (case-insensitive) ∈ the 18 known. For any unknown keyword at logical line N (counting continuations and comments), the error names N and the original-case keyword. Generator: keywords with mixed case, after line continuations, after a parser directive, and inside heredocs (must not be misread).

### A-63: COPY/ADD with a wildcard that matched nothing failed
- Commit 08a175a; src/build.rs `Builder::context_sources`.
- Old: `bail!("COPY failed: no source files were specified")` when a glob matched nothing. New: it contributes no sources and continues.
- Contract: BuildKit's COPY allows empty wildcard matches (dockerfile2llb `AllowEmptyWildcard`).
- Testability: fs (temp context dir; constructing a `Builder` is heavyweight, so a free function over (ctx, ignore, patterns) is an easy extraction).
- Property: for any context tree and glob pattern, the sources == all context paths matching the pattern (minus .dockerignore). Empty is allowed. Non-glob paths that are missing still error.

### A-64: Message for a missing COPY source
- Commit 08a175a; src/build.rs `Builder::context_sources`.
- Old: "COPY failed: file not found in build context or excluded by .dockerignore: stat X: file does not exist". New: BuildKit format `failed to compute cache key: failed to calculate checksum of ref <r>::<r>: "/X": not found` (refs random).
- Contract: BuildKit's message.
- Testability: fs.
- Property: for a missing path p, the message ends with `"/<p normalised>": not found`, where normalisation strips `./`, leading `/` and trailing `/`.

### A-65: ONBUILD triggers never ran, and were inherited into child images
- Commit 08a175a; src/build.rs build loop (`FROM` arm), which now pulls `OnBuild` out of the base config and splices the parsed triggers after FROM.
- Old: `FROM base-with-onbuild` ignored the triggers, and the child image config still carried `OnBuild`, so the triggers would run for grandchildren in Docker but never in fdock.
- New: the triggers run right after FROM, and `OnBuild` is removed from the child config.
- Contract: Dockerfile ONBUILD semantics (commit message: "ONBUILD triggers never ran").
- Testability: system (a build runs containers). The splice is pure-extractable as `expand_onbuild(instrs, n, triggers) -> instrs`.
- Property: for any base OnBuild list T and child instructions I, the effective sequence == [FROM] ++ parse(T) ++ I[1..], and the resulting config has no OnBuild unless the child itself declares ONBUILD.

### A-66: `COPY --parents` and `--exclude` were silently ignored (uncertain: the commit message lists them as features; the generic flag parser in `parse_dockerfile` already accepted them without error)
- Commit 08a175a; src/build.rs `Builder::copy` region (flag parsing, `excluded` closure, target path), `copy_filtered` (new `skip` param).
- Old: `COPY --parents a/b/f /p/` put `f` at `/p/f`. `COPY --exclude=*.log src/ /src/` copied the .log files.
- New: `--parents` keeps the source-relative path under dest, and `--exclude` patterns are glob-matched against paths both relative to the source and context-relative.
- Contract: Dockerfile 1.7+ semantics for `--parents`/`--exclude`.
- Testability: fs (copying). The predicate and target computation are pure-extractable.
- Property: for any source tree and exclude set E, copied files == {f | no e ∈ E matches f (relative or context path)}. With --parents, dest path == dest/rel(f). Generator: nested dirs, patterns `*.ext`, `dir/**`-like, `./`-prefixed patterns, and excluding the source root itself.

### A-67: Build extra hosts were ignored on the API and BuildKit paths (uncertain: the commit message lists "build --add-host" as a feature; the CLI flag is new, but the API `extrahosts` param and BuildKit `add-hosts` attr were received and dropped)
- Commit 08a175a; src/build.rs `BuildOpts.extra_hosts` plus the RUN container spec; src/api.rs `build` (reads `extrahosts`); src/buildkit.rs `build_platform` (reads `add-hosts`).
- Old: `docker build --add-host myhost:1.2.3.4` through the API had no /etc/hosts entry in RUN steps. New: the entries are passed through (`host=ip` is normalised to `host:ip`).
- Contract: Engine API build `extrahosts` / BuildKit `add-hosts` add /etc/hosts entries for RUN.
- Testability: system.
- Property: for any list of host:ip entries, /etc/hosts in RUN contains each. The `=` → `:` normalisation replaces only the first `=`.

### A-68: BuildKit-session step labels were numbered per instruction instead of per filesystem step (uncertain: the commit message calls this "BuildKit-style step numbering", a feature; the existing session output was wrong relative to BuildKit)
- Commit 08a175a; src/build.rs `Builder::step`, new `stage_vertex`, `StageSteps`, `is_fs_step`, the FROM-arm "[internal] load metadata" and the `FROM ref@digest` vertex.
- Old: `[n/total] <original>` for every instruction (ENV, ARG and FROM included), with unexpanded `$vars`. New: only RUN, COPY, ADD and WORKDIR (plus FROM for image bases) are counted, per stage, with the `<stage> ` label when there are several stages and the counter right-aligned to the width of the total. The text has args and env expanded.
- Contract: BuildKit plain-progress vertex names (e2e: `[base 2/4] WORKDIR /app`, `[stage-1 1/1] RUN …`).
- Testability: system in situ. Numbering and label computation are pure-extractable from (instructions, stage names).
- Property: within a stage, the displayed counters are exactly 1..total with total == #fs steps (+1 for an image FROM, + ONBUILD fs steps). Labels appear iff #FROM > 1. Width == digits(total).

### A-69: BuildKit transfer/export progress was sent as log text instead of vertex status (uncertain: protocol-shape compliance)
- Commit 08a175a; src/buildkit.rs new `Build::status`, used in `run_frontend` and `export`.
- Old: log lines "transferring context: NB done\n", "writing image X done", "naming to X done". New: VertexStatus messages (id, vertex digest, current, timestamps), which the client renders as `#1 transferring dockerfile: …`.
- Contract: BuildKit SolveStatus protocol: transfer and export progress are statuses, not logs.
- Testability: system (session), although the `Writer` protobuf encoding of the status is pure.
- Property: every status message decodes as a VertexStatus whose `vertex` equals the current vertex digest.

---

## Excluded: features (new endpoints, flags or version-gated output that did not exist before)

- Engine API version bump 1.47 → 1.57 (`cli::API_VERSION`, `inspect::LATEST_API_MINOR`, thread-local `set_request_api_minor`/`api_at_least`) and every response field gated on the requested version: container `ImageManifestDescriptor` (≥1.48), summary `Health` (≥1.52), image `Descriptor` (≥1.48), `Identity` (≥1.53), OCI-only image `Config` (≥1.50), removal of `GraphDriver`/`DockerVersion`/`Author`/`Parent` and of top-level endpoint fields with `Storage` added (≥1.52), network `Status.IPAM` (≥1.52), df `*Usage` (`df_usage`, ≥1.52), info `FirewallBackend` (≥1.49), `*Commit.Expected` (<1.49), `BridgeNfIptables` (<1.50). These shapes did not exist for the 1.47 that fdock advertised.
- Descriptor persistence at pull: `image::set_descriptors`, `platform_descriptor`, `Image::local_manifest/descriptor/manifest_descriptor`, `ImageMeta.descriptor/manifest_descriptor`.
- `POST /commit` API endpoint (no route before → 404).
- `GET /images/search`, CLI `search` subcommand, `registry::search`, `registry::search_filtered`.
- CLI `--filter` flags on `container prune`, `image prune`, `network prune`, `volume prune`, `system prune` (clap rejected them before). The data-loss fix on the API side is A-06.
- CLI `build --add-host` flag (the API and BuildKit paths are A-67).
- `system service --experimental` flag (needed for A-03).
- `PortBinding.ipv6` serde field (support for A-59).
- Helpers: `util::filter_regex_match`, `util::process_live`, `build::cache_records` (support for A-07, A-47, A-10/A-11), `buildkit_ref`.

## Excluded: refactors or no direct behaviour change

- `JsonLines.started` field and deferred `start_stream`: plumbing for A-24's HTTP status (no separate behaviour).
- `transfer::write_tree_tar` → `write_tar` split (behaviour change lives in A-50).
- `cli::Reported` error type and `main` branch: plumbing for A-36.
- `build::BUILD_CACHE_SCHEMA` salt in `cache_key`: invalidates old cache entries so that the new COPY semantics (A-66) cannot hit stale cache. A consequence, not a separate defect.
- src/main.rs removal of the argv0 `docker-init` multi-call, src/init.rs rewrite (`init::binary`), build.rs and init/docker_init.rs (a static docker-init built by rustc and embedded), src/checkpoint.rs and src/runtime.rs now bind `init::binary()` instead of `/proc/self/exe`. The logic of the new `docker_init.rs` matches the old `init::main` (the same sigwaitinfo/forward/reap loop; `exit_code` == `wait_status_code`). (uncertain: likely motivated by the fdock binary not being suitable as a static init inside arbitrary images (libc linkage, or `/proc/1/comm`/`ps` output). The commit does not name the defect and the old e2e `--init` test with alpine passed, so it is not classified as a bug fix.)
- src/exec.rs, src/cli.rs import cleanups (`ExitCodeHint` import).
- Cargo.toml (`regex` dependency, `build = "build.rs"`), README.md, scripts/bench.sh, tests/*: not source behaviour.

## Notes

- The src/swarm.rs `init` gwbridge options belong to A-56.

## Late entry (section C, placed here)

### A-24: Pull errors: wrong HTTP status, every failure mislabelled as access-denied, and progress printed before failure
- Commit 08a175a; src/image.rs `pull` (new `PullDenied`), src/api.rs `image_create`.
- Old: (1) any manifest error (DNS failure, timeout, 500) became "pull access denied for X, repository does not exist or may require 'docker login': <err>". (2) "<tag>: Pulling from <repo>" was printed before the manifest fetch, so it appeared even for a nonexistent repo. (3) The API had already sent `200` + chunked headers, so failures came back as 200 with an `errorDetail` line, never as a 404.
- New: only errors whose text starts with 401/403/404 become `PullDenied` (exact Docker text, without the appended cause), and other errors pass through. The progress line is printed after the manifest resolves. The stream starts lazily, so pre-stream failures become HTTP 404 (PullDenied) or 500 with a JSON message.
- Contract: dockerd returns 404 "pull access denied…" for a missing or unauthorised repo before streaming, and reports other errors verbatim.
- Testability: system (registry). The classification is pure-extractable as `classify_manifest_error(text) -> Denied | Other`.
- Property: classify(e) == Denied ⇔ the status text starts with 401|403|404. For a Denied error, no progress line is emitted and the status is 404. Boundary: "4040…" prefixes and "500 … 404 …" text (must not be Denied).

---

## Counts

Bug entries: **69** (A-01 … A-69). A-13 contains 4 distinct validations (a–d). A-06, A-07, A-50 and A-59 each cover several call sites with the same defect.

By testability (primary classification as the buggy logic is written):
- **pure = 26**: A-01, A-02, A-03, A-06, A-07, A-08, A-12, A-20, A-23, A-25, A-26, A-27, A-28, A-29, A-30, A-31, A-33, A-35, A-36, A-40, A-41, A-45, A-49, A-55, A-60, A-62
- **fs = 16**: A-04, A-09, A-10, A-11, A-18, A-32, A-34, A-37, A-46, A-50, A-51, A-52, A-53, A-63, A-64, A-66
- **system = 27**: A-05, A-13, A-14, A-15, A-16, A-17, A-19, A-21, A-22, A-24, A-38, A-39, A-42, A-43, A-44, A-47, A-48, A-54, A-56, A-57, A-58, A-59, A-61, A-65, A-67, A-68, A-69

Total 26 + 16 + 27 = 69.

System entries with a named pure extraction: A-05, A-13 (`validate_create`), A-14, A-16 (`parse_ps`), A-24 (`classify_manifest_error`), A-44 (`resolve_user_from`), A-47 (`should_reconcile`), A-56 (bridge-name validation), A-59 (`host_ips`/`bracket_ip`), A-61 (`parse_mount_opts`), A-65 (`expand_onbuild`), A-68 (numbering) → 12.

Entries marked uncertain: A-16, A-26 (testability only), A-30, A-34, A-36, A-45 (detail), A-51, A-56, A-58, A-59, A-61, A-66, A-67, A-68, A-69.
