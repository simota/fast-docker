//! Docker list and prune filters: one parser, one set of accepted keys and one
//! matcher per resource, used by both the CLI (`--filter k=v`) and the Engine
//! API (`?filters={"k":["v"]}`).
//!
//! Semantics follow moby's `filters.Args`:
//! - different keys must all match;
//! - several values of one key are alternatives, except `label` (and `label!`),
//!   where every pair must match (`MatchKVList`);
//! - an unknown key is rejected with `invalid filter '<key>'`.
//!
//! Lookups that need the stores (`before`/`since` containers, `ancestor` and
//! `before`/`since` images) are resolved once when a filter is compiled, so the
//! `matches` functions only look at the object in hand.

use crate::container::Container;
use crate::errdefs::invalid_parameter;
use crate::image::Image;
use crate::network::Network;
use crate::ops::VolumeMeta;
use anyhow::{anyhow, Result};
use serde_json::Value;
use std::collections::{BTreeMap, HashSet};

#[derive(Clone, Debug, Default, PartialEq)]
pub struct Filters {
    map: BTreeMap<String, Vec<String>>,
}

impl Filters {
    /// Parses repeated `--filter key=value` flags. A flag without `=` is a client
    /// error, as in the docker CLI.
    pub fn from_cli(args: &[String]) -> Result<Filters> {
        let mut f = Filters::default();
        for a in args {
            let (k, v) = a.split_once('=').ok_or_else(|| crate::cli::client_err("bad format of filter (expected name=value)"))?;
            f.add(&k.trim().to_lowercase(), v.trim());
        }
        Ok(f)
    }

    /// Parses the `filters` query parameter: `{"key":["v1","v2"]}` or the legacy
    /// `{"key":{"v1":true}}` form. An absent or empty parameter means no filters.
    pub fn from_query(raw: Option<&str>) -> Result<Filters> {
        let mut f = Filters::default();
        let raw = match raw.map(str::trim).filter(|s| !s.is_empty()) {
            Some(r) => r,
            None => return Ok(f),
        };
        let v: Value = serde_json::from_str(raw).map_err(|e| invalid_parameter(format!("invalid filter: {}", e)))?;
        let obj = v.as_object().ok_or_else(|| invalid_parameter("invalid filter: expected a JSON object"))?;
        for (k, val) in obj {
            f.map.entry(k.clone()).or_default();
            match val {
                Value::Array(a) => a.iter().filter_map(Value::as_str).for_each(|x| f.add(k, x)),
                Value::Object(m) => m.iter().filter(|(_, b)| b.as_bool().unwrap_or(false)).for_each(|(x, _)| f.add(k, x)),
                _ => return Err(invalid_parameter(format!("invalid filter: values of '{}' must be a list", k))),
            }
        }
        Ok(f)
    }

    pub fn add(&mut self, key: &str, value: &str) {
        self.map.entry(key.to_string()).or_default().push(value.to_string());
    }

    pub fn contains(&self, key: &str) -> bool {
        self.map.contains_key(key)
    }

    pub fn values(&self, key: &str) -> &[String] {
        self.map.get(key).map(Vec::as_slice).unwrap_or(&[])
    }

    pub fn keys(&self) -> impl Iterator<Item = &str> {
        self.map.keys().map(String::as_str)
    }

    /// The plain map form used by the swarm endpoints, which match their own keys.
    pub fn to_hash_map(&self) -> std::collections::HashMap<String, Vec<String>> {
        self.map.iter().map(|(k, v)| (k.clone(), v.clone())).collect()
    }

    /// Rejects keys a resource does not support.
    pub fn validate(&self, accepted: &[&str]) -> Result<()> {
        match self.map.keys().find(|k| !accepted.contains(&k.as_str())) {
            Some(k) => Err(invalid_parameter(format!("invalid filter '{}'", k))),
            None => Ok(()),
        }
    }

    /// True when the key is absent, or any of its values satisfies `pred`.
    pub fn any(&self, key: &str, pred: impl Fn(&str) -> bool) -> bool {
        match self.map.get(key) {
            None => true,
            Some(vs) => vs.is_empty() || vs.iter().any(|v| pred(v)),
        }
    }

    /// `label` semantics: every `k` / `k=v` value must be present on `labels`.
    pub fn labels_match(&self, labels: &BTreeMap<String, String>) -> bool {
        self.values("label").iter().all(|l| label_present(labels, l)) && self.values("label!").iter().all(|l| !label_present(labels, l))
    }

    /// A boolean filter (`true`/`1`/`false`/`0`); `None` when absent.
    pub fn bool_value(&self, key: &str) -> Result<Option<bool>> {
        let mut out = None;
        for v in self.values(key) {
            out = Some(match v.as_str() {
                "true" | "1" => true,
                "false" | "0" => false,
                _ => return Err(invalid_parameter(format!("invalid filter '{}={}'", key, v))),
            });
        }
        Ok(out)
    }
}

fn label_present(labels: &BTreeMap<String, String>, filter: &str) -> bool {
    match filter.split_once('=') {
        Some((k, v)) => labels.get(k).is_some_and(|x| x == v),
        None => labels.contains_key(filter),
    }
}

/// Combined `before` / `since` bounds: every reference is resolved and all must
/// hold, so `before` keeps the earliest time and `since` the latest, whatever
/// the order of the values.
fn time_bounds(f: &Filters, created_of: &impl Fn(&str) -> Result<i128>) -> Result<(Option<i128>, Option<i128>)> {
    let times = |key: &str| f.values(key).iter().map(|v| created_of(v)).collect::<Result<Vec<i128>>>();
    Ok((times("before")?.into_iter().min(), times("since")?.into_iter().max()))
}

fn name_match(pattern: &str, name: &str) -> bool {
    pattern == name || crate::util::filter_regex_match(pattern, name)
}

// ---------------------------------------------------------------- containers

pub const CONTAINER_KEYS: [&str; 15] = ["ancestor", "before", "expose", "exited", "health", "id", "isolation", "is-task", "label", "name", "network", "publish", "since", "status", "volume"];
pub const CONTAINER_STATES: [&str; 7] = ["created", "restarting", "running", "removing", "paused", "exited", "dead"];
const HEALTH_STATES: [&str; 4] = ["starting", "healthy", "unhealthy", "none"];

/// A validated container filter with its store lookups already resolved.
#[derive(Debug, Default)]
pub struct ContainerFilter {
    f: Filters,
    /// Created time of the `before` / `since` containers.
    before: Option<i128>,
    since: Option<i128>,
    /// Each `ancestor` value with the image ID it resolves to, if any.
    ancestors: Vec<(String, Option<String>)>,
    exited: Vec<i32>,
    is_task: Option<bool>,
}

impl ContainerFilter {
    pub fn compile(f: Filters) -> Result<ContainerFilter> {
        Self::compile_with(f, |n| crate::container::find(n).map(|c| c.created), |i| crate::image::resolve(i).ok().flatten())
    }

    /// `created_of` returns a container's creation time (or its not-found
    /// error); `image_id_of` resolves an image reference.
    pub fn compile_with(f: Filters, created_of: impl Fn(&str) -> Result<i128>, image_id_of: impl Fn(&str) -> Option<String>) -> Result<ContainerFilter> {
        f.validate(&CONTAINER_KEYS)?;
        for s in f.values("status") {
            if !CONTAINER_STATES.contains(&s.as_str()) {
                return Err(invalid_parameter(format!("invalid filter 'status={}'", s)));
            }
        }
        for h in f.values("health") {
            if !HEALTH_STATES.contains(&h.as_str()) {
                return Err(invalid_parameter(format!("Unrecognised filter value for health: {}", h)));
            }
        }
        let exited = f.values("exited").iter().map(|v| v.parse::<i32>().map_err(|_| invalid_parameter(format!("strconv.Atoi: parsing {:?}: invalid syntax", v)))).collect::<Result<_>>()?;
        let is_task = f.bool_value("is-task").map_err(|_| invalid_parameter(format!("invalid filter 'is-task={}'", f.values("is-task").join(","))))?;
        let (before, since) = time_bounds(&f, &created_of)?;
        let ancestors = f.values("ancestor").iter().map(|a| (a.clone(), image_id_of(a))).collect();
        Ok(ContainerFilter { before, since, ancestors, exited, is_task, f })
    }

    /// The `label=k=v` clauses: every matching container has all of these
    /// labels (each `label` value must be present), so listings can start
    /// from the containers that have them.
    pub fn required_labels(&self) -> Vec<(String, String)> {
        self.f.values("label").iter().filter_map(|l| l.split_once('=')).map(|(k, v)| (k.to_string(), v.to_string())).collect()
    }

    /// Containers to test with [`Self::matches`]: every container that can
    /// match (with `all`; otherwise every one that can be running or
    /// restarting), loading as few as the filter allows.
    pub fn candidates(&self, all: bool) -> anyhow::Result<Vec<Container>> {
        self.candidates_in(&crate::container::containers_root(), all)
    }

    /// The containers [`ContainerFilter::matches`] still has to check: those a
    /// required label selects through the store index, or else every container
    /// (`all`) or the running and restarting ones. Without `all` the label
    /// path is limited the same way, so `ps --filter label=...` lists no
    /// stopped containers.
    pub fn candidates_in(&self, root: &std::path::Path, all: bool) -> anyhow::Result<Vec<Container>> {
        let labels = self.required_labels();
        if !labels.is_empty() {
            let list = crate::container::list_labeled_in(root, &labels)?;
            return Ok(if all { list } else { list.into_iter().filter(Container::live).collect() });
        }
        if all {
            crate::container::list_all_in(root)
        } else {
            crate::container::list_live_in(root)
        }
    }

    pub fn matches(&self, c: &Container) -> bool {
        let f = &self.f;
        f.any("status", |v| c.state.status == v || (v == "paused" && c.state.paused))
            && f.any("name", |v| name_match(v, &c.name) || name_match(v, &format!("/{}", c.name)))
            && f.any("id", |v| c.id.starts_with(v))
            && f.labels_match(&c.spec.labels)
            && (self.ancestors.is_empty() || self.ancestors.iter().any(|(r, id)| c.spec.image == *r || c.spec.image_id.contains(r.as_str()) || id.as_deref() == Some(c.spec.image_id.as_str())))
            && (self.exited.is_empty() || (c.state.status == "exited" && self.exited.contains(&c.state.exit_code)))
            && f.any("network", |v| c.on_network(v))
            && f.any("volume", |v| c.spec.mounts.iter().any(|m| m.name == v || m.destination == v))
            && f.any("health", |v| if c.state.health.is_empty() { v == "none" } else { c.state.health == v })
            && f.any("isolation", |v| v == "default")
            && self.is_task.is_none_or(|want| want == c.spec.labels.contains_key("com.docker.swarm.task.id"))
            && f.any("publish", |v| c.spec.ports.iter().any(|p| port_match(v, p.container_port, &p.proto)))
            && f.any("expose", |v| exposed_ports(c).any(|(port, proto)| port_match(v, port, &proto)))
            && self.before.is_none_or(|t| c.created < t)
            && self.since.is_none_or(|t| c.created > t)
    }
}

fn exposed_ports(c: &Container) -> impl Iterator<Item = (u16, String)> + '_ {
    let exposed = c.spec.exposed_ports.iter().filter_map(|e| {
        let (p, proto) = e.split_once('/').unwrap_or((e, "tcp"));
        Some((p.parse().ok()?, proto.to_string()))
    });
    exposed.chain(c.spec.ports.iter().map(|p| (p.container_port, p.proto.clone())))
}

/// `80`, `80/udp`, `8000-8080` or `8000-8080/tcp` against one port.
fn port_match(filter: &str, port: u16, proto: &str) -> bool {
    let (range, want_proto) = filter.split_once('/').unwrap_or((filter, "tcp"));
    let (lo, hi) = range.split_once('-').unwrap_or((range, range));
    match (lo.parse::<u16>(), hi.parse::<u16>()) {
        (Ok(lo), Ok(hi)) => (lo..=hi).contains(&port) && want_proto == proto,
        _ => false,
    }
}

// ---------------------------------------------------------------- images

pub const IMAGE_KEYS: [&str; 6] = ["before", "dangling", "label", "reference", "since", "until"];

#[derive(Debug, Default)]
pub struct ImageFilter {
    f: Filters,
    dangling: Option<bool>,
    before: Option<i128>,
    since: Option<i128>,
    until: Option<i128>,
}

impl ImageFilter {
    pub fn compile(f: Filters) -> Result<ImageFilter> {
        Self::compile_with(f, |r| {
            let id = crate::image::resolve(r)?.ok_or_else(|| anyhow!("No such image: {}", r))?;
            Ok(crate::image::load(&id)?.created_nanos())
        })
    }

    /// `created_of` returns an image's creation time for `before` / `since`.
    pub fn compile_with(f: Filters, created_of: impl Fn(&str) -> Result<i128>) -> Result<ImageFilter> {
        f.validate(&IMAGE_KEYS)?;
        let dangling = f.bool_value("dangling")?;
        let (before, since) = time_bounds(&f, &created_of)?;
        let until = f.values("until").last().map(|u| crate::events::parse_time(u).ok_or_else(|| invalid_parameter(format!("invalid filter 'until={}'", u)))).transpose()?;
        Ok(ImageFilter { dangling, before, since, until, f })
    }

    pub fn matches(&self, i: &Image) -> bool {
        let created = i.created_nanos();
        (self.dangling != Some(true) || i.dangling())
            && (!self.f.contains("reference") || i.tags.iter().any(|t| self.reference_match(t)))
            && self.f.labels_match(&i.config.config.labels.clone().unwrap_or_default())
            && self.before.is_none_or(|t| created < t)
            && self.since.is_none_or(|t| created > t)
            && self.until.is_none_or(|t| created < t)
    }

    /// Whether `name` (a tag, or the repository part of a digest reference)
    /// is selected by the `reference` filter; true without one.
    pub fn reference_match(&self, name: &str) -> bool {
        self.f.any("reference", |r| crate::build::glob_match(r, name) || crate::build::glob_match(&format!("{}:*", r), name))
    }

    pub fn has_reference(&self) -> bool {
        self.f.contains("reference")
    }
}

// ---------------------------------------------------------------- networks

pub const NETWORK_KEYS: [&str; 7] = ["dangling", "driver", "id", "label", "name", "scope", "type"];

/// Networks a user can remove: not the default bridge, `host` or `none`.
pub fn network_is_custom(n: &Network) -> bool {
    n.is_user_defined() && n.name != "host" && n.name != "none"
}

#[derive(Debug, Default)]
pub struct NetworkFilter {
    f: Filters,
    dangling: Option<bool>,
}

impl NetworkFilter {
    pub fn compile(f: Filters) -> Result<NetworkFilter> {
        f.validate(&NETWORK_KEYS)?;
        for t in f.values("type") {
            if t != "custom" && t != "builtin" {
                return Err(invalid_parameter(format!("invalid filter: 'type'='{}'", t)));
            }
        }
        Ok(NetworkFilter { dangling: f.bool_value("dangling")?, f })
    }

    /// Whether [`Self::matches`] reads `used` (only the `dangling` filter does).
    pub fn needs_used(&self) -> bool {
        self.dangling.is_some()
    }

    /// `used` holds the names of networks some container is attached to.
    pub fn matches(&self, n: &Network, used: &HashSet<String>) -> bool {
        let f = &self.f;
        f.any("driver", |v| n.driver == v)
            && f.any("id", |v| n.id.starts_with(v))
            && f.any("name", |v| name_match(v, &n.name))
            && f.any("scope", |v| n.scope() == v)
            && f.any("type", |v| (v == "custom") == network_is_custom(n))
            && self.dangling.is_none_or(|d| d == (network_is_custom(n) && !used.contains(&n.name)))
            && f.labels_match(&n.labels)
    }
}

// ---------------------------------------------------------------- volumes

pub const VOLUME_KEYS: [&str; 4] = ["dangling", "driver", "label", "name"];

#[derive(Debug, Default)]
pub struct VolumeFilter {
    f: Filters,
    dangling: Option<bool>,
}

impl VolumeFilter {
    pub fn compile(f: Filters) -> Result<VolumeFilter> {
        f.validate(&VOLUME_KEYS)?;
        Ok(VolumeFilter { dangling: f.bool_value("dangling")?, f })
    }

    pub fn needs_used(&self) -> bool {
        self.dangling.is_some()
    }

    /// `in_use` tells whether a container references the volume.
    pub fn matches(&self, v: &VolumeMeta, in_use: impl Fn(&str) -> bool) -> bool {
        let f = &self.f;
        f.any("name", |x| name_match(x, &v.name)) && f.any("driver", |x| v.driver == x) && f.labels_match(&v.labels) && self.dangling.is_none_or(|d| d != in_use(&v.name))
    }
}

// ---------------------------------------------------------------- prune

/// The filters prune endpoints accept: `label`, `label!` and, except for volumes, `until`.
#[derive(Debug, Default)]
pub struct PruneFilter {
    f: Filters,
    until: Option<i128>,
}

pub const PRUNE_KEYS: [&str; 3] = ["label", "label!", "until"];

impl PruneFilter {
    /// `extra` lists resource-specific keys the caller interprets itself
    /// (`dangling` for images, `all` for volumes).
    pub fn compile(f: Filters, extra: &[&str]) -> Result<PruneFilter> {
        let volumes = extra.contains(&"all");
        let accepted: Vec<&str> = PRUNE_KEYS.iter().chain(extra).copied().filter(|k| !(volumes && *k == "until")).collect();
        f.validate(&accepted)?;
        let until = f.values("until").last().map(|u| crate::events::parse_time(u).ok_or_else(|| invalid_parameter(format!("invalid filter 'until={}'", u)))).transpose()?;
        Ok(PruneFilter { f, until })
    }

    pub fn filters(&self) -> &Filters {
        &self.f
    }

    pub fn labels_match(&self, labels: &BTreeMap<String, String>) -> bool {
        self.f.labels_match(labels)
    }

    pub fn matches(&self, labels: &BTreeMap<String, String>, created: i128) -> bool {
        self.labels_match(labels) && self.until.is_none_or(|u| created < u)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::container::{Container, Mount, PortBinding};

    fn cli(args: &[&str]) -> Filters {
        Filters::from_cli(&args.iter().map(|s| s.to_string()).collect::<Vec<_>>()).unwrap()
    }

    fn ctr(name: &str, status: &str, exit: i32, labels: &[(&str, &str)]) -> Container {
        let mut c = Container { id: format!("{}0123456789", name), name: name.into(), created: 100, ..Default::default() };
        c.state.status = status.into();
        c.state.exit_code = exit;
        c.spec.network = "bridge".into();
        c.spec.image = "alpine".into();
        c.spec.image_id = "sha256:aaaa".into();
        c.spec.labels = labels.iter().map(|(k, v)| (k.to_string(), v.to_string())).collect();
        c
    }

    fn cfilter(f: Filters) -> Result<ContainerFilter> {
        ContainerFilter::compile_with(f, |n| if n == "old" { Ok(50) } else { Err(anyhow!("No such container: {}", n)) }, |i| (i == "alpine:latest").then(|| "sha256:aaaa".to_string()))
    }

    fn names(f: &ContainerFilter, cs: &[Container]) -> Vec<String> {
        cs.iter().filter(|c| f.matches(c)).map(|c| c.name.clone()).collect()
    }

    #[test]
    fn cli_and_api_forms_parse_to_the_same_filters() {
        let a = cli(&["label=app=x", "status=running", "label=tier"]);
        let b = Filters::from_query(Some(r#"{"label":["app=x","tier"],"status":{"running":true}}"#)).unwrap();
        assert_eq!(a, b);
        assert_eq!(Filters::from_query(None).unwrap(), Filters::default());
        assert_eq!(Filters::from_query(Some("")).unwrap(), Filters::default());
        assert!(Filters::from_query(Some("{bad")).unwrap_err().downcast_ref::<crate::errdefs::InvalidParameter>().is_some());
        assert_eq!(Filters::from_cli(&["nokey".into()]).unwrap_err().to_string(), "bad format of filter (expected name=value)");
    }

    #[test]
    fn values_of_one_key_are_alternatives_except_labels() {
        let cs = [ctr("a", "running", 0, &[("app", "x"), ("tier", "web")]), ctr("b", "exited", 0, &[("app", "x"), ("tier", "db")]), ctr("c", "created", 0, &[])];
        assert_eq!(names(&cfilter(cli(&["status=running", "status=exited"])).unwrap(), &cs), ["a", "b"]);
        assert_eq!(names(&cfilter(cli(&["label=app=x", "label=tier=web"])).unwrap(), &cs), ["a"]);
        assert_eq!(names(&cfilter(cli(&["label=app", "status=exited"])).unwrap(), &cs), ["b"]);
    }

    #[test]
    fn container_keys_and_values_are_validated() {
        let err = |args: &[&str]| cfilter(cli(args)).unwrap_err().to_string();
        assert_eq!(err(&["bogus=1"]), "invalid filter 'bogus'");
        assert_eq!(err(&["status=bogus"]), "invalid filter 'status=bogus'");
        assert_eq!(err(&["exited=x"]), "strconv.Atoi: parsing \"x\": invalid syntax");
        assert_eq!(err(&["before=missing"]), "No such container: missing");
        assert!(cfilter(cli(&["bogus=1"])).unwrap_err().downcast_ref::<crate::errdefs::InvalidParameter>().is_some());
    }

    #[test]
    fn exited_needs_an_exited_container() {
        let cs = [ctr("a", "created", 0, &[]), ctr("b", "exited", 0, &[]), ctr("c", "exited", 1, &[])];
        assert_eq!(names(&cfilter(cli(&["exited=0"])).unwrap(), &cs), ["b"]);
        assert_eq!(names(&cfilter(cli(&["exited=0", "exited=1"])).unwrap(), &cs), ["b", "c"]);
    }

    #[test]
    fn ancestor_resolves_references() {
        let mut other = ctr("o", "running", 0, &[]);
        other.spec.image = "busybox".into();
        other.spec.image_id = "sha256:bbbb".into();
        let cs = [ctr("a", "running", 0, &[]), other];
        assert_eq!(names(&cfilter(cli(&["ancestor=alpine:latest"])).unwrap(), &cs), ["a"]);
        assert_eq!(names(&cfilter(cli(&["ancestor=busybox"])).unwrap(), &cs), ["o"]);
        assert_eq!(names(&cfilter(cli(&["ancestor=bbbb"])).unwrap(), &cs), ["o"]);
    }

    #[test]
    fn before_since_name_health_ports_volumes() {
        let mut new = ctr("new", "running", 0, &[]);
        new.created = 200;
        new.state.health = "healthy".into();
        new.spec.ports = vec![PortBinding { host_port: 8080, container_port: 80, proto: "tcp".into(), ..Default::default() }];
        new.spec.exposed_ports = vec!["53/udp".into()];
        new.spec.mounts = vec![Mount { kind: "volume".into(), name: "data".into(), destination: "/data".into(), ..Default::default() }];
        let mut older = ctr("older", "running", 0, &[]);
        older.created = 10;
        let cs = [new, older];
        assert_eq!(names(&cfilter(cli(&["since=old"])).unwrap(), &cs), ["new"]);
        assert_eq!(names(&cfilter(cli(&["before=old"])).unwrap(), &cs), ["older"]);
        assert_eq!(names(&cfilter(cli(&["name=^ne"])).unwrap(), &cs), ["new"]);
        assert_eq!(names(&cfilter(cli(&["name=/older"])).unwrap(), &cs), ["older"]);
        assert_eq!(names(&cfilter(cli(&["health=healthy"])).unwrap(), &cs), ["new"]);
        assert_eq!(names(&cfilter(cli(&["health=none"])).unwrap(), &cs), ["older"]);
        assert_eq!(names(&cfilter(cli(&["publish=80"])).unwrap(), &cs), ["new"]);
        assert_eq!(names(&cfilter(cli(&["publish=8080"])).unwrap(), &cs), Vec::<String>::new());
        assert_eq!(names(&cfilter(cli(&["expose=50-60/udp"])).unwrap(), &cs), ["new"]);
        assert_eq!(names(&cfilter(cli(&["expose=80/tcp"])).unwrap(), &cs), ["new"]);
        assert_eq!(names(&cfilter(cli(&["volume=data"])).unwrap(), &cs), ["new"]);
        assert_eq!(names(&cfilter(cli(&["volume=/data"])).unwrap(), &cs), ["new"]);
    }

    fn net(name: &str, labels: &[(&str, &str)]) -> Network {
        let mut n: Network = serde_json::from_value(serde_json::json!({"id": format!("{}id", name), "name": name, "driver": "bridge", "bridge": "", "subnet": "", "gateway": "", "created": 0})).unwrap();
        n.labels = labels.iter().map(|(k, v)| (k.to_string(), v.to_string())).collect();
        n
    }

    #[test]
    fn network_filters() {
        let nets = [net(crate::network::DEFAULT_NETWORK, &[]), net("host", &[]), net("prod", &[("env", "prod")]), net("dev", &[("env", "dev")])];
        let used: HashSet<String> = ["dev".to_string()].into();
        let pick = |args: &[&str]| -> Vec<String> {
            let f = NetworkFilter::compile(cli(args)).unwrap();
            nets.iter().filter(|n| f.matches(n, &used)).map(|n| n.name.clone()).collect()
        };
        assert_eq!(pick(&["label=env=prod"]), ["prod"]);
        assert_eq!(pick(&["label=env"]), ["prod", "dev"]);
        assert_eq!(pick(&["type=custom"]), ["prod", "dev"]);
        assert_eq!(pick(&["type=builtin"]), [crate::network::DEFAULT_NETWORK, "host"]);
        assert_eq!(pick(&["dangling=true"]), ["prod"]);
        assert_eq!(NetworkFilter::compile(cli(&["bogus=1"])).unwrap_err().to_string(), "invalid filter 'bogus'");
    }

    #[test]
    fn volume_filters() {
        let vol = |name: &str, env: &str| VolumeMeta { name: name.into(), driver: "local".into(), labels: [("env".to_string(), env.to_string())].into(), ..Default::default() };
        let vols = [vol("a", "prod"), vol("b", "dev")];
        let pick = |args: &[&str]| -> Vec<String> {
            let f = VolumeFilter::compile(cli(args)).unwrap();
            vols.iter().filter(|v| f.matches(v, |n| n == "b")).map(|v| v.name.clone()).collect()
        };
        assert_eq!(pick(&["label=env=prod"]), ["a"]);
        assert_eq!(pick(&["label=env=prod", "label=env=dev"]), Vec::<String>::new());
        assert_eq!(pick(&["dangling=false"]), ["b"]);
        assert_eq!(pick(&["dangling=1"]), ["a"]);
        assert_eq!(VolumeFilter::compile(cli(&["dangling=maybe"])).unwrap_err().to_string(), "invalid filter 'dangling=maybe'");
    }

    fn clone_based_image_match(filter: &ImageFilter, image: &Image) -> bool {
        let created = image.created_nanos();
        (filter.dangling != Some(true) || image.dangling())
            && (!filter.f.contains("reference") || image.tags.iter().any(|tag| filter.reference_match(tag)))
            && filter.f.labels_match(&image.config.config.labels.clone().unwrap_or_default())
            && filter.before.is_none_or(|time| created < time)
            && filter.since.is_none_or(|time| created > time)
            && filter.until.is_none_or(|time| created < time)
    }

    #[test]
    fn image_label_borrow_matches_clone_based_filter() {
        let small: BTreeMap<String, String> = [("environment", "production"), ("team", "日本語-café"), ("空", "値"), ("empty", "")]
            .into_iter().map(|(key, value)| (key.into(), value.into())).collect();
        let mut large = small.clone();
        large.extend((0..1000).map(|index| (format!("label{index:04}"), format!("value{index:04}"))));
        let label_sets = [None, Some(BTreeMap::new()), Some(small), Some(large)];
        let filter_sets: &[&[&str]] = &[
            &[], &["label=environment"], &["label=environment=production"], &["label=environment=staging"],
            &["label=team=日本語-café"], &["label=空=値"], &["label=empty="], &["label=missing"],
            &["label=environment=production", "label=team=日本語-café"],
            &["label=environment=production", "label=environment=staging"],
            &["label=label0999=value0999"], &["dangling=true"], &["dangling=false", "label=environment"],
            &["dangling=true", "label=environment"], &["reference=app", "label=team=日本語-café"],
            &["reference=absent", "label=environment"], &["before=reference", "label=environment"],
            &["since=reference", "label=environment"], &["until=2020-01-01T00:00:00Z", "label=environment"],
        ];
        for labels in label_sets {
            for (tags, variants) in [(vec![], vec![]), (vec!["app:latest".into()], vec![]), (vec![], vec!["app:latest".into()])] {
                for created in ["2019-01-01T00:00:00Z", "2020-01-01T00:00:00Z", "2021-01-01T00:00:00Z"] {
                    let mut config = crate::image::ImageConfig { created: Some(created.into()), ..Default::default() };
                    config.config.labels = labels.clone();
                    let image = Image { id: "sha256:fixture".into(), config, meta: Default::default(), tags: tags.clone(), variant_of: variants.clone(), index_id: None, ref_key: None };
                    for args in filter_sets {
                        let filter = ImageFilter::compile_with(cli(args), |_| Ok(crate::util::parse_rfc3339("2020-01-01T00:00:00Z").unwrap())).unwrap();
                        assert_eq!(filter.matches(&image), clone_based_image_match(&filter, &image), "args={args:?} created={created} tags={tags:?} variants={variants:?}");
                    }
                    let filter = ImageFilter::compile_with(Filters::from_query(Some(r#"{"label":[]}"#)).unwrap(), |_| unreachable!()).unwrap();
                    assert_eq!(filter.matches(&image), clone_based_image_match(&filter, &image));
                    assert!(filter.matches(&image));
                }
            }
        }
    }

    #[test]
    fn image_label_filters_preserve_empty_and_negation_contracts() {
        let filter = |args: &[&str]| ImageFilter::compile_with(cli(args), |_| unreachable!());
        let mut image = Image { id: "sha256:fixture".into(), config: Default::default(), meta: Default::default(), tags: vec!["app:latest".into()], variant_of: vec![], index_id: None, ref_key: None };
        for labels in [None, Some(BTreeMap::new())] {
            image.config.config.labels = labels;
            assert!(filter(&[]).unwrap().matches(&image));
            assert!(!filter(&["label=missing"]).unwrap().matches(&image));
            assert!(!filter(&["label=missing="]).unwrap().matches(&image));
        }
        image.config.config.labels = Some([("empty".into(), "".into()), ("team".into(), "日本語-café".into())].into());
        assert!(filter(&["label=empty="]).unwrap().matches(&image));
        assert!(filter(&["label=team=日本語-café"]).unwrap().matches(&image));
        assert!(!filter(&["label=team=日本語-café", "label=team=other"]).unwrap().matches(&image));
        assert!(!filter(&["dangling=true", "label=team=日本語-café"]).unwrap().matches(&image));
        assert!(!filter(&["reference=absent", "label=team=日本語-café"]).unwrap().matches(&image));
        let error = filter(&["label!=team"]).unwrap_err();
        assert_eq!(error.to_string(), "invalid filter 'label!'");
        assert!(error.downcast_ref::<crate::errdefs::InvalidParameter>().is_some());
    }

    #[test]
    fn image_filters() {
        let img = |tags: &[&str], created: &str, labels: &[(&str, &str)]| -> Image {
            let mut config: crate::image::ImageConfig = serde_json::from_value(serde_json::json!({"created": created})).unwrap();
            config.config.labels = Some(labels.iter().map(|(k, v)| (k.to_string(), v.to_string())).collect());
            Image { id: "sha256:x".into(), config, meta: Default::default(), tags: tags.iter().map(|s| s.to_string()).collect(), variant_of: vec![], index_id: None, ref_key: None }
        };
        let imgs = [img(&["mini:latest"], "2020-01-01T00:00:00Z", &[("x", "y")]), img(&[], "2021-01-01T00:00:00Z", &[]), img(&["other:1"], "2022-01-01T00:00:00Z", &[])];
        let pick = |args: &[&str]| -> Vec<usize> {
            let f = ImageFilter::compile_with(cli(args), |_| Ok(crate::util::parse_rfc3339("2021-01-01T00:00:00Z").unwrap())).unwrap();
            imgs.iter().enumerate().filter(|(_, i)| f.matches(i)).map(|(n, _)| n).collect()
        };
        assert_eq!(pick(&["reference=mini"]), [0]);
        assert_eq!(pick(&["reference=nomatch"]), Vec::<usize>::new());
        assert_eq!(pick(&["reference=mini", "reference=other"]), [0, 2]);
        assert_eq!(pick(&["label=x=y"]), [0]);
        assert_eq!(pick(&["dangling=true"]), [1]);
        assert_eq!(pick(&["before=ref"]), [0]);
        assert_eq!(pick(&["since=ref"]), [2]);
        let refs = |args: &[&str]| -> Vec<usize> {
            let at = |r: &str| Ok(crate::util::parse_rfc3339(if r == "old" { "2020-06-01T00:00:00Z" } else { "2021-06-01T00:00:00Z" }).unwrap());
            let f = ImageFilter::compile_with(cli(args), at).unwrap();
            imgs.iter().enumerate().filter(|(_, i)| f.matches(i)).map(|(n, _)| n).collect()
        };
        assert_eq!(refs(&["before=old", "before=new"]), [0]);
        assert_eq!(refs(&["before=new", "before=old"]), [0]);
        assert_eq!(refs(&["since=new", "since=old"]), [2]);
        assert_eq!(ImageFilter::compile(cli(&["bogus=1"])).unwrap_err().to_string(), "invalid filter 'bogus'");
    }

    #[test]
    fn prune_filters() {
        let p = PruneFilter::compile(cli(&["label=keep", "label!=tmp"]), &[]).unwrap();
        let l = |pairs: &[(&str, &str)]| pairs.iter().map(|(k, v)| (k.to_string(), v.to_string())).collect::<BTreeMap<_, _>>();
        assert!(p.matches(&l(&[("keep", "")]), 0));
        assert!(!p.matches(&l(&[("keep", ""), ("tmp", "")]), 0));
        assert!(!p.matches(&l(&[]), 0));
        assert_eq!(PruneFilter::compile(cli(&["dangling=true"]), &[]).unwrap_err().to_string(), "invalid filter 'dangling'");
        assert!(PruneFilter::compile(cli(&["dangling=true"]), &["dangling"]).is_ok());
        assert!(PruneFilter::compile(cli(&["until=1h"]), &[]).unwrap().matches(&l(&[]), 0));
    }

    #[test]
    fn label_filtered_candidates_respect_all() {
        // `ps --filter label=...` without `-a` listed stopped containers once
        // label queries were served from the index; both paths must agree.
        let root = std::env::temp_dir().join(format!("fast-docker-candidates-{}", crate::util::random_id()));
        std::fs::create_dir_all(&root).unwrap();
        let me = std::process::id() as i32;
        let start = crate::util::process_start_time(me).unwrap();
        for (i, (status, label)) in [("running", "a"), ("exited", "a"), ("created", "a"), ("restarting", "a"), ("running", "b"), ("exited", "b")].iter().enumerate() {
            let mut c = Container { id: format!("{:064x}", i + 1), name: format!("c{}", i), created: i as i128, ..Default::default() };
            c.spec.labels.insert("p".into(), label.to_string());
            c.create_in(&root).unwrap();
            c.update_state_in(&root, |s| {
                s.status = status.to_string();
                if *status == "running" {
                    s.pid = me;
                    s.pid_start = start;
                }
                if *status == "restarting" {
                    s.monitor_pid = me;
                }
            })
            .unwrap();
        }
        let ids = |f: &[&str], all: bool| -> Vec<String> {
            let f = ContainerFilter::compile(cli(f)).unwrap();
            let mut v: Vec<String> = f.candidates_in(&root, all).unwrap().into_iter().filter(|c| f.matches(c)).map(|c| c.name).collect();
            v.sort();
            v
        };
        assert_eq!(ids(&["label=p=a"], false), vec!["c0", "c3"]);
        assert_eq!(ids(&["label=p=a"], true), vec!["c0", "c1", "c2", "c3"]);
        assert_eq!(ids(&["label=p"], false), vec!["c0", "c3", "c4"]);
        // The unindexed path gives the same answers.
        for all in [false, true] {
            let mut via_scan: Vec<String> = ContainerFilter::compile(cli(&[])).unwrap().candidates_in(&root, all).unwrap().into_iter().filter(|c| c.spec.labels.get("p").is_some_and(|v| v == "a")).map(|c| c.name).collect();
            via_scan.sort();
            assert_eq!(ids(&["label=p=a"], all), via_scan);
        }
        let _ = std::fs::remove_dir_all(&root);
    }
}

#[cfg(test)]
#[path = "bug_pbt/filters.rs"]
mod bug_pbt;
