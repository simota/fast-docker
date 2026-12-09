# Bug-fix inventory, slice C

Commits: c5f901c, 58c8163, cef2b45, 65b7267, 30e1f98, e9ee864, 2d37909 (all src/ hunks read).
Function names are as they are at HEAD (91ffd90) unless noted. "api route" means a match arm inside `api::route` / `api::image_routes`.

---------------------------------------------------------------------------------------------------

## c5f901c: Add awslogs, splunk and gcplogs drivers and provenance attestations

### C-01 FROM step is never reported CACHED and has no "resolve" line in BuildKit progress (uncertain: progress fidelity, could also be read as a new feature)
- File/function: src/build.rs `Builder::run` FROM arm (around the `stage_vertex(&text)` call). The new trait method `BuildSession::completed_status` is in src/build.rs:59 and src/buildkit.rs:785, `SessionBridge`. The predicate uses the existing helper `is_fs_step` (src/build.rs:676).
- Old: for a `FROM img` stage, BuildKit/buildx progress only showed the `FROM img@digest` vertex. It never showed a `resolve img@digest` status and never marked the FROM vertex CACHED.
- New:
  ```
  if let Some(d) = &pinned { sess.completed_status(&format!("resolve {}@{}", r.full_string(), d)); }
  let first_fs_step = instrs[n + 1..].iter().take_while(|i| i.cmd != "FROM").find(|i| is_fs_step(&i.cmd));
  if first_fs_step.is_none_or(|i| i.cmd != "WORKDIR") { sess.cached(); }
  ```
- Contract: Docker 29/BuildKit plain progress shows the base-image resolve line and reports FROM as CACHED, except when WORKDIR is the stage's first filesystem step.
- Testability: system as written, because it needs a build session. The decision is pure and can be cleanly extracted as `from_reported_cached(instrs_after_from: &[Instruction]) -> bool`.
- Property: for any instruction list, FROM is reported cached iff the first instruction with `is_fs_step` before the next FROM is not WORKDIR. A resolve line is emitted iff a pinned digest exists. Generator: random instruction sequences with 0..n FROMs. Include these near-boundary cases: WORKDIR first, WORKDIR after a non-fs step (ENV/ARG/LABEL), no fs step at all, a FROM immediately after a FROM, and a stage that is the last stage.

### C-02 Loading a nested-index archive does not store the nested index and selected manifest blobs (uncertain: the commit message presents this as part of attestation round-tripping, but the loss already existed without attestations)
- File/function: src/transfer.rs `load_index_descriptors` (still present).
- Old: if `index.json` had an entry whose mediaType was an OCI index or Docker list, `load_index_descriptors` read the nested index and selected the matching manifest. It then recorded descriptors pointing at both blobs, but stored neither blob in the image store. Afterwards `Image::original_index()` and `original_manifest()` returned None. A save/push regenerated the manifest and index, so the image ID/digest changed after a load→save round trip.
- New: `image::store_blob(&nested_bytes)?;` plus `image::store_blob(&fs::read(blob(m["digest"]...))?)?;` for the selected manifest. Attestation blobs are stored too, which belongs to the feature.
- Contract: `docker load` then `docker save` / `docker push` must keep the image's index/manifest digests (the ID survives the round trip). Internally, a recorded descriptor must point at a blob that is present.
- Testability: fs (temp FDOCK_ROOT plus a crafted OCI layout dir).
- Property: after loading any archive, every descriptor digest recorded in image meta or repos (top and manifest) is readable through `image::read_blob`. Also `save(load(A))` reproduces A's index.json manifests digests. Generator: OCI layouts with a flat manifest, a nested index with 1..n platform manifests (only some present), and with or without attestation entries.

### Excluded (feature)
- src/logdrivers/cloud.rs (new file, 769 lines): awslogs, splunk and gcplogs sinks.
- src/logdrivers.rs: new DRIVERS entries, `allowed_opts` lists for the 3 new drivers, the gcplogs-specific unknown-option message, `go_parse_bool`, `validate_awslogs`, and the `open` arms. All of these apply only to drivers that did not exist before.
- src/build.rs `BuildOpts.attest_names`, `Builder.deps`, and `resolve_image` recording `pkg:docker/...` deps. These are provenance data.
- src/buildkit.rs `Build.export_names` and solve's exporter-name collection. These feed provenance subjects.
- src/transfer.rs `Provenance`, `provenance_attestation`, `attestations_for`, `attestation_blobs`, `push_attestations`, `append_attestations`, and `seal_built_image` adding the attestation to the index. Also save_to / index_for / push_to including attestations, and `complete_index` accepting attestation entries in place of the old `listed.len()==1` (same result when there are no attestations).
- src/swarm_rpc.rs `https_insecure_config` (new helper, used by splunk).
- src/api.rs and src/cli.rs: `attest_names: vec![]` field init only.

---------------------------------------------------------------------------------------------------

## 58c8163: Apply cgroup, blkio, cpuset and device run options like Docker
The commit message says these options were "accepted and silently dropped". For each one, the API HostConfig field was parsed nowhere, or the existing fdock CLI flag (`--cgroupns`, `--cgroup-parent`, `--oom-kill-disable`) was ignored.

### C-03 `--cgroup-parent` / HostConfig.CgroupParent ignored
- Files/functions: src/cli.rs `create_opts`, src/api.rs `create_from_api`, src/cgroup.rs `path_for` / new `path_for_spec` / `ensure_parent` / `create`, and src/inspect.rs `container`.
- Old: the container cgroup was always at `base()/<id>`, and inspect returned `"CgroupParent": ""` even though the CLI flag existed in `CreateArgs`.
- New: `match spec.cgroup_parent.trim_start_matches('/') { "" => base().join(id), parent => PathBuf::from(CG_ROOT).join(parent).join(id) }`. Controllers are enabled along the path, and inspect echoes the stored value.
- Contract: Docker places the container cgroup under the given parent and reports it in HostConfig.CgroupParent.
- Testability: system for cgroup creation. `path_for_spec` is pure (constant CG_ROOT plus `base()`).
- Property: `path_for_spec(id, spec)` always ends with `/<id>`. With an empty parent it equals `base()/id`. Otherwise it equals `CG_ROOT/<parent without leading slashes>/id` and never escapes CG_ROOT. Generator: parents that are "", "/", "//x", "a/b", or contain "..", trailing "/" and unicode. The ".." case is a candidate residual bug: no validation.

### C-04 `--cgroupns host` / HostConfig.CgroupnsMode ignored
- Files/functions: src/runtime.rs `child_main` (unshare), src/cli.rs `create_opts`, src/api.rs `create_from_api`, src/inspect.rs `container`.
- Old: the container always ran `unshare(CLONE_NEWCGROUP)`, and inspect always said `"CgroupnsMode": "private"`.
- New: `if c.spec.cgroupns_mode != "host" && unsafe { libc::unshare(libc::CLONE_NEWCGROUP) } != 0`. Inspect uses the stored mode, defaulting to "private".
- Contract: `--cgroupns=host` must share the host cgroup namespace, and inspect must report it.
- Testability: system for the namespace. The inspect part is pure once a `Container` value is built.
- Property: inspect HostConfig.CgroupnsMode == (spec mode if non-empty else "private"). Generator: "", "host", "private", and other strings.

### C-05 HostConfig.CpusetMems dropped; unavailable memory nodes not rejected
- Files/functions: src/api.rs `create_from_api`, src/cgroup.rs `apply` (writes cpuset.mems) and new `available_mems`, src/util.rs new `parse_cpu_list`, src/inspect.rs `container`.
- Old: `--cpuset-mems 1` was ignored, inspect showed `"CpusetMems": ""`, and an invalid node such as `--cpuset-mems 5` was accepted.
- New: the value is stored and written to cpuset.mems. Create fails with 400 `Requested memory nodes are not available - requested X, available: Y` when any requested node is not in `parse_cpu_list(available_mems())`.
- Contract: Docker validates against the online memory nodes and applies cpuset.mems.
- Testability: the validation is pure via `util::parse_cpu_list` (src/util.rs:418). `available_mems` reads the cgroup root, so it is system or fs.
- Property: `parse_cpu_list` parses list syntax. Its output equals the set denoted by the list: union of singletons and inclusive ranges, whitespace tolerant. The validation rejects a request iff some requested node is not in the available set. Generator: "0", "0-3", "0,2-4", " 1 , 3 ", reversed ranges "3-1" (they currently yield nothing, so an invalid range silently passes validation: a candidate residual bug), empty parts ",,", huge ranges, and non-numeric input.

### C-06 Blkio weight / per-device weight / bps / iops limits dropped; out-of-range blkio weight accepted
- Files/functions: src/api.rs `create_from_api`, src/cgroup.rs `apply`, new `io_weight`, `write_io`, `device_numbers`, src/inspect.rs `container`.
- Old: BlkioWeight, BlkioWeightDevice, and BlkioDevice{Read,Write}{Bps,IOps} were ignored. Inspect hard-coded `"BlkioWeight": 0, "BlkioWeightDevice": [] ...`. `--blkio-weight 5` was accepted.
- New: weight outside 10..=1000 (non-zero) gives 400 "Range of blkio weight is from 10 to 1000". Weights are written as `io.weight "default N"` with `io_weight(w) = 1 + (w-10)*9999/990`. Device limits are grouped per major:minor into one `io.max` line such as "8:0 rbps=.. wbps=..". runc's error text is used when io.weight is missing.
- Contract: Docker validates the range and applies blkio limits through the cgroup v2 io controller with runc's conversion.
- Testability: `io_weight` is pure. Grouping into io.max lines is pure if extracted (`io_max_lines(spec, dev_lookup)`). The range check is pure if extracted. Applying them is system.
- Properties:
  - `io_weight` is monotone non-decreasing on [10,1000], with io_weight(10)=1 and io_weight(1000)=10000, and its output always lies in [1,10000].
  - The validation accepts w iff w==0 or 10<=w<=1000.
  - io.max grouping emits exactly one line per device, containing each key at most once.
  - Generator: weights 0, 9, 10, 11, 999, 1000, 1001, and u16::MAX. Per-device lists with duplicate devices, missing Rate/Weight, and unresolvable paths. Note BlkioWeightDevice weights below 10 are not validated: a candidate residual bug.

### C-07 Real-time CPU limits silently accepted
- File/function: src/api.rs `create_from_api`.
- Old: CpuRealtimePeriod/CpuRealtimeRuntime != 0 was accepted and ignored.
- New: 400 "kernel does not support CPU real-time scheduler".
- Contract: Docker on cgroup v2 rejects these at create.
- Testability: pure if extracted (validation over the HostConfig JSON). Today it sits inside `create_from_api`, which is system.
- Property: create fails iff either field is non-zero. Generator: 0, ±1, i64 extremes, null, and absent fields.

### C-08 OomKillDisable not reported as discarded
- Files/functions: src/api.rs route `containers/create` warnings, `create_from_api`, src/inspect.rs `container`.
- Old: OomKillDisable=true gave no warning, and inspect returned `"OomKillDisable": null` even when it was set.
- New: the warning "Your kernel does not support OomKillDisable. OomKillDisable discarded." is added. When the field is present, `spec.oom_kill_disable = Some(false)`, so inspect shows false. Absent stays null.
- Contract: Docker cgroup v2 discards OomKillDisable with that warning and reports false.
- Testability: pure (JSON in → warnings/inspect value out) if the warning logic is extracted. The inspect part is pure given a Container.
- Property: warning present iff OomKillDisable==true. inspect value is null iff the field is absent, and false otherwise. Generator: absent, null, true, false, and a non-bool value.

### C-09 DeviceCgroupRules, DeviceRequests and Annotations dropped; GPU requests silently succeed
- Files/functions: src/api.rs `create_from_api`, src/inspect.rs `container`, src/runtime.rs `launch`.
- Old: inspect showed `DeviceCgroupRules: null`, `DeviceRequests: null` and no `Annotations`, whatever was requested. `--gpus all` started a container without a GPU.
- New: the fields are stored and echoed (null when empty). Annotations go in HostConfig.Annotations when non-empty. `launch` bails with "failed to discover GPU vendor from CDI: no known GPU vendor found" when there is no CDI vendor spec under /etc/cdi or /var/run/cdi. Otherwise it bails with "not supported".
- Contract: Docker keeps these for inspect and fails start when GPUs cannot be provided.
- Testability: the inspect shaping is pure. The CDI vendor scan is fs if the directories are injectable (they are hard-coded today). Start is system.
- Property: for any HostConfig, inspect round-trips these fields: empty→null, non-empty→same list/map. Generator: empty, single and multiple entries, and annotation keys with dots/slashes.

### C-10 IPAMConfig.LinkLocalIPs dropped
- Files/functions: src/api.rs `create_from_api` and the `networks/{id}/connect` route, src/network.rs `prepare_endpoint` / `configure_inside` / `Endpoint::state`, src/runtime.rs `restore`, src/container.rs.
- Old: link-local IPs from `--link-local-ip` or network connect were ignored.
- New: they are parsed (an invalid address errors with "invalid link-local address X"), added to the interface as v4 /16 or v6 /64, and persisted in EndpointState for restore.
- Contract: Docker adds the requested link-local addresses to the endpoint.
- Testability: the parsing in `prepare_endpoint` is pure-ish, because it needs a `Network` value but no system access. Applying the addresses is system.
- Property: `prepare_endpoint` succeeds iff every link_local string parses as an IpAddr. EndpointState.link_local round-trips to the same strings (canonical form). Generator: v4, v6, v6 with zone "%eth0" (rejected), and whitespace.

### C-11 Healthcheck StartInterval dropped
- Files/functions: src/health.rs `HealthConfig::from_json`, `merged_over`, `to_json`, src/swarm.rs `start_task`.
- Old: `{"StartInterval": 5000000000}` was lost on create, merge, inspect and swarm.
- New: the field is parsed, merged (`if self.start_interval > 0 {self} else {base}`) and serialized.
- Contract: Docker API HealthConfig.StartInterval must be kept.
- Testability: pure.
- Property: `from_json(to_json(h)) == h` for any HealthConfig with non-negative fields. The per-field merge rule is the same for all five durations. Generator: each field 0, 1, negative, i64::MAX, and Test = [], ["NONE"], or ["CMD", ...].

### C-12 Healthcheck to_json emits zero durations
- File/function: src/health.rs `HealthConfig::to_json`.
- Old: `{"Test":[...],"Interval":0,"Timeout":0,"Retries":0,"StartPeriod":0}` was always emitted.
- New: only non-zero fields are emitted: `for (k, n) in [...] { if n != 0 { v[k] = json!(n); } }`.
- Contract: Docker's Config.Healthcheck omits zero-valued durations (omitempty).
- Testability: pure.
- Property: the output keys are "Test" plus exactly the fields that are non-zero. Generator: all subsets of zero and non-zero fields.

### C-13 Explicit `HEALTHCHECK NONE` / `--no-healthcheck` dropped from the container config
- File/function: src/ops.rs `create` (healthcheck merge).
- Old: `.filter(|h| h.enabled())` removed a `{"Test":["NONE"]}` config, so inspect showed no Config.Healthcheck and the image's disabling was invisible. Docker shows `"Healthcheck":{"Test":["NONE"]}`.
- New: the filter is removed. Disabled checks are still skipped at runtime in shim.rs (`filter(|h| h.enabled())`, which was already present).
- Contract: Docker keeps an explicit NONE test in Config.Healthcheck.
- Testability: pure if the merge is extracted (`merged_over` plus an Option combine). Today it is inside `ops::create`, which is system.
- Property: the merged config is None iff both the user and the image configs are None. NONE survives the merge. Generator: user None/NONE/CMD × image None/NONE/CMD.

### Excluded (58c8163)
- src/cli.rs `cmd_network Connect`, runtime `restore`, swarm/cli `start_interval: 0`: field plumbing for the fixes above.

---------------------------------------------------------------------------------------------------

## cef2b45: Honor buildx attestation requests, all-tags push/pull, log details, image tree

### C-14 Provenance attestation attached unconditionally, ignoring `--provenance` (regression introduced in c5f901c)
- Files/functions: src/buildkit.rs `build_platform` (BuildOpts.provenance from `attest:provenance`), `pong` (LLB_CAPS advertises `exporter.image.attestations`), src/build.rs `build_with_output`, src/transfer.rs `seal_built_image(id, Option<&Provenance>)` / `provenance_attestation`, src/api.rs `build` (provenance: None).
- Old: every build, including `--provenance=false` and the classic `/build` API, got an index with a fixed mode=min SLSA attestation. buildx never sent attest attrs because the capability was not advertised.
- New: with no provenance requested, `seal_built_image` registers a plain manifest (`top = {mediaType: MT_OCI_MANIFEST, digest: mdesc.digest}`). `mode=max` adds `request.args` (build-arg:/label:/target).
- Contract: the Docker 29/BuildKit attestation must follow the request. `--provenance=false` yields a plain image manifest, and mode=max records the build args.
- Testability: the attr parsing is pure if extracted (`parse_provenance_attr(&str) -> Option<String>`, today inline in `build_platform`). The `request` JSON shaping is pure if extracted. `seal_built_image` is fs.
- Property: an attestation exists in the index iff provenance was requested. `request.args` is present iff mode=="max" and args are non-empty. The attr "mode=max,foo=bar" gives "max", and a missing mode gives "min". Generator: attr strings with mode first/last/absent, extra keys, "disabled=true" (provenance ignores disabled: a candidate residual bug), and empty values.

### C-15 Exporter response reports the image/index digest as `containerimage.config.digest`
- File/function: src/buildkit.rs `export`.
- Old: `resp.insert("containerimage.config.digest", shown)` was set to the index/manifest digest (`display_id`), not the config digest.
- New: the key is removed, and `containerimage.descriptor` = base64(JSON {mediaType (read from blob), digest, size}) is added.
- Contract: BuildKit's exporter response keys carry the correct meaning. buildx `--metadata-file` reads `containerimage.descriptor`, and a wrong config digest misleads clients.
- Testability: fs (blob store). Pure if the descriptor encoding is extracted.
- Property: base64-decoding `containerimage.descriptor` gives JSON whose digest == `containerimage.digest`, whose size == len(blob), and whose mediaType == the blob's mediaType. No key claims to be a config digest unless it equals the config's digest. Generator: index blobs and manifest blobs.

### C-16 Push with no tag pushes only `:latest` instead of every local tag (uncertain: the commit frames it as "add all-tags push")
- File/function: src/api.rs `image_routes` ("POST","push"), helper `names_tag_or_digest` (src/api.rs:1989).
- Old: `POST /images/foo/push` with no `tag` pushed only `foo` (latest).
- New: when the name has neither tag nor digest, every local tag of the repo is pushed, sorted and deduped.
- Contract: Engine API: "If no tag is provided, all tags of the given image that are present in the local image store are pushed" (`docker push -a`).
- Testability: `names_tag_or_digest` is pure. The tag-set selection is pure if extracted. The push itself is system.
- Property: `names_tag_or_digest(n)` is true iff n contains '@' or the last '/'-component contains ':'. So a registry port such as "localhost:5000/foo" gives false, and "localhost:5000/foo:1" gives true. The selected tags are exactly {t : "repo:t" in local tags}. Generator: names with and without registry host:port, digests, nested paths, and repos sharing a prefix ("foo" vs "foobar"; `rsplit_once(':')` compares the whole repo, which is fine).

### C-17 Pull with no tag pulls only `latest` instead of all tags (uncertain: framed as a feature)
- File/function: src/api.rs `image_create`.
- Old: `fromImage=foo` with an empty `tag` pulled `foo` (latest).
- New: when the tag is empty and the name has no tag/digest, the registry `list_tags` is used and each `foo:<t>` is pulled. A failed tag list gives 404.
- Contract: Engine API: "If empty when pulling an image, this causes all tags for the given image to be pulled" (`docker pull -a`).
- Testability: the decision is pure (`names_tag_or_digest`). The pull is system.
- Property: same as C-16 for the decision: all-tags mode iff the tag is empty and the name has neither tag nor digest.

### C-18 Push progress lines are not Docker status/id records
- File/function: src/api.rs `image_routes` ("POST","push"), inline mapping.
- Old: each captured line became `{"status": "abc123def456: Pushed"}`.
- New: `{"status":"Pushed","progressDetail":{},"id":"abc123def456"}` when the line matches `<12 hex>: Pushed|Layer already exists`. Otherwise `{"status": line}`.
- Contract: the Docker push JSON stream uses id/status records, which the CLI renders per layer.
- Testability: pure if extracted (`push_line_record(&str) -> Value`).
- Property: a line maps to an id record iff the prefix before ": " is exactly 12 hex chars and the status is one of the two words. Rendering an id record as "id: status" gives back the line. Generator: 11/12/13-char ids, uppercase hex, non-hex, other statuses, and extra ": " in the remainder.

### C-19 `tag` does not carry over the source name's descriptor
- Files/functions: src/image.rs new `copy_descriptors`, called from src/api.rs ("POST","tag") and src/cli.rs `Cmd::Tag`.
- Old: after `docker tag src:1 dst:1`, `dst:1` had no per-name descriptor (repos.descriptors). It fell back to the image-level descriptor, which could be another name's index digest. The displayed ID, RepoDigest and push behaviour of the new tag could therefore differ from the source name.
- New: the source tagged-key's (descriptor, manifest_descriptor) is copied to the target key.
- Contract: in Docker's containerd store, a new tag points at the same target descriptor as the source.
- Testability: fs (temp FDOCK_ROOT).
- Property: for any images, after tag(src→dst), `descriptor(dst) == descriptor(src)` and `display_id(dst) == display_id(src)`. Generator: sources with or without their own descriptor, multi-name images with differing descriptors, and digest references.

### C-20 Partly-present multi-platform index pushed as a regenerated full index; no fallback notice
- File/function: src/transfer.rs `push_to` (`variants.len() > 1 && !image::has_named_descriptor(name)`), `push_index_fallback` (removed early return for variants>1), src/image.rs `has_named_descriptor`.
- Old: if the name had several local variants, push always rebuilt an index from them, even when the name carried a specific original index (only partly present). `push_index_fallback` returned None, so the API emitted no aux fallback notice.
- New: a name with its own descriptor takes the single-image path, which pushes the host-platform manifest and emits the fallback aux.
- Contract: Docker 29 pushes the host-platform manifest with the "not all platforms available" notice when the original index is incomplete.
- Testability: system (registry). The path choice is pure if extracted (variants count, has_named_descriptor, complete_index).
- Property: an index is pushed only if every index entry is locally present (or is a covered attestation). Otherwise exactly one manifest is pushed and the aux is emitted. Generator: indexes with k of n platforms present, k ∈ {0, 1, n-1, n}.

### C-21 `logs --details` ignored and json-file never records log-opt attrs
- Files/functions: src/cli.rs `cmd_logs` and `dispatch` (`Cmd::Logs { .. }` used to discard `details`), src/api.rs `stream_logs` (query `details`), src/logs.rs `LogWriter::with_attrs` / `write` / `parse_line` / `read`, src/shim.rs `supervise`, and src/logdrivers.rs `extra_attrs` (moved from cloud.rs).
- Old: `fdock logs --details c` and `GET /containers/c/logs?details=1` printed plain lines. json-file records lacked `"attrs"` even with `--log-opt labels=a`/`env=...`.
- New: records carry `"attrs":{...}`. With details, each line is prefixed with `k1=v1,k2=v2 ` (after the timestamp when both are set).
- Contract: Docker json-file stores attrs selected by the labels/env (and regex) log options, and `--details` prints them.
- Testability: fs (LogWriter on a temp file; an existing unit test does this). `extra_attrs` is pure given a Container value.
- Property: for any attrs map and line, writing then reading with details gives "<attrs joined k=v by ','> <line>". The record stays valid JSON. Empty attrs leave the format unchanged except for a leading " " when details is set. Docker prints a lone space in that case too (uncertain). Generator: keys/values containing ',', '=', quotes, unicode, and empty strings. With timestamps on and off. Note that ',' or '=' inside values make the output ambiguous, as in Docker.

### Excluded (cef2b45)
- Feature: `manifests=1` per-manifest summaries (`manifest_summaries`, images --tree). Uncertain: the API param existed but fdock never implemented it, and the commit calls it "add".
- Feature: BuildKit `ListenBuildHistory`, `record_history`, `descriptor_msg`, and the containerd Content Info/Read service (new RPCs).
- Feature: `Registry::list_tags` (new helper for C-17).
- Refactor: `extra_attrs` moved from logdrivers/cloud.rs to logdrivers.rs (made pub), with no behaviour change. Swarm `details: false` field init.

---------------------------------------------------------------------------------------------------

## 65b7267: Keep every platform's manifest and the repo digest when loading an index

### C-22 Multi-platform load keeps only the default platform's original manifest
- File/function: src/transfer.rs `load_index_variants`.
- Old: for an index with several local platforms, only the default image got its original manifest and descriptor. The other variants had none, so save regenerated their manifests and wrote a different index. The image digest/ID then changed after a load→save→load round trip, and the name's annotations were lost.
- New: per variant, `image::store_blob(<manifest bytes>)` and `image::set_descriptors(&id, None, e.clone(), m.clone(), Replace)`.
- Contract: `docker save`/`load` round trips keep the index and manifest digests.
- Testability: fs.
- Property: `save(load(A))` index manifests digests == A's for any multi-platform archive, and the load is idempotent. Generator: 2..n platforms, variants (arm/v7, arm64/v8), and some platforms missing blobs.

### C-23 `containerd.io/distribution.source.*` annotation ignored on load (RepoDigests lost)
- File/function: src/transfer.rs `load_index_descriptors`.
- Old: a loaded image had empty RepoDigests even when the index entry carried `containerd.io/distribution.source.docker.io: library/alpine`. Identity.Pull and the pinned FROM digest were missing.
- New: for each such annotation, `register(cfg, Some("<familiar(registry/repo)>@<entry digest>"))`.
- Contract: Docker records the repo digest from the distribution-source annotation, so RepoDigests survive a load.
- Testability: fs. The annotation-to-repo-digest mapping is pure if extracted (`repo_digests_from_annotations(&Value) -> Vec<String>`).
- Property: for every annotation key `containerd.io/distribution.source.<reg>` with value `<repo>`, RepoDigests contains `familiar(<reg>/<repo>)@<digest>`, and no others are added. Generator: docker.io / ghcr.io / host:port registries, library/ repos, multiple sources, and non-string values.

---------------------------------------------------------------------------------------------------

## 30e1f98: Generate SBOM attestations for --sbom builds
No bug fixes. Everything here is excluded:
- Feature: src/sbom.rs (new), `BuildOpts.sbom`, the `attest:sbom` attr parsing, SBOM layers in `provenance_attestation`, the scan step in `build_with_output`, and main.rs `mod sbom`. Uncertain: buildx's attest:sbom was "ignored" before, but the output was missing rather than wrong, and the capability is wholly new.
- Feature-support: src/image.rs `Image::listed` hides images whose tags are all `fdock-internal/` (a prefix introduced by this commit).
- Refactor: `Provenance.mode: String → Option<String>`. The provenance statement is emitted only if mode is Some, so the old behaviour is unchanged when SBOM is absent.

---------------------------------------------------------------------------------------------------

## e9ee864: Match Docker on one-shot stats, filtered system df and container changes

### C-24 One-shot stats JSON shape differs from Docker
- File/function: src/api.rs `stats_json`.
- Old: `os_type`, `num_procs` and `storage_stats` were missing. `precpu_stats` lacked usage_in_kernel/usermode and throttling_data. It always had `system_cpu_usage: 0` and `online_cpus` even with no previous sample.
- New: those fields are added. `system_cpu_usage`/`online_cpus` are set in precpu only `if pre_sys > 0`.
- Contract: the Docker Engine stats response shape: precpu system usage and CPU count are omitted for the first sample.
- Testability: system as written (`cgroup::stats`, /proc). The JSON shaping is pure if extracted (`stats_value(raw: CgStats, pre, sys, ncpu, rx, tx)`).
- Property: precpu has system_cpu_usage iff a previous sample with sys>0 exists. The key set of the stats JSON equals Docker's key set for both the first and later samples. Generator: pre None / Some with 0 / Some with >0.

### C-25 system df ignores the `type` filter
- File/function: src/api.rs route ("GET",["system","df"]).
- Old: `?type=volume` still returned Images, Containers and BuildCache, and computed everything.
- New: only the requested sections (image/container/volume/build-cache) are present, or all when no type is given. The *Usage sections follow from the present sections.
- Contract: Engine API `/system/df?type=` limits the response to those object types.
- Testability: pure if the section selection is extracted. `df_usage` is pure.
- Property: the top-level keys are exactly the union over the requested types (all when none), and the *Usage keys correspond one-to-one with them. Generator: every subset of the 4 types, duplicates, and unknown type strings.

### C-26 system df usage summaries emit zero Reclaimable and lack ActiveCount for containers/volumes
- File/function: src/api.rs `df_usage` (src/api.rs:2441).
- Old: `Reclaimable: 0` was always present. ActiveCount was emitted only for images, never for containers (running count) or volumes (RefCount>0).
- New: `usage(items, active, reclaimable, total)`. ActiveCount appears iff >0 and Reclaimable iff >0, for all sections.
- Contract: Docker (API ≥1.52) omits zero ActiveCount/Reclaimable and reports ActiveCount for containers and volumes.
- Testability: pure (`df_usage(&mut Value)`).
- Property: for any df JSON, each *Usage is `{}` iff its items are empty. TotalCount == len and TotalSize == sum. ActiveCount is present iff some active item exists, with value == count active. Reclaimable is present iff >0, and 0 ≤ Reclaimable ≤ TotalSize for containers/volumes/cache. Generator: empty lists, all-running/none-running containers, volumes with RefCount 0/1, images with Containers 0/null/n, SharedSize > Size (handled by saturating_sub).

### C-27 system df container entries include ImageManifestDescriptor
- File/function: src/api.rs route ("GET",["system","df"]).
- Old: each container entry was the full `container_summary`, including `ImageManifestDescriptor`.
- New: that key is removed.
- Contract: Docker's df container entries have no manifest descriptor.
- Testability: pure if extracted. Today it is inline over `container_summary`, which is pure given a Container.
- Property: for every df container entry, the key set == the container list summary key set minus ImageManifestDescriptor, plus SizeRw/SizeRootFs.

### C-28 Container changes unsorted and serialized with Kind before Path
- File/function: src/api.rs route ("GET",["containers",id,"changes"]). The walk itself is `changes` in api.rs.
- Old: entries came out in DFS read_dir order (filesystem-dependent), and serde_json (no preserve_order) serialized `{"Kind":1,"Path":"/x"}`.
- New: entries are sorted by Path and hand-serialized as `{"Path":..,"Kind":..}`.
- Contract: Docker returns changes sorted by path, with Path before Kind.
- Testability: fs for `changes` (upper dir plus image layers). Sorting and serialization are pure if extracted.
- Property: the output is sorted by Path, every parent dir precedes its children, the output is a permutation of the input change set, and each JSON object's first key is "Path". Generator: random trees with names that sort differently bytewise and by DFS (e.g. "a/b" vs "a-b", "a.b"), unicode, and deep nesting.

---------------------------------------------------------------------------------------------------

## 2d37909: Pick bridge subnets that do not overlap host routes

### C-29 Default bridge always uses 10.88.0.0/16, even when the host already routes it
- File/function: src/network.rs `default_bridge` / new `default_bridge_subnet`, `route_subnets`, `host_route_subnets`, `free_bridge_subnet`.
- Old: subnet = env or "10.88.0.0/16" and gateway "10.88.0.1", unconditionally. Nested fdock on an fdock bridge therefore conflicted with eth0's 10.88/16, and its containers lost the gateway, DNS and outside access.
- New: the first free `10.{88..=254}.0.0/16` not overlapping any non-default route from /proc/net/route (excluding fdock0) is chosen, persisted in networks/default-bridge-subnet, and the gateway is base+1.
- Contract: like Docker's default-address-pool behaviour, the bridge subnet must not overlap host routes.
- Testability: `route_subnets` and `free_bridge_subnet` are pure (a unit test exists). `default_bridge_subnet` is fs (net_root under FDOCK_ROOT).
- Properties:
  - The chosen subnet does not overlap any route subnet (except fdock0 and the default route).
  - It is the minimal such candidate in order, and None (fallback 10.88) iff all 167 candidates overlap.
  - The gateway lies inside the subnet.
  - `route_subnets` decodes the little-endian hex dest/mask into the correct dotted CIDR, and prefix = popcount(mask) (non-contiguous masks are not validated).
  - Generator: /proc/net/route text with masks /0, /8 (10.0.0.0/8 overlaps every candidate, forcing the fallback to the overlapping 10.88, a candidate residual bug), /16, /24, /32, malformed lines, a missing header, and the skip_iface present or absent.
  - Note: with the env override FDOCK_BRIDGE_SUBNET, the gateway still defaults to 10.88.0.1 regardless of the subnet (pre-existing, unchanged).

### C-30 Auto-allocated user bridge networks ignore host routes
- File/function: src/network.rs `create_local`.
- Old: `(89..=254).map(10.i.0.0/16).find(free)` checked only the existing fdock networks.
- New: `free_bridge_subnet(&used_or_routed)`, where used plus the host route subnets are both excluded.
- Contract: Docker's `network create` never auto-picks a pool overlapping a host route.
- Testability: pure via `free_bridge_subnet`. `create_local` is fs/system.
- Property: same as C-29 with used = networks ∪ routes. The overlay path is unchanged (it still ignores routes, consistent with Docker's swarm pool).

---------------------------------------------------------------------------------------------------

## Counts
- Bugs total: 30 (C-01 … C-30). 4 are marked uncertain: C-01, C-02, C-16 and C-17.
- By testability (each bug counted once, by where its core logic can be tested):
  - pure: 19. C-01*, C-05, C-06, C-07*, C-08*, C-09, C-11, C-12, C-13*, C-14*, C-16, C-17, C-18*, C-24*, C-25*, C-26, C-27*, C-29, C-30.
    - Directly callable today: parse_cpu_list, io_weight, HealthConfig::{from_json,to_json,merged_over}, names_tag_or_digest, df_usage, route_subnets, free_bridge_subnet, path_for_spec, and inspect::container (given a Container).
    - * = the logic is inline in a handler or system function and needs a small extraction (helper names are suggested in each entry).
  - fs: 7. C-02, C-15, C-19, C-21, C-22, C-23, C-28.
    - C-28's sort and serialization are pure if extracted.
  - system: 4. C-03, C-04, C-10, C-20.
    - C-03's path_for_spec and C-04's inspect value are pure sub-parts.
- Candidate residual bugs noticed (not fixed in these commits):
  - parse_cpu_list ignores reversed ranges, so they pass validation.
  - BlkioWeightDevice weights are not range-checked.
  - cgroup_parent with ".." is not validated.
  - attest:provenance "disabled=true" is not honoured.
  - A 10.0.0.0/8 host route forces the overlapping 10.88 fallback.
  - The FDOCK_BRIDGE_SUBNET override keeps gateway 10.88.0.1.
