#!/bin/bash
F=${FAST_DOCKER:-$PWD/target/release/fast-docker}
export DOCKER_HOST=unix://$HOME/.fast-docker/docker.sock
pass=0
fail=0

check() {
  local name="$1" expected="$2" actual="$3"
  if [[ "$actual" == *"$expected"* ]]; then
    pass=$((pass + 1))
  else
    fail=$((fail + 1))
    echo "FAIL: $name"
    echo "  expected to contain: $expected"
    echo "  actual: $actual"
  fi
}

wait_http() {
  for _ in $(seq 1 50); do
    out=$(curl -s --max-time 2 "$1") && { echo "$out"; return; }
    sleep 0.1
  done
}

$F rm -f mac-e2e-web mac-e2e-web2 >/dev/null 2>&1
$F machine stop >/dev/null 2>&1
check "status after stop" "stopped" "$($F machine status)"
check "run auto-starts the machine" "hello" "$($F run --rm alpine echo hello 2>&1)"
check "status after auto-start" "running" "$($F machine status)"
check "start when running" "already running" "$($F machine start)"
check "server is linux" "linux" "$($F version --format '{{.Server.Os}}' 2>&1)"

$F run --rm alpine sh -c 'exit 7' >/dev/null 2>&1
check "exit code" "7" "$?"
check "stderr stays on stderr" "to-stderr" "$($F run --rm alpine sh -c 'echo to-stderr >&2' 2>&1 >/dev/null)"
check "stdin pipe" "4" "$(printf 'abc\n' | $F run --rm -i alpine wc -c)"
check "tty size and exit code" "30 100" "$(python3 tests/pty_run.py 30 100 $F run --rm -it alpine sh -c 'stty size; exit 3'; echo " rc=$?")"
check "tty exit code" "rc=3" "$(python3 tests/pty_run.py 30 100 $F run --rm -it alpine sh -c 'exit 3' >/dev/null; echo "rc=$?")"

$F run --rm alpine sh -c 'trap "exit 9" INT; sleep 30 & wait' &
pid=$!
sleep 2
kill -INT $pid
wait $pid
check "SIGINT reaches the container" "9" "$?"

dir=$(mktemp -d "$HOME/.fast-docker-e2e.XXXXXX")
echo from-mac >"$dir/file"
check "bind mount of a macOS directory" "from-mac" "$($F run --rm -v "$dir:/data" alpine cat /data/file)"
$F run --rm -v "$dir:/data" alpine sh -c 'echo from-linux > /data/back'
check "writes reach macOS" "from-linux" "$(cat "$dir/back")"
printf 'FROM alpine\nCOPY file /file\nCMD ["cat", "/file"]\n' >"$dir/Dockerfile"
(cd "$dir" && $F build -q -t mac-e2e-build . >/dev/null)
check "build with a relative context" "from-mac" "$($F run --rm mac-e2e-build)"
$F rmi mac-e2e-build >/dev/null
rm -rf "$dir"

check "outbound network from a container" "Example Domain" "$($F run --rm alpine wget -qO- http://example.com 2>&1)"

$F run -d --name mac-e2e-web -p 18080:80 nginx:alpine >/dev/null
check "published port on macOS localhost" "Welcome to nginx" "$(curl -s --max-time 5 http://127.0.0.1:18080/)"
$F rm -f mac-e2e-web >/dev/null
curl -s --max-time 2 http://127.0.0.1:18080/ >/dev/null
check "port closed after rm" "7" "$?"

check "docker CLI over the machine socket" "via-docker" "$(docker run --rm alpine echo via-docker 2>&1)"
docker run -d --name mac-e2e-web2 -p 18081:80 nginx:alpine >/dev/null
check "published port through docker CLI" "Welcome to nginx" "$(wait_http http://127.0.0.1:18081/)"
docker rm -f mac-e2e-web2 >/dev/null

$F volume create mac-e2e-vol >/dev/null
$F run --rm -v mac-e2e-vol:/v alpine sh -c 'echo kept > /v/f'
$F machine stop >/dev/null
check "status after stop" "stopped" "$($F machine status)"
$F machine start >/dev/null
check "volume survives a restart" "kept" "$($F run --rm -v mac-e2e-vol:/v alpine cat /v/f)"
$F volume rm mac-e2e-vol >/dev/null

echo "passed=$pass failed=$fail"
[ "$fail" -eq 0 ]
