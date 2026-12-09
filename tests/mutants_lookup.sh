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
export CARGO_TARGET_DIR="$REPO/target/mutants"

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
# candidates are directory names, and save_in always writes <root>/<id>, so
# the loaded ID already starts with the key. The check only guards hand-edited
# stores; it is listed for completeness and expected to survive.
# unchecked_volume_candidate is equivalent for the same reason: a volume entry
# names exactly the one fact it was created from, mounts never change, and
# entries of removed containers fail to load. The check only guards against
# hash collisions and hand-edited stores. (unchecked_label_candidate is not
# equivalent: a query with several labels loads the entries of one of them.)
MUTANTS="no_prefix_entry config_before_index first_exact_wins no_migration entries_before_dir unchecked_name_hit ambiguous_prefix_ok holder_unchecked_name holder_first_wins no_attr_entry no_attr_migration attr_entries_before_dir unchecked_label_candidate no_volume_entry no_running_mark unmark_before_write unmark_always no_running_migration"
[ $# -gt 0 ] && MUTANTS="$*"
failed=0
for m in $MUTANTS; do
  rm -rf "$WORK/src"; cp -r "$REPO/src" "$REPO/init" "$REPO/build.rs" "$REPO/Cargo.toml" "$REPO/Cargo.lock" "$WORK/" 2>/dev/null || true
  cp -r "$REPO/.cargo" "$WORK/"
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
    first_exact_wins) mutate $m 'is_none_or(|e| c.created > e.created)' 'is_none()' ;;
    no_migration) mutate $m '        if dir(root).join(MARKER).exists() {' '        if true {' ;;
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
        0 => bail!("No such container: {}", name_or_id),
        _ => Err(anyhow!("multiple containers match prefix {}", name_or_id)),
    }
}

/// Reference' '        0 => bail!("No such container: {}", name_or_id),
        _ => Ok(matches.pop().unwrap()),
    }
}

/// Reference' ;;
    holder_unchecked_name) mutate $m '            if c.name == name && best.as_ref().is_none_or(|b| c.created > b.created) {' '            if best.as_ref().is_none_or(|b| c.created > b.created) {' ;;
    holder_first_wins) mutate $m '            if c.name == name && best.as_ref().is_none_or(|b| c.created > b.created) {' '            if c.name == name && best.is_none() {' ;;
    no_attr_entry) mutate $m '        index::add_attrs(root, self)?;' '' ;;
    no_attr_migration) mutate $m '        if dir(root).join(ATTR_MARKER).exists() {' '        if true {' ;;
    attr_entries_before_dir) mutate $m '    crate::image::remove_tree(&root.join(&c.id))?;
    crash_point(1)?;
    index::remove(root, &c.name, &c.id);
    index::remove_attrs(root, c);' '    index::remove_attrs(root, c);
    crash_point(1)?;
    crate::image::remove_tree(&root.join(&c.id))?;
    index::remove(root, &c.name, &c.id);' ;;
    unchecked_label_candidate) mutate $m 'Container::load_in(root, id).ok().filter(|c| c.id == id && has_all(c))' 'Container::load_in(root, id).ok()' ;;
    no_running_mark) mutate $m '            index::mark_running(root, &self.id)?;' '' ;;
    unmark_before_write) mutate $m '        util::write_json(&dir.join("state.json"), &st)?;
        if !active {
            crash_point(1)?;
            index::unmark_running(root, &self.id);
        }' '        if !active {
            index::unmark_running(root, &self.id);
            crash_point(1)?;
        }
        util::write_json(&dir.join("state.json"), &st)?;' ;;
    unmark_always) mutate $m '        if !active {
            crash_point(1)?;
            index::unmark_running(root, &self.id);
        }' '        index::unmark_running(root, &self.id);' ;;
    no_running_migration) mutate $m '        if dir(root).join(RUNNING_MARKER).exists() {' '        if true {' ;;
    no_volume_entry) mutate $m '        out.extend(c.spec.mounts.iter().filter(|m| m.kind == "volume").map(|m| (VOLUME, m.name.as_str(), "")));' '' ;;
    unchecked_volume_candidate) mutate $m 'Container::load_in(root, id).ok().filter(|c| c.id == id && uses(c))' 'Container::load_in(root, id).ok()' ;;
    *) echo "unknown mutant $m"; exit 2 ;;
  esac
  if (cd "$WORK" && cargo test --quiet container::lookup_tests >"$WORK/out.txt" 2>&1); then
    echo "SURVIVED $m"; failed=1
  elif grep -q "test result: FAILED" "$WORK/out.txt"; then
    echo "killed   $m: $(grep -m1 -o 'minimal failing input: .\{0,160\}' "$WORK/out.txt" || true)"
  else
    echo "BUILD/RUN ERROR $m"; tail -20 "$WORK/out.txt"; failed=1
  fi
done
exit $failed
