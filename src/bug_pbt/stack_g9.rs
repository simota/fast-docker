//! Past-bug properties of stack files (tests/bug_pbt/bugs: G-71, G-72, G-80).
//! docker/cli's loader expands a leading `~` of a bind source with the client's
//! HOME (`expandUser`).

use super::*;
use proptest::prelude::*;

/// G-71, G-80: bind sources are absolute, relative ones to the stack file and a
/// leading `~` to the client's home directory.
#[test]
fn g80_prop_bind_sources_resolve_like_docker_stack() {
    crate::ops::bug_pbt_g8::isolated("stack::bug_pbt_g9::g80_prop_bind_sources_resolve_like_docker_stack", || {
        let config = ProptestConfig { failure_persistence: None, ..ProptestConfig::default() };
        proptest!(config, |(home in "/[a-z]{1,8}(/[a-z]{1,8})?", form in 0u8..5, name in "[a-z]{1,8}", long in any::<bool>(), machine in any::<bool>())| {
            let (source, want) = match form {
                0 => ("~".to_string(), home.clone()),
                1 => (format!("~/{name}"), format!("{home}/{name}")),
                2 => (format!("~{name}"), format!("{home}{name}")),
                3 => (format!("./{name}"), format!("/stack/{name}")),
                _ => (format!("/{name}"), format!("/{name}")),
            };
            let volume = if long { json!({"type": "bind", "source": source, "target": "/t"}) } else { json!(format!("{source}:/t")) };
            if machine {
                std::env::set_var("HOME", "/in-the-vm");
                std::env::set_var("FAST_DOCKER_VM_CLIENT_ENV", json!({"HOME": home}).to_string());
            } else {
                std::env::remove_var("FAST_DOCKER_VM_CLIENT_ENV");
                std::env::set_var("HOME", &home);
            }
            let got = mount_spec("s", &volume, &Value::Null, Path::new("/stack")).unwrap();
            prop_assert_eq!(&got["Type"], "bind");
            prop_assert_eq!(&got["Source"], &json!(want), "{}", volume);
        });
    });
}

/// G-71, G-72: variables in a stack and `environment` entries without a value come
/// from the client, in list and map form alike.
#[test]
fn g72_prop_stack_variables_come_from_the_client() {
    crate::ops::bug_pbt_g8::isolated("stack::bug_pbt_g9::g72_prop_stack_variables_come_from_the_client", || {
        let config = ProptestConfig { cases: 64, failure_persistence: None, ..ProptestConfig::default() };
        proptest!(config, |(user in proptest::option::of("[a-z]{1,8}"), list in any::<bool>())| {
            std::env::set_var("USER", "root-in-the-vm");
            let client = user.iter().map(|u| ("USER", u)).collect::<BTreeMap<_, _>>();
            std::env::set_var("FAST_DOCKER_VM_CLIENT_ENV", serde_json::to_string(&client).unwrap());
            prop_assert_eq!(interpolate("<$USER|${USER}|${USER:-none}>").unwrap(), format!("<{0}|{0}|{1}>", user.as_deref().unwrap_or_default(), user.as_deref().unwrap_or("none")));
            let environment = if list { json!(["USER", "A=1"]) } else { json!({"USER": null, "A": "1"}) };
            let service = json!({"image": "x", "environment": environment});
            let spec = service_spec("s", "web", &service, &json!({"services": {"web": service}}), Path::new("/"), &HashMap::new(), &HashMap::new()).unwrap();
            let got: Vec<&str> = spec["TaskTemplate"]["ContainerSpec"]["Env"].as_array().unwrap().iter().filter_map(Value::as_str).filter(|e| e.starts_with("USER")).collect();
            let want = user.as_ref().map(|u| format!("USER={u}")).unwrap_or_else(|| "USER".into());
            prop_assert_eq!(got, [want.as_str()]);
        });
    });
}
