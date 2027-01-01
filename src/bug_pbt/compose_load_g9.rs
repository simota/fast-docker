//! Past-bug properties of loading a compose project (tests/bug_pbt/bugs: G-41,
//! G-42), with expectations from the Compose Specification's `extends` and
//! `include` sections.

use super::*;
use proptest::prelude::*;

struct Dir(std::path::PathBuf);

impl Dir {
    fn new() -> Dir {
        let d = std::env::temp_dir().join(format!("fast-docker-g9-load-{}", crate::util::random_id()));
        std::fs::create_dir_all(&d).unwrap();
        Dir(d)
    }

    fn write(&self, name: &str, v: &Value) {
        std::fs::write(self.0.join(name), v.to_string()).unwrap();
    }

    fn load(&self) -> Result<Model> {
        let d = self.0.to_str().unwrap();
        load(&[format!("{d}/compose.yaml")], d, &Env::new(), "p", &[])
    }
}

impl Drop for Dir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn labels() -> impl Strategy<Value = BTreeMap<String, String>> {
    proptest::collection::btree_map("[a-e]", "[a-z]{1,3}", 0..4)
}

proptest! {
    #![proptest_config(ProptestConfig { cases: 128, failure_persistence: None, ..ProptestConfig::default() })]

    /// G-41: a service has what it and every service it extends define, its own
    /// values winning, whether the base is in the same file or another one; no
    /// `extends` is left in the model. A cycle or a missing base is an error.
    #[test]
    fn g41_prop_extends_resolves_chains_and_refuses_broken_ones(
        services in proptest::collection::vec((labels(), any::<bool>()), 1..6),
        end in prop_oneof![4 => Just(0u8), 1 => Just(1), 1 => Just(2), 1 => Just(3)],
        target in any::<prop::sample::Index>(),
    ) {
        let d = Dir::new();
        let n = services.len();
        let mut files: Vec<Map<String, Value>> = vec![Map::new(), Map::new()];
        let split = services.iter().position(|(_, other)| *other).filter(|i| *i > 0).unwrap_or(n);
        for (i, (labels, _)) in services.iter().enumerate() {
            let mut s = json!({"image": format!("i{i}"), "labels": labels});
            let next = if i + 1 < n {
                Some(if i + 1 == split { json!({"service": format!("s{}", i + 1), "file": "base.yaml"}) } else { json!({"service": format!("s{}", i + 1)}) })
            } else {
                match end {
                    0 => None,
                    1 => Some(json!({"service": "missing"})),
                    2 => Some(json!({"service": "s0", "file": "nowhere.yaml"})),
                    _ => Some(json!({"service": format!("s{}", if split < n { split + target.index(n - split) } else { target.index(n) })})),
                }
            };
            if let Some(next) = next {
                s["extends"] = next;
            }
            files[usize::from(i >= split)].insert(format!("s{i}"), s);
        }
        d.write("compose.yaml", &json!({"services": files[0]}));
        if split < n {
            d.write("base.yaml", &json!({"services": files[1]}));
        }
        let result = d.load();
        if end != 0 {
            prop_assert!(result.is_err(), "loaded with end {} split {}", end, split);
            return Ok(());
        }
        let model = result.unwrap();
        for i in 0..split.min(n) {
            let got = &model.dict["services"][format!("s{i}")];
            let mut want: BTreeMap<String, String> = BTreeMap::new();
            for (labels, _) in services[i..].iter().rev() {
                want.extend(labels.clone());
            }
            let shown: BTreeMap<String, String> = match &got["labels"] {
                Value::Array(a) => a.iter().map(|l| l.as_str().unwrap().split_once('=').unwrap()).map(|(k, v)| (k.to_string(), v.to_string())).collect(),
                other => other.as_object().into_iter().flatten().map(|(k, v)| (k.clone(), v.as_str().unwrap().to_string())).collect(),
            };
            prop_assert_eq!(shown, want);
            prop_assert_eq!(&got["image"], &json!(format!("i{i}")));
            prop_assert!(got.get("extends").is_none());
        }
        prop_assert_eq!(model.dict["services"].as_object().unwrap().len(), split.min(n));
    }

    /// G-42: every service of an included file is in the project; the same name
    /// with another definition is an error, with the same one it is one service.
    #[test]
    fn g42_prop_include_keeps_every_service_and_refuses_conflicts(
        files in proptest::collection::vec(proptest::collection::btree_map("[a-c]", 0u8..2, 0..3), 1..4),
        own in proptest::collection::btree_map("[a-c]", 0u8..2, 0..2),
    ) {
        let d = Dir::new();
        let services = |m: &BTreeMap<String, u8>| -> Map<String, Value> { m.iter().map(|(k, i)| (k.clone(), json!({"image": format!("i{i}")}))).collect() };
        let names: Vec<String> = (0..files.len()).map(|i| format!("inc{i}.yaml")).collect();
        for (name, m) in names.iter().zip(&files) {
            d.write(name, &json!({"services": services(m)}));
        }
        let mut main = services(&own);
        main.insert("main".into(), json!({"image": "main"}));
        d.write("compose.yaml", &json!({"include": names, "services": main}));
        let mut want: BTreeMap<String, u8> = BTreeMap::new();
        let mut conflict = false;
        for (k, i) in files.iter().flatten().chain(&own) {
            conflict |= want.insert(k.clone(), *i).is_some_and(|old| old != *i);
        }
        match d.load() {
            Ok(model) => {
                prop_assert!(!conflict, "loaded {:?} with {:?}", files, own);
                let got: BTreeMap<String, String> = model.dict["services"].as_object().unwrap().iter().map(|(k, v)| (k.clone(), v["image"].as_str().unwrap().to_string())).collect();
                let want: BTreeMap<String, String> = want.into_iter().map(|(k, i)| (k, format!("i{i}"))).chain([("main".to_string(), "main".to_string())]).collect();
                prop_assert_eq!(got, want);
            }
            Err(e) => {
                prop_assert!(conflict, "{}", e);
                prop_assert!(e.to_string().contains("conflicts with imported resource"), "{}", e);
            }
        }
    }
}
