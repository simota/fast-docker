#!/bin/bash
# `compose watch` and `compose up --watch` against real containers: sync,
# sync+restart, sync+exec, rebuild, ignore rules, initial sync, failures and
# recovery, and the polling watcher. Needs the `alpine` image and root
# (inside `scripts/dev.sh bash`).
F=${FAST_DOCKER:-target/release/fast-docker}
F=$(cd "$(dirname "$F")" && pwd)/$(basename "$F")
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

check_not() {
  local name="$1" unexpected="$2" actual="$3"
  if [[ "$actual" != *"$unexpected"* ]]; then
    pass=$((pass + 1))
  else
    fail=$((fail + 1))
    failed+=("$name")
    echo "FAIL: $name"
    echo "  expected not to contain: $unexpected"
    echo "  actual: $actual"
  fi
}

# wait_for SECONDS COMMAND...: polls until COMMAND succeeds.
wait_for() {
  local t=$(($1 * 10))
  shift
  while ((t-- > 0)); do
    if "$@" >/dev/null 2>&1; then return 0; fi
    sleep 0.1
  done
  return 1
}

P=$(mktemp -d)
LOG=$P/watch.log
WPID=
cd "$P" || exit 1
C="$F compose -p fwatch"
cexec() { $F exec fwatch-web-1 "$@" 2>&1; }

cleanup() {
  [ -n "$WPID" ] && kill "$WPID" 2>/dev/null && wait "$WPID" 2>/dev/null
  WPID=
  (cd "$P" && $C down -t 0 >/dev/null 2>&1)
}
trap 'cleanup; rm -rf "$P"' EXIT

mkdir -p app/node_modules conf hooks
echo v1 > VERSION
echo hello > app/msg.txt
echo dep > app/node_modules/dep.js
echo a=1 > conf/app.ini
echo hook1 > hooks/a
cat > Dockerfile <<'EOF'
FROM alpine
COPY VERSION /VERSION
COPY app /app
EOF
cat > compose.yaml <<'EOF'
services:
  web:
    build: .
    command: sh -c 'echo "started $$(cat /VERSION)"; trap "exit 0" TERM; while true; do sleep 0.2; done'
    stop_grace_period: 1s
    develop:
      watch:
        - action: sync
          path: ./app
          target: /app
          initial_sync: true
          ignore:
            - node_modules/
        - action: sync+restart
          path: ./conf/app.ini
          target: /etc/app.ini
        - action: sync+exec
          path: ./hooks
          target: /hooks
          initial_sync: true
          exec:
            command: sh -c 'cat /hooks/* > /tmp/exec-result'
        - action: rebuild
          path: ./VERSION
  plain:
    image: alpine
    command: sleep 3600
  ro:
    image: alpine
    command: sleep 3600
    read_only: true
    develop:
      watch:
        - action: sync
          path: ./app
          target: /app
EOF

# --- configuration errors fail before anything is created -----------------
out=$($C watch plain 2>&1)
code=$?
check "no develop section rejected" "none of the selected services is configured for watch" "$out"
check "no develop section exit code" "1" "$code"
cp compose.yaml compose.good
sed 's/          target: \/app$//' compose.good > compose.yaml
out=$($C watch 2>&1)
check "sync without target rejected" "target is required for non-rebuild actions" "$out"
check "nothing created on config error" "" "$($F ps -aq --filter label=com.docker.compose.project=fwatch)"
out=$($C up --watch -d 2>&1)
check "up --watch --detach rejected" "--watch cannot be combined with --detach" "$out"
cp compose.good compose.yaml

# --- watch: up, initial sync, then each action ---------------------------
$C build web >/dev/null 2>&1
# Changed after the image was built: the initial sync brings it in.
echo hello-initial > app/msg.txt
$C watch >"$LOG" 2>&1 &
WPID=$!
wait_for 60 grep -q "Watch enabled" "$LOG"
check "watch enabled" "Watch enabled" "$(cat "$LOG")"
check "watch started services" "running" "$($F inspect -f '{{.State.Status}}' fwatch-web-1 2>&1)"
check "initial sync" "hello-initial" "$(cexec cat /app/msg.txt)"
check "initial sync reported" "Initial sync: 1 file(s)" "$(cat "$LOG")"
check "initial sync of a directory missing in the container" "hook1" "$(cexec cat /hooks/a)"

echo hello-2 > app/msg.txt
wait_for 10 sh -c "$F exec fwatch-web-1 cat /app/msg.txt | grep -q hello-2"
check "sync modified file" "hello-2" "$(cexec cat /app/msg.txt)"
check "sync reported" 'Syncing service "web" after' "$(cat "$LOG")"

mkdir -p app/lib/deep && echo nested > app/lib/deep/n.txt
wait_for 10 $F exec fwatch-web-1 test -f /app/lib/deep/n.txt
check "sync new nested directory" "nested" "$(cexec cat /app/lib/deep/n.txt)"

echo ignored > app/node_modules/new.js
echo swap > app/.msg.txt.swp
echo marker > app/marker.txt
wait_for 10 $F exec fwatch-web-1 test -f /app/marker.txt
check "ignored path not synced" "No such file" "$(cexec cat /app/node_modules/new.js)"
check "editor swap file not synced" "No such file" "$(cexec cat /app/.msg.txt.swp)"

rm app/marker.txt
rm -r app/lib
wait_for 10 sh -c "! $F exec fwatch-web-1 test -e /app/lib"
check "deleted directory removed" "No such file" "$(cexec ls /app/lib)"
check "deleted file removed" "No such file" "$(cexec cat /app/marker.txt)"

started=$($F inspect -f '{{.State.StartedAt}}' fwatch-web-1)
echo a=2 > conf/app.ini
wait_for 15 sh -c "[ \"\$($F inspect -f '{{.State.StartedAt}}' fwatch-web-1)\" != '$started' ]"
check "sync+restart restarted" "restarted" "$(cat "$LOG")"
check_not "sync+restart new start time" "$started" "$($F inspect -f '{{.State.StartedAt}}' fwatch-web-1)"
check "sync+restart synced file" "a=2" "$(cexec cat /etc/app.ini)"

echo hook2 > hooks/b
wait_for 10 sh -c "$F exec fwatch-web-1 cat /tmp/exec-result | grep -q hook2"
check "sync+exec ran command" "hook1
hook2" "$(cexec cat /tmp/exec-result)"

old_id=$($F inspect -f '{{.Id}}' fwatch-web-1)
old_img=$($F inspect -f '{{.Image}}' fwatch-web-1)
echo v2 > VERSION
wait_for 60 grep -q "successfully built" "$LOG"
check "rebuild reported" 'Rebuilding service(s) ["web"]' "$(cat "$LOG")"
check "rebuild recreated container" "v2" "$(cexec cat /VERSION)"
check_not "rebuild new container id" "$old_id" "$($F inspect -f '{{.Id}}' fwatch-web-1)"
check "rebuild pruned previous image" "No such" "$($F image inspect "$old_img" 2>&1)"
check "rebuilt container keeps synced state source" "hello-2" "$(cexec cat /app/msg.txt)"
check "rebuild reapplies initial sync" "hook1" "$(cexec cat /hooks/a)"

# A failed build keeps the running container; fixing it recovers.
id=$($F inspect -f '{{.Id}}' fwatch-web-1)
echo 'RUN exit 3' >> Dockerfile
echo v3 > VERSION
wait_for 60 grep -q "failed to rebuild service" "$LOG"
check "failed rebuild reported" 'failed to rebuild service "web"' "$(cat "$LOG")"
check "failed rebuild keeps container" "$id" "$($F inspect -f '{{.Id}}' fwatch-web-1)"
check "failed rebuild container still running" "running" "$($F inspect -f '{{.State.Status}}' fwatch-web-1)"
sed -i '/RUN exit 3/d' Dockerfile
echo v4 > VERSION
wait_for 60 sh -c "$F exec fwatch-web-1 cat /VERSION | grep -q v4"
check "rebuild after fix" "v4" "$(cexec cat /VERSION)"

# A stopped service: changes are reported, the watch goes on.
$F stop -t 0 fwatch-web-1 >/dev/null
echo while-stopped > app/msg.txt
wait_for 10 grep -q "has no running container" "$LOG"
check "stopped service reported" 'service "web" has no running container' "$(cat "$LOG")"
$F start fwatch-web-1 >/dev/null
echo after-restart > app/msg.txt
wait_for 10 sh -c "$F exec fwatch-web-1 cat /app/msg.txt | grep -q after-restart"
check "watch continues after a stopped container" "after-restart" "$(cexec cat /app/msg.txt)"

kill -TERM "$WPID"
wait "$WPID"
WPID=
check "containers keep running after watch ends" "running" "$($F inspect -f '{{.State.Status}}' fwatch-web-1)"

# --- a sync that keeps failing is retried, then given up -------------------
$C watch ro >"$LOG" 2>&1 &
WPID=$!
wait_for 30 grep -q "Watch enabled" "$LOG"
echo to-readonly > app/ro.txt
wait_for 20 grep -q "giving up" "$LOG"
check "failed sync reported" "WARN failed to sync" "$(cat "$LOG")"
check "failed sync retried then given up" "after 3 attempts" "$(cat "$LOG")"
check "failed sync attempts" "3" "$(grep -c 'failed to sync .*ro.txt' "$LOG")"
check "watch alive after failed sync" "" "$(kill -0 "$WPID" 2>&1)"
rm app/ro.txt
kill "$WPID"; wait "$WPID" 2>/dev/null
WPID=

# --- polling watcher (used on FUSE/virtiofs, e.g. the macOS VM) -----------
FAST_DOCKER_WATCH_POLL=1 $C watch --no-up web >"$LOG" 2>&1 &
WPID=$!
wait_for 30 grep -q "Watch enabled" "$LOG"
check "poll mode announced" "Watch enabled (polling for changes)" "$(cat "$LOG")"
echo polled > app/msg.txt
wait_for 10 sh -c "$F exec fwatch-web-1 cat /app/msg.txt | grep -q polled"
check "poll mode sync" "polled" "$(cexec cat /app/msg.txt)"
kill "$WPID"; wait "$WPID" 2>/dev/null
WPID=

# --- up --watch: logs and watch together ----------------------------------
$C down -t 0 >/dev/null 2>&1
echo v5 > VERSION
$C up --build --watch web >"$LOG" 2>&1 &
WPID=$!
wait_for 60 grep -q "Watch enabled" "$LOG"
wait_for 20 grep -q "started v5" "$LOG"
check "up --watch attaches logs" "started v5" "$(cat "$LOG")"
echo up-watch > app/msg.txt
wait_for 10 sh -c "$F exec fwatch-web-1 cat /app/msg.txt | grep -q up-watch"
check "up --watch sync" "up-watch" "$(cexec cat /app/msg.txt)"
echo v6 > VERSION
wait_for 60 grep -q "started v6" "$LOG"
check "up --watch follows recreated container logs" "started v6" "$(cat "$LOG")"

cleanup
check "down after watch" "" "$($F ps -aq --filter label=com.docker.compose.project=fwatch)"

echo "passed: $pass failed: $fail"
if [ "$fail" -gt 0 ]; then
  printf '  %s\n' "${failed[@]}"
  exit 1
fi
