//! Past-bug property of volume listings (tests/bug_pbt/bugs/G-32.json).

use super::*;
use proptest::prelude::*;
use std::collections::{BTreeMap, BTreeSet};

/// The fields docker/cli's `volumeContext` renders for `{{json .}}`.
const DOCKER_FIELDS: [&str; 10] = ["Availability", "Driver", "Group", "Labels", "Links", "Mountpoint", "Name", "Scope", "Size", "Status"];

proptest! {
    #![proptest_config(ProptestConfig { failure_persistence: None, ..ProptestConfig::default() })]

    /// G-32: a volume row has docker's fields and no other, the ones a listing does
    /// not compute are `N/A`, and every label is shown.
    #[test]
    fn g32_prop_volume_rows_have_dockers_fields(
        name in "[a-zA-Z0-9][a-zA-Z0-9_.-]{1,20}",
        driver in "[a-z]{1,8}",
        labels in proptest::collection::btree_map("[a-z][a-z.]{0,8}", "[a-z0-9]{0,6}", 0..4),
    ) {
        let mountpoint = format!("/v/{name}/_data");
        let row = volume_row(&name, &driver, &mountpoint, "local", labels.iter().map(|(k, v)| (k.as_str(), v.as_str())));
        let text = render_list("json", std::slice::from_ref(&row), &VOLUME_HEADERS).unwrap();
        let shown: BTreeMap<String, String> = serde_json::from_str(text.trim()).unwrap();
        prop_assert_eq!(shown.keys().map(String::as_str).collect::<Vec<_>>(), DOCKER_FIELDS);
        prop_assert_eq!([&shown["Name"], &shown["Driver"], &shown["Mountpoint"], &shown["Scope"]], [&name, &driver, &mountpoint, "local"]);
        for field in ["Availability", "Group", "Links", "Size", "Status"] {
            prop_assert_eq!(&shown[field], "N/A");
        }
        let got: BTreeSet<&str> = shown["Labels"].split(',').filter(|l| !l.is_empty()).collect();
        let want: Vec<String> = labels.iter().map(|(k, v)| format!("{k}={v}")).collect();
        prop_assert_eq!(got, want.iter().map(String::as_str).collect::<BTreeSet<_>>());
    }
}
