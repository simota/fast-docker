#!/bin/sh
# Detection-power check for container::lookup_tests: each mutant re-introduces
# a plausible mistake in the container lookup, name-conflict, attribute and running indexes
# (src/container.rs) and the property test must fail on it. Runs on a scratch copy; the tree is untouched.
#   tests/mutants_lookup.sh            all mutants
#   tests/mutants_lookup.sh NAME...    selected mutants
set -eu
cd "$(dirname "$0")/.."
REPO=$PWD
WORK=$(mktemp -d)
trap 'rm -rf "$WORK"' EXIT
export CARGO_TARGET_DIR="${FAST_DOCKER_MUTATION_TARGET_DIR:-$REPO/target/mutants}"

mutate() { # name, old, new
  python3 - "$WORK/src/container.rs" "$2" "$3" <<'EOF'
import sys
p, old, new = sys.argv[1:]
s = open(p).read()
if s.count(old) != 1:
    sys.exit(f"mutation anchor found {s.count(old)} times: {old!r}")
open(p, "w").write(s.replace(old, new))
EOF
}

# unchecked_prefix_hit is equivalent on every store the writers produce:
# candidates are directory names, and create_in always writes <root>/<id>, so
# the loaded ID already starts with the key. The check only guards hand-edited
# stores; it is listed for completeness and expected to survive.
# unchecked_volume_candidate is equivalent for the same reason: a volume entry
# names exactly the one fact it was created from, mounts never change, and
# entries of removed containers fail to load. The check only guards against
# hash collisions and hand-edited stores. (unchecked_label_candidate is not
# equivalent: a query with several labels loads the entries of one of them.)
MUTANTS="no_prefix_entry config_before_index first_exact_wins no_migration entries_before_dir unchecked_name_hit ambiguous_prefix_ok holder_unchecked_name holder_first_wins no_attr_entry no_attr_migration attr_entries_before_dir unchecked_label_candidate no_volume_entry stale_incarnation_accepted config_without_lock state_without_lock remove_without_lock read_errors_as_missing legacy_state_without_lock"
[ $# -gt 0 ] && MUTANTS="$*"
failed=0
for m in $MUTANTS; do
  rm -rf "$WORK/src"; cp -r "$REPO/src" "$REPO/init" "$REPO/build.rs" "$REPO/Cargo.toml" "$REPO/Cargo.lock" "$WORK/" 2>/dev/null || true
  cp -r "$REPO/.cargo" "$WORK/"
  FILTER=container::lookup_tests
  case $m in
    no_prefix_entry) mutate $m '            touch(&prefix_dir(root, sh), id)?;' '            let _ = sh;' ;;
    config_before_index) mutate $m '        crash_point(1)?;
        index::add(root, &self.name, &self.id)?;
        index::add_attrs(root, self)?;
        crash_point(2)?;
        util::write_json(&dir.join("config.json"), self)?;' '        crash_point(1)?;
        util::write_json(&dir.join("config.json"), self)?;
        crash_point(2)?;
        index::add(root, &self.name, &self.id)?;
        index::add_attrs(root, self)?;' ;;
    first_exact_wins) mutate $m 'is_none_or(|e| precedes(&c, e))' 'is_none()' ;;
    no_migration) mutate $m '        if marker_present(&dir(root).join(MARKER))? {' '        if true {' ;;
    entries_before_dir) mutate $m '    crate::image::remove_tree(&root.join(&c.id))?;
    crash_point(1)?;
    index::remove(root, &c.name, &c.id);' '    index::remove(root, &c.name, &c.id);
    crash_point(1)?;
    crate::image::remove_tree(&root.join(&c.id))?;' ;;
    unchecked_name_hit) mutate $m '            if c.name == key {
                consider(c);' '            {
                consider(c);' ;;
    unchecked_prefix_hit) mutate $m '            if c.id.starts_with(key) {
                matches.push(c);' '            {
                matches.push(c);' ;;
    ambiguous_prefix_ok) mutate $m '        1 => Ok(matches.pop().unwrap()),
        0 => Err(crate::errdefs::container_lookup_error(format!("No such container: {}", name_or_id))),
        _ => Err(crate::errdefs::container_lookup_error(format!("multiple containers match prefix {}", name_or_id))),
    }
}

/// Reference' '        0 => Err(crate::errdefs::container_lookup_error(format!("No such container: {}", name_or_id))),
        _ => Ok(matches.pop().unwrap()),
    }
}

/// Reference' ;;
    holder_unchecked_name) mutate $m '            if c.name == name && best.as_ref().is_none_or(|b| precedes(&c, b)) {' '            if best.as_ref().is_none_or(|b| precedes(&c, b)) {' ;;
    holder_first_wins) mutate $m '            if c.name == name && best.as_ref().is_none_or(|b| precedes(&c, b)) {' '            if c.name == name && best.is_none() {' ;;
    no_attr_entry) mutate $m '        index::add_attrs(root, self)?;' '' ;;
    no_attr_migration) mutate $m '        if marker_present(&dir(root).join(ATTR_MARKER))? {' '        if true {' ;;
    attr_entries_before_dir) mutate $m '    crate::image::remove_tree(&root.join(&c.id))?;
    crash_point(1)?;
    index::remove(root, &c.name, &c.id);
    index::remove_attrs(root, c);' '    index::remove_attrs(root, c);
    crash_point(1)?;
    crate::image::remove_tree(&root.join(&c.id))?;
    index::remove(root, &c.name, &c.id);' ;;
    unchecked_label_candidate) mutate $m 'load_candidate(root, id)?.filter(|c| c.id == id && has_all(c))' 'load_candidate(root, id)?' ;;
    no_volume_entry) mutate $m '        out.extend(c.spec.mounts.iter().filter(|m| m.kind == "volume").map(|m| (VOLUME, m.name.as_str(), "")));' '' ;;
    unchecked_volume_candidate) mutate $m 'load_candidate(root, id)?.filter(|c| c.id == id && uses(c))' 'load_candidate(root, id)?' ;;
    stale_incarnation_accepted)
      FILTER=container::store_tests
      mutate $m '        if self.id != current.id || self.created != current.created || self.incarnation != current.incarnation {' '        if false {' ;;
    config_without_lock)
      FILTER=container::store_tests
      mutate $m '    pub fn update_config_in(&self, root: &Path, f: impl FnOnce(&mut Container) -> Result<()>) -> Result<Container> {
        let _lock = container_lock(root, &self.id)?;' '    pub fn update_config_in(&self, root: &Path, f: impl FnOnce(&mut Container) -> Result<()>) -> Result<Container> {' ;;
    state_without_lock)
      FILTER=container::store_tests
      mutate $m '    pub fn update_state_in(&self, root: &Path, f: impl FnOnce(&mut State)) -> Result<State> {
        let _lock = container_lock(root, &self.id)?;' '    pub fn update_state_in(&self, root: &Path, f: impl FnOnce(&mut State)) -> Result<State> {' ;;
    remove_without_lock)
      FILTER=container::store_tests
      mutate $m 'pub fn remove_with_in(root: &Path, handle: &Container, before: impl FnOnce(&Container) -> Result<()>) -> Result<()> {
    let _lock = container_lock(root, &handle.id)?;' 'pub fn remove_with_in(root: &Path, handle: &Container, before: impl FnOnce(&Container) -> Result<()>) -> Result<()> {' ;;
    legacy_state_without_lock)
      FILTER=container::store_tests
      mutate $m '        let _legacy_lock = util::lock_file(&dir.join(".lock"))?;
        let mut st: State = util::read_json_optional(&dir.join("state.json"))?.unwrap_or_default();' '        let mut st: State = util::read_json_optional(&dir.join("state.json"))?.unwrap_or_default();' ;;
    read_errors_as_missing)
      FILTER=container::store_tests
      mutate $m '        Err(e) if missing(&e) => Ok(None),
        Err(e) => Err(e),' '        Err(_) => Ok(None),' ;;
    *) echo "unknown mutant $m"; exit 2 ;;
  esac
  if (cd "$WORK" && cargo test --quiet "$FILTER" >"$WORK/out.txt" 2>&1); then
    echo "SURVIVED $m"; failed=1
  elif grep -q "test result: FAILED" "$WORK/out.txt"; then
    echo "killed   $m: $(grep -m1 -o 'minimal failing input: .\{0,160\}' "$WORK/out.txt" || true)"
  else
    echo "BUILD/RUN ERROR $m"; tail -20 "$WORK/out.txt"; failed=1
  fi
done
exit $failed
