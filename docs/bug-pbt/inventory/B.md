# Bug-fix inventory, group B: commits 927b644, f25878f, e725be6, 6288bf4

Repo: /home/user/fast-docker (HEAD 91ffd90). I read every hunk in src/ for the four commits. None of them touch init/ or build.rs.
Testability labels: pure = unit-testable logic; fs = needs only a temp dir; system = needs root, namespaces, a daemon, the network or a registry.
Note: the container/image `before`/`since`/`label` filters were later moved into `src/filters.rs` (`ContainerFilter`, `ImageFilter`, `time_bounds`). Several API helpers moved into `ops::create_warnings`.

---------------------------------------------------------------------
## Commit 927b644: Stream cp-in and image save instead of staging through temp files

### B-01 Image inspect dropped non-empty Author/Parent at API >= 1.52
- File/function: src/inspect.rs `inspect::image` (still at HEAD, lines ~425-432)
- Old behavior: at API 1.52 and later, `o.remove("Author"); o.remove("Parent");` ran unconditionally. An image built with `MAINTAINER foo` (Author="foo") was shown with no Author key.
- New behavior: `for k in ["Author","Parent"] { if o.get(k)...is_some_and(str::is_empty) { o.remove(k) } }`. Only empty values are dropped.
- Contract: Docker 1.52+ leaves out Author/Parent only when they are empty (this is in the commit message).
- Testability: pure. `inspect::image(&Image)` shapes JSON, but it reads the API version from a global (`api_at_least`), so a test has to set that, or the map post-processing can be pulled out as `strip_empty_legacy_fields(&mut Map)`.
- Property: for API >= 1.52, any image config and any string s: `"Author" in output` holds iff `s != ""`, and when present `output.Author == s` (same for Parent). For API < 1.52 the key is always present. Generator: empty string, whitespace-only, unicode, long strings; API versions 1.51/1.52/1.53.

### B-02 (uncertain: the commit presents it as a speed change) `docker save` wrote uncompressed layer tars instead of the stored compressed blobs
- File/function: src/transfer.rs `save` / `save_items` / `save_to`; src/api.rs `image_save`
- Old: `save_to(w, &items, false)`. Every layer was decompressed and written as a plain tar (media type `...layer.v1.tar`).
- New: `save_to(..., true)` in both the CLI and the API. The stored compressed blobs are written as they are.
- Contract: the commit says Docker 29's containerd store exports the compressed blobs. Layer digests and sizes in the archive should match the registry or the store, so the archive matches Docker byte for byte (6288bf4 builds on this).
- Testability: system (needs the image store and real layers). The choice between compressed and uncompressed is a single bool passed to `save_to`, so a fixture store under a temp dir would make it fs.
- Property: for every saved image, each `blobs/sha256/<h>` layer referenced by the manifest equals `image::layer_blob_info(diff_id).digest`, and `sha256(blob) == h`. Generator: gzip, zstd and plain stored layers, plus images that share layers.

Excluded from 927b644:
- `PUT /containers/{id}/archive` fast path for running containers (extracts straight under /proc/pid/root and drains the body): speed only. The error text and 404 behavior match the old route. The old route staged the whole body in a temp file (disk use grew with the payload), but that was not a functional defect.
- `image_save` streaming with chunked encoding instead of temp file plus Content-Length: speed only. The `not_found` mapping adds nothing new, because `http_status` already maps "No such" to 404.
- `LayerFile{path,_tmp}` and `layer_to_file` returning the stored blob path instead of `fs::copy`: refactor/speed. `managed::push` and `push_manifest` were updated to match. No behavior change.
- `ChunkWriter`: new plumbing.

---------------------------------------------------------------------
## Commit f25878f: Emit attach events and write /etc/hosts like Docker 29

### B-03 No container "attach" event was emitted
- File/function: src/api.rs `attach` (still at HEAD, ~line 1644)
- Old: `POST /containers/{id}/attach` (used by `docker run` without -d, `docker attach` and `start -a`) emitted no event. New: `crate::events::container("attach", c, &[])` runs before the upgrade.
- Contract: Docker emits `container attach` events. The differential suite against Docker 29 showed the difference.
- Testability: system (HTTP connection plus event log). No pure helper exists.
- Property: for any API sequence, each successful attach request produces exactly one `attach` event for that container ID, and the event comes before the `start` event when `run` uses attach. Generator: run/start -a/attach on created, running and exited containers.

### B-04 /etc/hosts used `fe00::0` / `ff00::0` instead of `fe00::` / `ff00::`
- File/function: src/network.rs `hosts_file` (at HEAD it takes `(c, own, links)`)
- Old prefix lines were `fe00::0\tip6-localnet` and `ff00::0\tip6-mcastprefix`. New lines are `fe00::\t...` and `ff00::\t...`.
- Contract: the default /etc/hosts must match Docker 29 byte for byte.
- Testability: pure. `hosts_file(&Container::default()-with-fields, &[EndpointState], "")` (Container: Default, see `filters.rs` tests).
- Property: for any container or endpoints, the first 6 lines of `hosts_file` equal Docker's fixed preamble exactly (golden prefix). Generator: any hostname, extra_hosts, endpoints with or without IPv6.

### B-05 /etc/hosts link entries were in the wrong place and their names in the wrong order
- File/function: src/runtime.rs `write_etc_files` (builds the link lines) and src/network.rs `hosts_file` (new `links` parameter, inserted after extra_hosts and before the container's own lines)
- Old: `h = hosts_file(c, own)` and then `"{ip}\t{alias} {name} {id12}"` was appended after the container's own IP line. New: `"{ip}\t{alias} {id12} {name}"`, placed before the own-endpoint lines.
- Contract: Docker 29 writes link entries as `IP alias ID name` before the container's own line.
- Testability: the ordering is pure through `hosts_file(c, own, links)`. Building the link lines in `write_etc_files` is system (`container::find`). A pure `link_line(ip, alias, id, name)` or `links_block(&[(..)])` could be pulled out cleanly.
- Property: in `hosts_file(c, own, links)` output, every line of `links` comes before every own-endpoint line and after every extra_hosts line. The output is the preamble, then extra_hosts, then links, then own lines, in that order. Each link line splits as `[ip, alias, id12, name]`. Generator: 0..n links, alias == name, extra_hosts present or absent, IPv4-only and dual-stack endpoints.

No excluded hunks in f25878f (the diff.py changes are tests only).

---------------------------------------------------------------------
## Commit e725be6: DNS options, stop events, oom score, init files

### B-06 `--dns-option` / HostConfig.DnsOptions was silently dropped
- Files/functions: src/cli.rs `create_opts` (the `a.dns_option` field already existed but was never copied), src/api.rs `create_from_api` (DnsOptions ignored), src/container.rs `Spec.dns_options` (new field), src/inspect.rs `container` (`"DnsOptions": []` was hard-coded), src/network.rs `host_resolv` and `embedded_resolv`, src/runtime.rs `write_etc_files`
- Old: `--dns-option ndots:5` produced a resolv.conf with no `options` line, and inspect showed `DnsOptions: []`. With embedded DNS it was always `options ndots:0`.
- New: `host_resolv(dns, search, options)` appends `options a b` (and drops the host's `options` lines when the user gave some). `embedded_resolv` writes `options <user opts>`, or `ndots:0` by default. Inspect reports `c.spec.dns_options`.
- Contract: a flag that is accepted must take effect (Docker writes `options ...` to resolv.conf and reports DnsOptions).
- Testability: pure for `embedded_resolv(upstream, search, options)` and for `host_resolv` when `dns` is non-empty. When `dns` is empty, `host_resolv` reads the host's /etc/resolv.conf, so that branch is fs/system unless the host contents are passed in. A clean pure helper would be `host_resolv_from(host_text, dns, search, options)`.
- Property: for any options list O != []: the output has exactly one line starting with `options`, and it equals `"options " + O.join(" ")`. For O == []: embedded output has `options ndots:0`, and host_resolv keeps the host's options lines unchanged. Generator: dns empty/non-empty, search empty/non-empty, host text with 0..n options/search/nameserver lines, comments, leading whitespace.
- Also: inspect `HostConfig.DnsOptions == spec.dns_options` (pure, via `inspect::container` with a default Container, though that function also reads paths and state).

### B-07 `--domainname` did not reach /etc/hosts (so `dnsdomainname` was empty)
- File/function: src/network.rs `hosts_file`
- Old: `"{ip}\t{hostname}"`. New: `names = "{hostname}.{domainname} {hostname}"` when domainname is non-empty, for both the IPv4 and IPv6 lines.
- Contract: Docker writes the FQDN first, then the short name.
- Testability: pure.
- Property: for each own endpoint, the line for e.ip has `names == [hostname]` when domainname is empty, and `[hostname.domainname, hostname]` otherwise. The same holds for ipv6 when it is non-empty. Generator: empty/non-empty domainname, endpoints with and without ipv6, multiple endpoints.

### B-08 MemorySwappiness was discarded without the Docker warning
- File/function: src/api.rs container create route. At HEAD this lives in `ops::create_warnings` (src/ops.rs ~line 48).
- Old: `HostConfig.MemorySwappiness >= 0` produced no warning. New: the warning "Your kernel does not support memory swappiness capabilities ... Memory swappiness discarded." is added.
- Contract: Docker on cgroup v2 returns this warning. The old behavior silently ignored an accepted option.
- Testability: pure at HEAD: `ops::create_warnings(&CreateOpts{memory_swappiness: Some(v), ..})`.
- Property: the warning is present iff `swappiness.is_some_and(|v| v >= 0)`. Generator: None, -1, 0, 1, 100, i64::MIN/MAX.

### B-09 HostConfig.OomScoreAdj was ignored (API), and inspect always reported 0
- Files/functions: src/api.rs `create_from_api` (`s.oom_score_adj = hc["OomScoreAdj"]`), src/container.rs `Spec.oom_score_adj`, src/inspect.rs `container` (`"OomScoreAdj": 0` was hard-coded), src/runtime.rs `child_main` (writes /proc/self/oom_score_adj)
- Old: the docker CLI's `--oom-score-adj 500` reached the API but had no effect, and inspect said 0. New: the value is stored, applied in the child and reported.
- Contract: an accepted API field must take effect and round-trip through inspect.
- Testability: the round trip (create_from_api JSON to Spec to inspect JSON) is pure or near-pure. `create_from_api` itself needs the image store, but a HostConfig-to-Spec mapping helper could be pulled out. Applying the value is system.
- Property: round trip. For any v in [-1000, 1000], `inspect(create(HostConfig{OomScoreAdj: v})).HostConfig.OomScoreAdj == v`. More generally, for each HostConfig field fdock accepts, inspect returns it. Generator: boundaries -1000, 0, 1000, and out-of-range values.
- (The new fdock CLI flag `--oom-score-adj` is a feature, listed below.)

### B-10 `stop` emitted no kill events, and die was reported before stop
- Files/functions: src/ops.rs `stop` (kill events, then stop, then die), src/shim.rs `supervise` (die is suppressed when `stop_requested`), src/container.rs `State.stop_requested` (new)
- Old: `docker stop` events were `die` (from the shim, a race) and then `stop`, with no `kill`. New: `kill(signal=15)`, then `kill(signal=9)` if escalated, then `stop`, then `die(exitCode)`.
- Contract: Docker's event order is kill, kill, stop, die. The old ordering was a race between the shim and the CLI.
- Testability: system. No pure helper exists. A pure "event sequence for stop given (signal, escalated, exit)" could be modeled, but it would not cover the race.
- Property: for any stop with timeout t and signal s, the event stream for the container is `kill(s) [kill(9) iff escalated] stop die`, with exactly one `die`. Generator: containers that ignore SIGTERM or obey it, t in {-1, 0, 1, 10}, custom StopSignal, paused containers.
- Residual issue at HEAD: if `wait_stopped` times out, `stop` returns an error before it emits `die`, and the shim suppresses `die` because `stop_requested` is true. So no `die` is ever emitted for that exit (src/ops.rs ~line 592, src/shim.rs ~line 307).

### B-11 `restart` emitted no restart event
- Files/functions: src/ops.rs `restart` (new function, used by the CLI `Cmd::Restart` and the API `/restart`)
- Old: stop followed by start_detached, with no `restart` event. New: `events::container("restart")` after the start.
- Contract: Docker emits `restart`.
- Testability: system.
- Property: each successful restart produces exactly one `restart` event, after the `start` event.

### B-12 `rm -f` of a running container emitted no kill event
- File/function: src/ops.rs `remove` (force branch)
- Old: SIGKILL was sent with no event. New: `kill(signal=9)` is emitted.
- Contract: Docker reports `kill` on a forced removal.
- Testability: system.
- Property: `rm -f` on a running container produces `kill(9)`, then `die`, then `destroy`, in that order.

### B-13 A missing `--device` gave a bind-mount error instead of Docker's device error
- File/function: src/runtime.rs `launch` (pre-check loop at the top)
- Old: `--device /dev/nope` failed later with a bind-mount error. New: `error gathering device information while adding custom device "/dev/nope": no such file or directory`.
- Contract: the error text must match Docker.
- Testability: fs. The check only does `fs::metadata` on the host part of the spec, so a pure/fs helper `check_devices(&[String]) -> Result<()>` could be pulled out of `launch`.
- Property: for any device spec `src[:dst[:perms]]` where src does not exist, the error mentions exactly `src` (not dst or perms). For an existing src, there is no error. Generator: specs with 1, 2 or 3 colon parts, paths that exist and paths that do not, empty src.

### B-14 `rename` to the same name or to an invalid name returned the wrong errors
- File/function: src/ops.rs `rename`
- Old: renaming to the current name gave a "Conflict ... already in use by <self>" error. An invalid name gave a bare `invalid container name (...)`. New: "Renaming a container with the same name as its current name" and "Error when allocating new name: invalid container name ...".
- Contract: the error text must match Docker.
- Testability: at e725be6 both checks ran before any filesystem access, so they were pure. At HEAD the invalid-name check is still first and pure, while the same-name check moved inside the lock or `update_config`, so it is now fs (containers root).
- Property: for any c and any n, `rename(c, n)` with `n.trim_start_matches('/') == c.name` gives the same-name error, and any n that fails `validate_name` gives an error with the prefix "Error when allocating new name:". Generator: a leading '/', an empty string, names with illegal characters, valid names, the current name with and without '/'.

### B-15 Containers had no `/.dockerenv`
- Files/functions: src/runtime.rs `setup_rootfs` (creates a 0755 empty file), src/transfer.rs `INIT_PATHS` (+".dockerenv", so diff and commit leave it out through `init_only` / `write_upper_tar`)
- Old: `test -f /.dockerenv` failed inside a container. New: the file exists. `docker diff` and commit do not show or include it.
- Contract: Docker's init layer provides /.dockerenv, and tools detect containers this way.
- Testability: creating the file is system. The exclusion from diff and commit is fs: `transfer::init_only(root, ".dockerenv")` / `write_upper_tar` on a temp dir.
- Property: for any upper dir that contains only init paths (any subset of INIT_PATHS, including directories made only of them), `write_upper_tar` emits no entries. Any other path is emitted. Generator: random trees mixing INIT_PATHS with user files, nested dirs such as `etc/` holding one user file.

### B-16 `docker export` lacked the init-layer files
- File/function: src/transfer.rs `write_tar` (new `ensure_files` parameter, plus `EXPORT_INIT_FILES`) and `export`
- Old: an export of a container whose rootfs lacked them had no `.dockerenv`, `etc/hostname`, `etc/hosts` or `etc/resolv.conf`. New: missing ones are added as empty files (0755 for .dockerenv, 0644 for the others, uid/gid 0, mtime 0).
- Contract: Docker's export includes the init layer files.
- Testability: fs. `write_tar(tmpdir, Vec::new(), false, false, &EXPORT_INIT_FILES, …)` (at HEAD there is an extra `one_fs` argument).
- Property: for any root tree, the exported tar contains each EXPORT_INIT_FILES path exactly once (no duplicates when the file already exists in the tree), and existing files keep their content. Generator: a tree that has a subset of those files, a tree with `etc` missing, a tree where `etc/hosts` is a symlink or a dir.

Excluded from e725be6:
- `--oom-score-adj` CLI flag (`CreateArgs.oom_score_adj`): new flag, a feature. The API half is B-09.
- `ops::restart` refactor shared by the CLI and the API: refactor, except for the event (B-11).
- In `stop`, `stopping=true` moved into the restarting branch: no behavior change.

---------------------------------------------------------------------
## Commit 6288bf4: log drivers, Docker 29 image identity, assorted error texts

### B-17 `update --pids-limit -1/0` could not remove a PIDs limit
- Files/functions: src/api.rs update route (`pids_limit: b["PidsLimit"].as_i64().map(|v| if v <= 0 { -1 } else { v })`), src/cgroup.rs `apply` (`pids_limit < 0` writes `pids.max=max`), src/inspect.rs `container` (`PidsLimit`: 0 to null, negative to 0, n to n)
- Old: the API's `pos()` filtered out 0, so `PidsLimit: 0` was ignored. -1 (from the API or the CLI) was stored, but `cgroup::apply` only wrote when the value was > 0, so the old limit stayed in pids.max. Inspect showed null.
- Contract: Docker's API says "0 or -1 for unlimited". Update must lift the limit.
- Testability: the API mapping and inspect shaping are pure. Writing the cgroup is fs: `cgroup::apply(tmpdir, &spec)` writes files into the given dir.
- Property: for any sequence of updates, the `pids.max` file afterward is `max` when the last request was <= 0 and `n` when the last was n > 0. Inspect PidsLimit is null only when nothing was ever set. Generator: sequences drawn from {None, -5, -1, 0, 1, big}.

### B-18 Container list filters `before` / `since` were silently ignored (CLI `ps` and API)
- Files/functions: at the commit, src/api.rs `filters_match_container` and src/cli.rs `container_matches`. Both are removed at HEAD; the logic is now in src/filters.rs `ContainerFilter::compile_with` / `matches` (`time_bounds`).
- Old: `ps -a --filter before=c2` hit the `_ => true` arm and returned every container. New: compares `created` with the reference container's created time.
- Contract: Docker supports before/since filters on ps.
- Testability: pure at HEAD (`ContainerFilter::compile_with` takes a `created_of` closure; see the existing tests).
- Property: for any set of containers with distinct created times and any reference r: the `before=r` result is exactly {c | c.created < r.created}, `since=r` is {c | c.created > r.created}, and the two results plus r partition the set. Multiple values combine as an AND. Generator: equal timestamps (boundary), the reference not in the list, several before/since values, an unknown reference (must error at HEAD).

### B-19 Image list API ignored the `label`, `before` and `since` filters
- Files/functions: src/api.rs `GET /images/json` (at the commit `image_time_filter` and `PruneFilter::from_map(..).labels_match`). Removed at HEAD; now in src/filters.rs `ImageFilter::compile_with` / `matches`.
- Old: `GET /images/json?filters={"label":["x"]}` returned every image. New: filters apply.
- Contract: Docker supports these filters.
- Testability: pure at HEAD.
- Property: the result equals the brute-force set {i | labels satisfy all label/label! predicates AND created < min(before) AND created > max(since)}. Generator: label `k`, `k=v`, `k=` (empty value), `label!=`, equal created times, missing references.

### B-20 Container create accepted unknown log drivers and options (uncertain: mostly arrives with the new log-driver feature)
- Files/functions: src/ops.rs `create` and src/api.rs `create_from_api` call `logdrivers::validate` (src/logdrivers.rs)
- Old: `--log-driver bogus` or `--log-opt foo=bar` with json-file was accepted silently, and logs went to json. New: `error looking up logging plugin bogus: plugin "bogus" not found` and `unknown log opt 'foo' for json-file log driver`, which the API returns as 400.
- Contract: Docker rejects unknown drivers and options when the container is created.
- Testability: pure (`logdrivers::validate(driver, &opts)`).
- Property: `validate(d, o)` is Ok iff d is in DRIVERS, every key of o is in `allowed_opts(d)`, and (d == gelf implies gelf-address is in o). Generator: random driver names including near misses ("json_file", "JSON-FILE", ""), random option keys from the union of all allowed keys plus junk.

### B-21 The `local` log driver had no default rotation, so disk use grew without bound (uncertain: "local" was accepted before but treated as json-file)
- File/function: src/shim.rs `supervise`
- Old: `--log-driver local` with no max-size meant max_size=0 (no rotation) and max_file=1. New: the defaults are 20 MiB and 5 files.
- Contract: Docker's local driver defaults are max-size 20m and max-file 5. The old behavior was unbounded log growth.
- Testability: the default computation is buried in `supervise` (system). A pure `rotation_params(driver, &log_opts) -> (u64, usize)` could be pulled out. The rotation itself is fs (`LogWriter::open_rotating`).
- Property: for driver == local with no opts, rotation is (20<<20, 5). Explicit opts always win. For json-file the default is (0, 1). Generator: opt values "", "0", "1k", "abc" (invalid, which falls back to the default), negative values.

### B-22 Entrypoint reset (`--entrypoint ""`) produced `[""]`, and an empty command was not rejected
- File/function: src/ops.rs `create`
- Old: `--entrypoint ""` stored entrypoint `[""]`, which failed at exec time. A container with no entrypoint and no cmd was created and failed at start. New: `[""]` becomes `[]`, and an empty entrypoint plus an empty cmd fails with `no command specified` at create.
- Contract: Docker treats `--entrypoint ""` as a reset and rejects a create with no command.
- Testability: the logic is inside `ops::create`, which needs the image store (system or fs). A pure `resolve_command(image_ep, image_cmd, opt_ep, opt_cmd) -> Result<(Vec,Vec)>` could be pulled out cleanly.
- Property: for any image ep/cmd and override options, the result is never `[""]`. ep and cmd are never both empty (error instead). An override entrypoint drops the image cmd unless cmd is given. Generator: Some([""]), Some([]), Some(["a"]), None for both entrypoint and cmd, with image defaults present or absent.

### B-23 A `--rm` container whose start failed was left behind
- File/function: src/ops.rs `start_with_clients`
- Old: when `start_full` failed (for example bad port or bad command) and auto_remove was set, the container stayed in the "created" state. New: it is force-removed with its volumes.
- Contract: `--rm` must not leave containers behind (resource leak, matches Docker).
- Testability: system.
- Property: for any auto_remove container, after start returns Err the container no longer exists. Generator: failure injection (missing device, port conflict, bad entrypoint).

### B-24 Mount parse errors did not match Docker (unknown type, empty target, empty bind source)
- File/function: src/ops.rs `parse_mount` (--mount)
- Old: `type=foo,target=/x` gave `invalid mount type foo`. A missing target gave `target is required`, and an unknown type without a target reported the target error first. An empty bind source gave `bind source path does not exist: ` (empty). New: `invalid mount config for type "foo": mount type unknown` is checked first, then `field Target must not be empty`, then `field Source must not be empty`.
- Contract: the error text and the order of checks must match Docker.
- Testability: pure for these error paths (they come before the path-exists check). The bind exists check is fs, and the volume branch touches the volume dirs.
- Property: for any spec string: if type is not in {bind, volume, tmpfs}, the error is "mount type unknown", whatever the other fields are. Otherwise, if the target is empty, the error is the Target error. Otherwise, for bind with an empty source, the error is the Source error. Generator: permutations of key order, missing or empty keys, aliases (`dst`, `destination`, `src`), case variants of the type.

### B-25 A user subnet that overlapped an existing network was accepted, and auto-allocation could hand out an overlapping /16
- File/function: src/network.rs `create_local`, new helpers `ipv4_range` and `subnets_overlap` (present at HEAD, lines ~254-268)
- Old: `network create --subnet 10.89.0.0/24` while 10.89.0.0/16 was in use succeeded. The auto-picker compared strings (`!used.contains(s)`), so it could choose 10.89.0.0/16 when a user net 10.89.5.0/24 existed. New: explicit bridge subnets that overlap give `invalid pool request: Pool overlaps with other one on this address space`, and the auto-picker skips overlapping candidates.
- Contract: networks must not overlap (Docker IPAM), and routing breaks when they do.
- Testability: pure for `subnets_overlap` and `ipv4_range`. `create_local` takes a lock and writes the store (fs/system). A pure `pick_free_subnet(used, driver)` could be pulled out.
- Property: `subnets_overlap` is symmetric and reflexive for valid CIDRs, and equals brute-force interval intersection. When a contains b, they overlap. The auto-picked subnet never overlaps any used subnet. Generator: prefix lengths 0, 1, 8, 16, 24, 31, 32, host bits set (`10.234.5.128/25`), invalid strings, IPv6 (always false: a known limit, since IPv6 overlap is not checked).

### B-26 Network inspect IPAM.Config order: explicit subnets must come before auto-assigned ones
- Files/functions: src/inspect.rs `network` (sort by `auto`), src/network.rs `Network.subnet_auto` / `subnet6_auto`
- Old: IPv4 always came first. With `--ipv6 --subnet fd00::/64` and an auto IPv4, Docker lists the IPv6 config first. New: a stable sort puts explicit configs first.
- Contract: matches Docker 29's IPAM ordering.
- Testability: pure (`inspect::network(&Network{..Default})`, which returns Result at HEAD).
- Property: for any combination of (subnet given or auto, ipv6 on or off, subnet6 given or auto), the configs appear with non-auto before auto, and in their original v4-then-v6 order when the auto flags are equal. Generator: all 2^3 combinations, plus an empty subnet.

### B-27 Network create with an unknown driver gave a raw plugin error
- File/function: src/network.rs `create_local`
- Old: the error was whatever `plugins::get` returned. New: `plugin "<driver>" not found` when the error contains "not found".
- Contract: the error text must match Docker.
- Testability: fs/system (the plugin registry lookup). The mapping is a trivial string transform.
- Property: for any driver name that is not installed, the error is exactly `plugin "<name>" not found`. Generator: names with quotes, slashes or a `:tag`.

### B-28 Registry login to a refused port gave ureq's message instead of Docker's
- File/function: src/registry.rs `check_login`
- Old: `Err(anyhow!("{}", e))` (ureq's transport text). New: `Get "<url>": dial tcp <host>: connect: connection refused`.
- Contract: the error text must match Docker.
- Testability: system (a local closed port works, without root).
- Property: for any host:port with nothing listening, the login error matches the regex `^Get ".*": dial tcp <host>: connect: connection refused$`.

### B-29 Quiet legacy build output: API `q=1` emitted `aux` instead of a `stream` line
- File/function: src/api.rs `build`
- Old: with quiet on, the response was `{"aux":{"ID":id}}`, so the docker CLI's `build -q` printed nothing or the wrong thing. New: `{"stream":"<id>\n"}` when quiet.
- Contract: Docker's legacy builder writes the image ID as a stream message in quiet mode.
- Testability: system as written. A pure `build_result_message(id, quiet) -> Value` could be pulled out.
- Property: quiet means the message has a `stream` key ending in "\n" and no `aux`. Not quiet means `aux.ID` and no stream.

### B-30 (uncertain: part of the identity-model change) Image ID shown was the config digest instead of Docker 29's top descriptor digest
- Files/functions: src/api.rs `container_summary` (ImageID), src/inspect.rs `container` (Image), src/build.rs `build_with_output` ("Successfully built"), src/cli.rs dispatch Build (quiet output), src/api.rs `build` (aux ID), src/buildkit.rs `export` (`containerimage.digest` and `containerimage.config.digest`, "writing image"), src/transfer.rs `seal_built_image` (new), src/image.rs `load` (index_id fallback)
- Old: these places reported the config digest. In particular buildkit's `containerimage.digest` was the config digest, which is plainly wrong, because it should be the manifest or index digest. New: `display_id()` is the index or manifest descriptor digest.
- Contract: under the containerd store, Docker 29 reports the descriptor digest as the image ID, so ps, inspect, build and buildx metadata agree with `docker images`.
- Testability: system (image store). `Image::display_id` is a trivial pure accessor.
- Property: for any image reachable by name, `ps.ImageID == inspect(container).Image == images.ID == build output ID == push-able descriptor digest`, so the ID is consistent across every surface.

### B-31 (uncertain: why this changed is inferred) Build `created` was always "now", so a fully cached rebuild changed the image ID
- File/function: src/build.rs `build_with_output`
- Old: `cfg.created = now()`. New: the created time of the last non-empty history entry, falling back to now.
- Contract: a rebuild with every step cached should give the same image ID (the commit says the ID stays stable through build, push, save and load).
- Testability: pure if pulled out as `created_from_history(&[History]) -> Option<String>`.
- Property: for any history list, the result is the created time of the last element with `!empty_layer`, otherwise None (and then now). Building twice from cache gives identical config bytes. Generator: all empty_layer, none empty, created None on the last non-empty entry.

### B-32 Image Descriptor carried synthesized annotations
- Files/functions: src/inspect.rs `annotated_descriptor` / `image_annotations` (removed at HEAD); src/api.rs `image_summary` and `inspect::image` now use `i.descriptor()`
- Old: every image's `Descriptor` had made-up `io.containerd.image.name`, `org.opencontainers.image.ref.name` and `containerd.io/distribution.source.*` annotations built from its first tag. New: annotations come only from loaded archives (stored descriptors).
- Contract: Docker 29 shows annotations only when they exist on the stored descriptor (loaded archives).
- Testability: fs (needs the image store files). Descriptor selection could be pure given repos and meta.
- Property: for any pulled or built image, `Descriptor.annotations` is absent. For a loaded archive, it equals the index.json entry's annotations exactly.

### B-33 (uncertain: depends on the new stored-manifest state) push and save regenerated manifests, so digests differed from the source
- Files/functions: src/transfer.rs `manifest_for` (prefers `original_manifest`), `append_image_blobs`, `save_to` (reuses the original index when it covers the saved manifests, adds distribution.source annotations), `push_to` (`complete_index`), src/image.rs `pull` (stores the index and manifest blobs), `Image::original_manifest` / `original_index`
- Old: pushing a pulled image re-serialized the manifest (a Docker v2 media type unless zstd), so the pushed digest differed from the pulled one. A saved archive had a generated OCI manifest or index. New: the original bytes are reused when they are still valid (config digest and layer digests match).
- Contract: Docker pushes and saves byte-identical manifests, so digests are preserved.
- Testability: system (registry, store). `original_manifest` validation could be pure given the bytes and blob info.
- Property: pull then save then load then push keeps the digest: `pushed_digest == pulled_digest`, and the manifest bytes in the archive equal the registry bytes. Generator: Docker v2 and OCI manifests, single- and multi-platform indexes, zstd layers.

### B-34 Loading a Docker 29 archive with attestation manifests or partial platforms failed
- File/function: src/transfer.rs `load_index_variants`
- Old: every nested-index entry was loaded through `load_manifest_blob`, so an attestation manifest (`vnd.docker.reference.type=attestation-manifest`, platform `unknown/unknown`) or a platform whose blobs were not in the archive caused an error or a bogus variant. Single-platform indexes were registered as variants. New: attestations, unknown platforms and absent blobs are skipped, and variants are set only when there are 2 or more.
- Contract: `docker load` must accept archives made by `docker save` on Docker 29 (no failure on valid input).
- Testability: fs, if the image root can point at a temp dir (it is env/global based). The selection predicate is pure: `keep_variant(entry, blob_exists)`.
- Property: for any OCI index made of real platform manifests plus attestation entries plus entries with missing blobs, load succeeds and the registered variants are exactly the real platforms whose blobs exist. Generator: 0..n of each kind, attestation listed first, an index with a single real manifest.

Excluded from 6288bf4 (features, refactors, speed):
- src/logdrivers.rs (syslog, journald, gelf, fluentd sinks), `LogWriter.sink` / `with_sink`, shim handling of driver init failure, `info.Plugins.Log` list: new feature. (Validation is B-20, local defaults B-21.)
- Per-name descriptors (`Repositories.descriptors`, `set_descriptors(key, SameDigest)`, `Image::with_ref`, `named_descriptors`, `tag` / `untag` / `delete` cleanup, `resolve` by descriptor digest, `load_index_descriptors`, `with_ref` in cli `cmd_inspect` / API image json / container summary ImageManifestDescriptor): new identity-model feature.
- `push_index_fallback` / `manifestPushedInsteadOfIndex` aux message in the API push: new output that depends on the newly stored index (uncertain; it could be seen as "missing Docker output", like B-03, but it was not possible before because the index was not kept).
- `ParGz` parallel multi-member gzip in `unpack_layer` and `layer_to_file`: speed only. The test checks round-trip and byte equality for small inputs.
- `unpack_new_layer` / `unpack_layer_as` and `store_layer_from_tar_file` single pass (the file used to be read twice to hash it first): speed only. The dedupe check moved after unpacking with the same result.
- `seal_built_image`: the new OCI index for builds (feature; its effect on displayed IDs is under B-30).
- `pull` storing the index and manifest blobs: supports the feature.
- A new pids create path (`PidsLimit` -1 in create stores -1, which now writes `max`): harmless and covered by B-17.

---------------------------------------------------------------------
## Counts

Bugs total: 34 (B-01 to B-34). 6 are marked uncertain: B-02, B-20, B-21, B-30, B-31, B-33. B-32 and B-34 are tied to the identity rework but are clear functional defects. B-09 separates the API bug from the CLI-flag feature.

By testability (the main label as the logic stands at HEAD):
- pure (9): B-01, B-04, B-07, B-08, B-18, B-19, B-20, B-24, B-26; plus B-05 (ordering through hosts_file), B-06 (embedded_resolv, and host_resolv when dns is non-empty), B-17 (mapping and inspect; cgroup write is fs), B-25 (subnets_overlap), all mixed with system parts. Counting those mixed ones as pure gives 13.
- fs (5): B-13 (if pulled out), B-14 (at HEAD; it was pure at e725be6), B-15 (exclusion half), B-16, B-34; also B-32 (store files) = 6.
- system (15): B-02, B-03, B-09, B-10, B-11, B-12, B-21, B-22, B-23, B-27, B-28, B-29, B-30, B-31, B-33. Of these, a clean pure helper could be pulled out for B-09 (HostConfig to Spec), B-21 (rotation_params), B-22 (resolve_command), B-29 (build_result_message) and B-31 (created_from_history).

Exact split used: pure 13, fs 6, system 15, total 34.

Residual issue seen at HEAD (not fixed): B-10. When `ops::stop` times out in `wait_stopped`, no `die` event is ever emitted, because the shim suppresses it once `stop_requested` is set.
