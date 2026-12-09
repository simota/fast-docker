#!/bin/sh
# Detection-power check for container::live_tests: each mutant re-introduces
# a plausible mistake in the live index (src/container.rs) and the property
# test must fail on it. Runs on a scratch copy; the tree is untouched.
#   tests/mutants_live.sh            all mutants
#   tests/mutants_live.sh NAME...    selected mutants
set -eu
cd "$(dirname "$0")/.."
REPO=$PWD
WORK=$(mktemp -d)
trap 'rm -rf "$WORK"' EXIT
export CARGO_TARGET_DIR="$REPO/target/mutants"

mutate() { # name, old, new
  python3 - "$WORK/src/container.rs" "$2" "$3" <<'PY'
import sys
p, old, new = sys.argv[1:]
s = open(p).read()
if s.count(old) != 1:
    sys.exit(f"mutation anchor found {s.count(old)} times: {old!r}")
open(p, "w").write(s.replace(old, new))
PY
}

# keep_entry_on_exit and stale_entry_on_rm only leave stale entries, which
# list_live_in loads and filters out: the differential property passes on
# them and live_entries_follow_the_layout kills them.
MUTANTS="no_live_entry state_before_entry entry_removed_while_live no_live_migration running_only unfiltered_entries unsorted keep_entry_on_exit stale_entry_on_rm"
[ $# -gt 0 ] && MUTANTS="$*"
failed=0
for m in $MUTANTS; do
  rm -rf "$WORK/src"; cp -r "$REPO/src" "$REPO/init" "$REPO/build.rs" "$REPO/Cargo.toml" "$REPO/Cargo.lock" "$WORK/" 2>/dev/null || true
  cp -r "$REPO/.cargo" "$WORK/"
  case $m in
    no_live_entry) mutate $m '            touch(&live_dir(root), id)?;' '            let _ = live_dir(root);' ;;
    state_before_entry) mutate $m '        if live {
            index::add_live(root, &self.id)?;
        }
        crash_point(1)?;
        util::write_json(&dir.join("state.json"), &st)?;
        crash_point(2)?;' '        crash_point(1)?;
        util::write_json(&dir.join("state.json"), &st)?;
        crash_point(2)?;
        if live {
            index::add_live(root, &self.id)?;
        }' ;;
    entry_removed_while_live) mutate $m '        if !live {
            index::remove_live(root, &self.id);' '        {
            index::remove_live(root, &self.id);' ;;
    keep_entry_on_exit) mutate $m '        if !live {
            index::remove_live(root, &self.id);' '        if false {
            index::remove_live(root, &self.id);' ;;
    stale_entry_on_rm) mutate $m '    index::remove_live(root, &c.id);
    bump_generation(root);' '    bump_generation(root);' ;;
    no_live_migration) mutate $m '        if dir(root).join(LIVE_MARKER).exists() {' '        if true {' ;;
    running_only) mutate $m 'matches!(status, "running" | "restarting")' 'status == "running"' ;;
    unfiltered_entries) mutate $m '        .filter_map(|id| Container::load_in(root, id).ok())
        .filter(Container::live)' '        .filter_map(|id| Container::load_in(root, id).ok())' ;;
    unsorted) mutate $m '        .collect();
    out.sort_by_key(|c| std::cmp::Reverse(c.created));
    Ok(out)
}

/// Containers that have every label' '        .collect();
    Ok(out)
}

/// Containers that have every label' ;;
    *) echo "unknown mutant $m"; exit 2 ;;
  esac
  if (cd "$WORK" && cargo test --quiet container::live_tests >"$WORK/out.txt" 2>&1); then
    echo "SURVIVED $m"; failed=1
  elif grep -q "test result: FAILED" "$WORK/out.txt"; then
    echo "killed   $m by $(grep -o 'live_tests::[a-z_]* --- FAILED\|live_tests::[a-z_]*. stdout' "$WORK/out.txt" | head -1)"
  else
    echo "BUILD/RUN ERROR $m"; tail -20 "$WORK/out.txt"; failed=1
  fi
done
exit $failed
