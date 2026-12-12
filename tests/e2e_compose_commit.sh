#!/bin/bash
# `compose volumes` and `compose commit` against real containers, and the
# commit semantics they share with `commit` / `POST /commit`: pausing a busy
# container for a point-in-time layer, thawing it afterwards, leaving a
# user-paused container paused, rejecting invalid input before touching the
# container, and never writing a malformed layer with `--pause=false`.
# Needs the `alpine` image and root (inside `scripts/dev.sh bash`).
F=${FAST_DOCKER:-target/release/fast-docker}
F=$(cd "$(dirname "$F")" && pwd)/$(basename "$F")
ROUNDS=${ROUNDS:-12}
pass=0
fail=0
failed=()

check() {
  local name="$1" expected="$2" actual="$3"
  if [[ "$actual" == *"$expected"* ]]; then
    pass=$((pass + 1))
  else
    fail=$((fail + 1))
    failed+=("$name")
    echo "FAIL: $name"
    echo "  expected to contain: $expected"
    echo "  actual: $actual"
  fi
}

check_eq() {
  local name="$1" expected="$2" actual="$3"
  if [[ "$actual" == "$expected" ]]; then
    pass=$((pass + 1))
  else
    fail=$((fail + 1))
    failed+=("$name")
    echo "FAIL: $name"
    echo "  expected: $expected"
    echo "  actual:   $actual"
  fi
}

P=$(mktemp -d)
cd "$P" || exit 1
C="$F compose -p fcommit"
cleanup() {
  (cd "$P" && $C down -v -t 0 >/dev/null 2>&1)
  $F rm -f fcommit-writer >/dev/null 2>&1
  $F images --format '{{.Repository}}:{{.Tag}}' | grep '^fcommit-' | xargs -r $F rmi -f >/dev/null 2>&1
}
trap cleanup EXIT
cleanup

cat > compose.yaml <<'EOF'
services:
  web:
    image: alpine
    command: sh -c "echo state-1 > /state; sleep 3600"
    volumes:
      - data:/data
      - logs:/logs
  db:
    image: alpine
    command: sleep 3600
    volumes:
      - dbdata:/var/db
  job:
    image: alpine
    command: "true"
    volumes:
      - jobvol:/x
volumes:
  data:
    labels: {tier: app}
  logs: {}
  dbdata: {}
  jobvol: {}
EOF
$C up -d >/dev/null 2>&1
for _ in $(seq 50); do [ "$($F inspect -f '{{.State.Status}}' fcommit-job-1 2>/dev/null)" = exited ] && break; sleep 0.1; done

# --- compose volumes
check_eq "volumes table" $'DRIVER   VOLUME NAME\nlocal    fcommit_data\nlocal    fcommit_dbdata\nlocal    fcommit_jobvol\nlocal    fcommit_logs' "$($C volumes)"
check_eq "volumes of a service" $'fcommit_data\nfcommit_logs' "$($C volumes -q web)"
check_eq "volumes of two services" $'fcommit_data\nfcommit_dbdata\nfcommit_logs' "$($C volumes -q web db)"
check_eq "volumes of a stopped service (docker compose: running containers only)" "DRIVER   VOLUME NAME" "$($C volumes job)"
check_eq "volumes template" "fcommit_data local" "$($C volumes --format '{{.Name}} {{.Driver}}' web | head -1)"
check "volumes json" '"Labels":"com.docker.compose.project=fcommit,com.docker.compose.volume=data,tier=app"' "$($C volumes --format json web | head -1 | sed -e 's/com.docker.compose.config-hash=[0-9a-f]*,//' -e 's/com.docker.compose.version=[^,]*,//')"
check "volumes json fields" '"Availability":"N/A","Driver":"local","Group":"N/A"' "$($C volumes --format json | head -1)"
check "volumes unknown service" "no such service: nosuch" "$($C volumes nosuch 2>&1)"
$C volumes nosuch >/dev/null 2>&1
check_eq "volumes unknown service exit code" "1" "$?"
$F volume create fcommit-unrelated >/dev/null
check_eq "volumes excludes other projects' volumes" "0" "$($C volumes -q | grep -c unrelated)"
$F volume rm fcommit-unrelated >/dev/null

# --- compose commit
out=$($C commit web fcommit-snap:1 2>&1)
check "commit progress" "fcommit-web-1  Committing" "$out"
check "commit result" "Committed as sha256:" "$out"
check_eq "committed image holds the container's changes" "state-1" "$($F run --rm fcommit-snap:1 cat /state)"
$C commit -a 'A U Thor <a@example.com>' -m 'snapshot msg' -c 'ENV FOO=bar' -c 'LABEL stage=snap' web fcommit-snap:2 >/dev/null 2>&1
check_eq "commit options" "FOO=bar snap A U Thor <a@example.com>" "$($F image inspect -f '{{index .Config.Env 0}} {{index .Config.Labels "stage"}} {{.Author}}' fcommit-snap:2 | sed 's/stage=//')"
check "commit message" "snapshot msg" "$($F history fcommit-snap:2 | sed -n 2p)"
check_eq "commit thaws the container" "running false" "$($F inspect -f '{{.State.Status}} {{.State.Paused}}' fcommit-web-1)"
check "commit missing replica" 'service "web" is not running container #2' "$($C commit --index 2 web fcommit-x 2>&1)"
check "commit stopped service" 'service "job" is not running' "$($C commit job fcommit-x 2>&1)"
check "commit unknown service" "no such service: nosuch" "$($C commit nosuch fcommit-x 2>&1)"
before=$($F events --since 30s --until 0s --filter container=fcommit-web-1 --filter event=pause --format x | wc -l)
check "commit invalid change" "bogus is not a valid change command" "$($C commit -c 'BOGUS x' web fcommit-bad:1 2>&1)"
check "commit digest reference" "refusing to create a tag with a digest reference" "$($C commit web 'fcommit-x@sha256:0000000000000000000000000000000000000000000000000000000000000000' 2>&1)"
check "commit invalid reference" "invalid reference format" "$($C commit web 'Fcommit-UPPER:1' 2>&1)"
sleep 1
after=$($F events --since 30s --until 0s --filter container=fcommit-web-1 --filter event=pause --format x | wc -l)
check_eq "invalid input never pauses the container" "$before" "$after"
check_eq "invalid input creates no image" "0" "$($F images --format '{{.Repository}}' | grep -c -e fcommit-bad -e Fcommit)"
check "commit event" "commit fcommit-snap:2 snapshot msg" "$($F events --since 60s --until 0s --filter container=fcommit-web-1 --filter event=commit --format '{{.Action}} {{.Actor.Attributes.imageRef}} {{.Actor.Attributes.comment}}')"
check_eq "pause and unpause events pair up" "$($F events --since 60s --until 0s --filter container=fcommit-web-1 --filter event=pause --format x | wc -l)" "$($F events --since 60s --until 0s --filter container=fcommit-web-1 --filter event=unpause --format x | wc -l)"

# A container the user paused stays paused.
$C pause web >/dev/null 2>&1
$C commit web fcommit-snap:paused >/dev/null 2>&1
check_eq "user-paused container stays paused" "true" "$($F inspect -f '{{.State.Paused}}' fcommit-web-1)"
$C unpause web >/dev/null 2>&1

# --- a busy container: each round writes the counter to /a, rewrites the
# fixed-size /m in place, then writes the counter to /z. The archive reads /a,
# then 4MB of /m, then /z, so a copy taken while the writer runs (no pause)
# often has z > a (8 of 14 in one run). A point-in-time copy has z == a or
# z == a-1, or an empty file (`>` truncates first). Before pausing worked,
# commits of a busy container failed on malformed layers ("failed to write
# entire file").
$F run -d --name fcommit-writer alpine sh -c 'i=0; while :; do i=$((i+1)); echo $i > /a; dd if=/dev/zero of=/m bs=64k count=64 conv=notrunc 2>/dev/null; echo $i > /z; done' >/dev/null
sleep 1
point_in_time() {
  local az a z
  az=$($F run --rm --entrypoint sh "$1" -c 'echo "$(cat /a)|$(cat /z)"')
  a=${az%%|*}
  z=${az#*|}
  if [ -z "$a" ] || [ -z "$z" ] || { [ "$z" -le "$a" ] && [ $((a - z)) -le 1 ]; }; then return 0; fi
  echo "  $1: a=$a z=$z"
  return 1
}
ok=0
consistent=0
for n in $(seq "$ROUNDS"); do
  if $F commit fcommit-writer "fcommit-w:$n" >/dev/null 2>err.txt; then
    ok=$((ok + 1))
    point_in_time "fcommit-w:$n" && consistent=$((consistent + 1))
  else
    cat err.txt
  fi
done
check_eq "busy container: every paused commit succeeds" "$ROUNDS" "$ok"
check_eq "busy container: every paused commit is a point-in-time copy" "$ROUNDS" "$consistent"
check_eq "busy container keeps running" "running false" "$($F inspect -f '{{.State.Status}} {{.State.Paused}}' fcommit-writer)"

# Without pausing a commit may fail, but only with a clear error and never
# with a layer that cannot be read back.
pauses() { $F events --since 300s --until 0s --filter container=fcommit-writer --filter event=pause --format x | wc -l; }
before=$(pauses)
bad=0
for n in $(seq "$ROUNDS"); do
  if $F commit --pause=false fcommit-writer "fcommit-np:$n" >/dev/null 2>err.txt; then
    $F run --rm --entrypoint true "fcommit-np:$n" || bad=$((bad + 1))
  elif ! grep -q "file shrank while it was being archived" err.txt; then
    bad=$((bad + 1))
    cat err.txt
  fi
done
check_eq "--pause=false: success or a clear error, never a malformed layer" "0" "$bad"
check_eq "--pause=false does not pause" "$before" "$(pauses)"

echo "passed: $pass failed: $fail"
if [ "$fail" -gt 0 ]; then
  printf '  %s\n' "${failed[@]}"
  exit 1
fi
