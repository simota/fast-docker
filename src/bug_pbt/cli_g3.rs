//! Property tests for past bugs in `system df` (tests/bug_pbt/bugs/*.json: A-10,
//! F-46, F-47, F-48). Expected rows come from a reference model of the docker
//! CLI's disk-usage formatter (`docker/cli` formatter/disk_usage.go and
//! go-units `HumanSizeWithPrecision`, i.e. Go `%.*g`), computed from a
//! generated layer/image/container/volume/cache world, not from `df_summary`.

use super::*;
use proptest::prelude::*;
use std::collections::BTreeSet;

/// Go's `strconv.FormatFloat(v, 'g', prec, 64)` for finite v >= 1 (or 0),
/// by exact rational arithmetic on the binary value (round half to even).
fn go_g_ref(v: f64, prec: usize) -> String {
    if v == 0.0 {
        return "0".into();
    }
    assert!((1.0..1e6).contains(&v));
    let bits = v.to_bits();
    let (m, e) = (((bits & ((1u64 << 52) - 1)) | (1u64 << 52)) as u128, ((bits >> 52) & 0x7ff) as i32 - 1075);
    // v = num / den exactly.
    let (num, den): (u128, u128) = if e >= 0 { (m << e, 1) } else { (m, 1u128 << (-e)) };
    let digits = |x: u128| x.to_string().len() as i32;
    let mut x = digits(num / den) - 1; // decimal exponent, v >= 1
    let p = prec as i32;
    let shift = p - 1 - x;
    let (n, d) = if shift >= 0 { (num * 10u128.pow(shift as u32), den) } else { (num, den * 10u128.pow((-shift) as u32)) };
    let (mut q, r) = (n / d, n % d);
    if 2 * r > d || (2 * r == d && q % 2 == 1) {
        q += 1;
    }
    if q == 10u128.pow(prec as u32) {
        q /= 10;
        x += 1;
    }
    let ds = q.to_string();
    if x < -4 || x >= p {
        let (h, t) = ds.split_at(1);
        let t = t.trim_end_matches('0');
        let mant = if t.is_empty() { h.to_string() } else { format!("{}.{}", h, t) };
        return format!("{}e{}{:02}", mant, if x < 0 { '-' } else { '+' }, x.abs());
    }
    let (ip, fp) = ds.split_at((x + 1) as usize);
    let fp = fp.trim_end_matches('0');
    if fp.is_empty() { ip.to_string() } else { format!("{}.{}", ip, fp) }
}

/// go-units `HumanSizeWithPrecision`: divide by 1000 while >= 1000 (as float64).
fn human_ref(bytes: u64, prec: usize) -> String {
    let units = ["B", "kB", "MB", "GB", "TB", "PB", "EB", "ZB", "YB"];
    let mut v = bytes as f64;
    let mut i = 0;
    while v >= 1000.0 && i < units.len() - 1 {
        v /= 1000.0;
        i += 1;
    }
    format!("{}{}", go_g_ref(v, prec), units[i])
}

fn bytes() -> impl Strategy<Value = u64> {
    prop_oneof![
        0u64..2000,
        (0u32..7, 995u64..1006, 0u64..1000).prop_map(|(k, a, b)| (a * 1000 + b).saturating_mul(1000u64.saturating_pow(k.saturating_sub(1)))),
        (0u32..7, 1u64..1000).prop_map(|(k, a)| a.saturating_mul(1000u64.pow(k.min(6)))),
        any::<u64>(),
    ]
}

#[derive(Debug, Clone)]
struct World {
    layers: Vec<u64>,
    images: Vec<(Vec<usize>, i64)>,
    containers: Vec<(&'static str, u64)>,
    volumes: Vec<(u64, i64)>,
    cache: Vec<(u64, bool, bool)>,
}

const STATES: [&str; 7] = ["created", "running", "paused", "restarting", "removing", "exited", "dead"];

fn size() -> impl Strategy<Value = u64> {
    prop_oneof![Just(0u64), 1u64..5000, 1_000_000u64..2_000_000_000]
}

fn world() -> impl Strategy<Value = World> {
    proptest::collection::vec(size(), 1..6).prop_flat_map(|layers| {
        let n = layers.len();
        (
            Just(layers),
            proptest::collection::vec((proptest::collection::vec(0..n, 0..5), prop_oneof![Just(0i64), 1i64..3]), 0..5),
            proptest::collection::vec((proptest::sample::select(STATES.to_vec()), size()), 0..6),
            proptest::collection::vec((size(), prop_oneof![Just(0i64), 1i64..3]), 0..4),
            proptest::collection::vec((size(), any::<bool>(), any::<bool>()), 0..4),
        )
            .prop_map(|(layers, images, containers, volumes, cache)| World { layers, images, containers, volumes, cache })
    })
}

impl World {
    fn image_layers(&self, i: usize) -> BTreeSet<usize> {
        self.images[i].0.iter().copied().collect()
    }
    fn users(&self, l: usize) -> usize {
        (0..self.images.len()).filter(|i| self.image_layers(*i).contains(&l)).count()
    }
    fn layers_size(&self) -> u64 {
        (0..self.images.len()).flat_map(|i| self.image_layers(i)).collect::<BTreeSet<_>>().iter().map(|l| self.layers[*l]).sum()
    }
    /// The `GET /system/df` body this world has (Docker field semantics).
    fn df(&self) -> Value {
        let images: Vec<Value> = (0..self.images.len())
            .map(|i| {
                let s = self.image_layers(i);
                let size: u64 = s.iter().map(|l| self.layers[*l]).sum();
                let shared: u64 = s.iter().filter(|l| self.users(**l) > 1).map(|l| self.layers[*l]).sum();
                json!({"Id": format!("sha256:{:064x}", i), "Size": size, "SharedSize": shared, "Containers": self.images[i].1})
            })
            .collect();
        json!({
            "LayersSize": self.layers_size(),
            "Images": images,
            "Containers": self.containers.iter().enumerate().map(|(i, (st, rw))| json!({"Id": format!("{:064x}", i), "State": st, "SizeRw": rw})).collect::<Vec<_>>(),
            "Volumes": self.volumes.iter().map(|(s, r)| json!({"UsageData": {"Size": s, "RefCount": r}})).collect::<Vec<_>>(),
            "BuildCache": self.cache.iter().enumerate().map(|(i, (s, inuse, shared))| json!({"ID": format!("c{}", i), "Size": s, "InUse": inuse, "Shared": shared})).collect::<Vec<_>>(),
        })
    }
}

fn pct(r: u64, t: u64) -> String {
    if t > 0 { format!("{} ({}%)", human_ref(r, 4), (r as u128 * 100 / t as u128)) } else { human_ref(r, 4) }
}

proptest! {
    #![proptest_config(ProptestConfig { cases: 2048, ..ProptestConfig::default() })]

    /// F-48: sizes print like go-units (`%.*g` + decimal unit) for any byte count and precision.
    #[test]
    fn f48_prop_human_size_matches_go_units(b in bytes(), prec in 1usize..7) {
        prop_assert_eq!(util::human_size_prec(b, prec), human_ref(b, prec), "{} bytes at {}", b, prec);
    }
}

proptest! {
    #![proptest_config(ProptestConfig { cases: 512, ..ProptestConfig::default() })]

    /// A-10 / F-46 / F-47 / F-48: the `system df` summary rows equal the docker
    /// CLI's aggregates over the detail items: counts, active counts (live
    /// containers are running, paused or restarting), sizes (image layers once),
    /// reclaimable space with its share, and the build cache row.
    #[test]
    fn f47_prop_df_summary_rows_aggregate_the_detail(w in world()) {
        let rows = df_summary(&w.df());
        let cells: Vec<Vec<String>> = rows.iter().map(|r| ["Type", "TotalCount", "Active", "Size", "Reclaimable"].iter().map(|k| r[*k].as_str().unwrap_or("?").to_string()).collect()).collect();
        let layers = w.layers_size();
        // Images: what removing the unused images frees is their unshared layers.
        let unused_unique: u64 = (0..w.images.len()).filter(|i| w.images[*i].1 == 0).flat_map(|i| w.image_layers(i)).filter(|l| w.users(*l) == 1).map(|l| w.layers[l]).sum();
        let img = vec!["Images".to_string(), w.images.len().to_string(), w.images.iter().filter(|i| i.1 > 0).count().to_string(), human_ref(layers, 4), pct(unused_unique, layers)];
        let live = |s: &str| matches!(s, "running" | "paused" | "restarting");
        let c_total: u64 = w.containers.iter().map(|c| c.1).sum();
        let c_dead: u64 = w.containers.iter().filter(|c| !live(c.0)).map(|c| c.1).sum();
        let ctr = vec!["Containers".to_string(), w.containers.len().to_string(), w.containers.iter().filter(|c| live(c.0)).count().to_string(), human_ref(c_total, 4), pct(c_dead, c_total)];
        let v_total: u64 = w.volumes.iter().map(|v| v.0).sum();
        let v_free: u64 = w.volumes.iter().filter(|v| v.1 == 0).map(|v| v.0).sum();
        let vol = vec!["Local Volumes".to_string(), w.volumes.len().to_string(), w.volumes.iter().filter(|v| v.1 > 0).count().to_string(), human_ref(v_total, 4), pct(v_free, v_total)];
        let b_total: u64 = w.cache.iter().filter(|b| !b.2).map(|b| b.0).sum();
        let b_used: u64 = w.cache.iter().filter(|b| b.1 && !b.2).map(|b| b.0).sum();
        let bc = vec!["Build Cache".to_string(), w.cache.len().to_string(), w.cache.iter().filter(|b| b.1).count().to_string(), human_ref(b_total, 4), human_ref(b_total - b_used, 4)];
        prop_assert_eq!(cells, vec![img, ctr, vol, bc]);
    }
}

/// F-48 / F-47: the reproduction from the commit (`df_summary_matches_docker_rules` data).
#[test]
fn f47_example_build_cache_row_is_counted() {
    let df = json!({"BuildCache": [{"Size": 2000, "InUse": false, "Shared": false}, {"Size": 500, "InUse": true, "Shared": false}, {"Size": 70, "Shared": true}]});
    assert_eq!(df_summary(&df)[3], json!({"Type": "Build Cache", "TotalCount": "3", "Active": "1", "Size": "2.5kB", "Reclaimable": "2kB"}));
}

/// F-48: Go prints 3.984MB at 4 digits and 1e+03kB when rounding carries.
#[test]
fn f48_example_go_precision() {
    assert_eq!(util::human_size_prec(3_984_000, 4), "3.984MB");
    assert_eq!(util::human_size_prec(999_600, 3), "1e+03kB");
}

/// F-46: a paused container is active, not reclaimable.
#[test]
fn f46_example_paused_is_active() {
    let rows = df_summary(&json!({"Containers": [{"State": "paused", "SizeRw": 50}, {"State": "exited", "SizeRw": 50}]}));
    assert_eq!(rows[1]["Active"], "1");
    assert_eq!(rows[1]["Reclaimable"], "50B (50%)");
}
