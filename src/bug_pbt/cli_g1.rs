//! Test access to private CLI listing code for the past-bug properties in
//! src/bug_pbt/filters_store.rs (D-14: `fast-docker images --filter`).

/// The rows `fast-docker images [--filter ...]` prints (full IDs).
pub(crate) fn image_rows(filters: &[String]) -> anyhow::Result<Vec<serde_json::Value>> {
    super::image_rows(false, true, false, None, filters)
}
