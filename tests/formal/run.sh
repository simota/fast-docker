#!/usr/bin/env bash
# Runs the proofs and the model checks of tests/formal, see tests/formal/README.md.
#   tests/formal/run.sh install|smt|tla|tla-full|kani [HARNESS]|all
set -euo pipefail
here=$(cd "$(dirname "$0")" && pwd)
tools=${FORMAL_TOOLS:-$HOME/.cache/fast-docker-formal}
export KANI_HOME=${KANI_HOME:-$tools/kani-home}
jar_url=https://github.com/tlaplus/tlaplus/releases/download/v1.7.4/tla2tools.jar
jar_sha=936a262061c914694dfd669a543be24573c45d5aa0ff20a8b96b23d01e050e88

install() {
    mkdir -p "$tools"
    [ -x "$tools/z3/bin/python" ] || { python3 -m venv "$tools/z3" && "$tools/z3/bin/pip" install -q z3-solver==5.5.0; }
    [ -f "$tools/tla2tools.jar" ] || curl -fsSL -o "$tools/tla2tools.jar" "$jar_url"
    echo "$jar_sha  $tools/tla2tools.jar" | sha256sum -c -
    [ -x "$tools/kani/bin/cargo-kani" ] || cargo install --locked --root "$tools/kani" kani-verifier --version 0.66.0
    [ -d "$KANI_HOME/kani-0.66.0" ] || "$tools/kani/bin/cargo-kani" setup
}

smt() {
    "$tools/z3/bin/python" "$here/smt/swarm_induction.py"
    for name in vote_twice vote_ignores_rev vote_reads_rev_early lead_without_term_check commit_without_quorum \
        commit_without_leader_check write_takes_new_term quorums_do_not_meet; do
        if out=$("$tools/z3/bin/python" "$here/smt/swarm_induction.py" --break "$name"); then
            echo "smt: still proved with $name"
            return 1
        fi
        grep -q '^not proved' <<<"$out" || { echo "$out"; return 1; }
        echo "smt: not provable with $name"
    done
}

# model NAME MODULE EXPECTED CONFIG: EXPECTED is "none" or what TLC must report as violated
model() {
    local name=$1 module=$2 expected=$3 config=$4 dir status=0
    dir=$(mktemp -d)
    cp "$here/tla/$module.tla" "$dir/"
    printf '%s\nCHECK_DEADLOCK FALSE\n' "$config" >"$dir/$module.cfg"
    (cd "$dir" && java -XX:+UseParallelGC "-Xmx${TLC_HEAP:-4g}" -cp "$tools/tla2tools.jar" tlc2.TLC -workers "${TLC_WORKERS:-2}" "$module") >"$dir/out" 2>&1 || status=$?
    local states
    states=$(grep -Eo '[0-9]+ distinct states found' "$dir/out" | tail -1)
    if [ "$expected" = none ] && [ $status -eq 0 ] && grep -q 'No error has been found' "$dir/out"; then
        echo "tla: $name: no error, $states, search complete"
    elif [ "$expected" != none ] && grep -q "$expected" "$dir/out"; then
        echo "tla: $name: ${expected#Error: } (expected), $states"
    else
        cat "$dir/out"
        echo "tla: $name: expected $expected, exit $status"
        return 1
    fi
    rm -rf "$dir"
}

swarm() {
    local name=$1 expected=$2 bugs=$3 terms=$4 writes=$5 invariants=${6:-$'INVARIANT OneLeaderPerTerm\nINVARIANT CommittedSurvives\nINVARIANT RevNamesState'}
    model "$name" Swarm "$expected" "SPECIFICATION Spec
CONSTANTS Node={a,b,c} a=a b=b c=c None=None MaxTerm=$terms MaxWrites=$writes Bugs={$bugs}
SYMMETRY Symmetry
$invariants"
}

flow() {
    model "$1" Flow "$2" "SPECIFICATION Spec
CONSTANTS Window=4 Chunk=3 Bytes=11 MayReset=$3 Bugs={$4}
INVARIANT WindowIsKept
INVARIANT Bounded
PROPERTY SenderEnds
PROPERTY AllArrives"
}

tla() {
    flow flow none FALSE ''
    flow flow-reset none TRUE ''
    flow ResetWithoutWake 'Temporal properties were violated' TRUE '"ResetWithoutWake"'
    swarm VoteStaleRev 'Invariant CommittedSurvives is violated' '"VoteStaleRev"' 2 1
    swarm CommitWithoutQuorum 'Invariant CommittedSurvives is violated' '"CommitWithoutQuorum"' 2 1
    swarm CommitAfterLoss 'Invariant CommittedSurvives is violated' '"CommitAfterLoss"' 2 1
    swarm WriteInNewTerm 'Invariant RevNamesState is violated' '"WriteInNewTerm"' 2 1
    swarm LeadWithoutTermCheck 'Invariant OneLeaderPerTerm is violated' '"LeadWithoutTermCheck"' 3 0
    swarm two-terms-commit 'Invariant NeverCommitsInTwoTerms is violated' '' 2 2 'INVARIANT NeverCommitsInTwoTerms'
}

tla_full() {
    tla
    swarm fixed none '' 2 1
    swarm StaleReplica none '"StaleReplica"' 2 1
}

kani() {
    (cd "$here/kani" && "$tools/kani/bin/cargo-kani" kani --output-format terse -j "${KANI_JOBS:-2}" ${1:+--harness "$1"})
}

case ${1:-} in
install) install ;;
smt) smt ;;
tla) tla ;;
tla-full) tla_full ;;
kani) kani "${2:-}" ;;
all) smt && tla_full && kani ;;
*) sed -n '2,3p' "$0" && exit 2 ;;
esac
