#!/bin/bash
F=${FAST_DOCKER:-target/release/fast-docker}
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

check "not root" "uid=$(id -u)" "uid=$(id -u)"
[ "$(id -u)" != 0 ] || { echo "run as a non-root user"; exit 2; }
$F rm -f $($F ps -aq) >/dev/null 2>&1

check "run" "rootless-run" "$($F run --rm alpine echo rootless-run)"
check "root inside" "uid=0(root)" "$($F run --rm alpine id)"
check "uid map" "$(id -u)" "$($F run --rm alpine cat /proc/self/uid_map)"
check "image file ownership" "nobody" "$($F run --rm alpine sh -c 'touch /x; chown nobody /x; stat -c %U /x')"
check "exit code" "3" "$($F run --rm alpine sh -c 'exit 3'; echo $?)"
check "seccomp" "Seccomp:	2" "$($F run --rm alpine grep Seccomp: /proc/self/status)"
check "outbound" "200" "$($F run --rm alpine sh -c 'wget -q -S -O /dev/null http://example.com 2>&1 | grep HTTP/ | head -1')"
check "dns external" "Address" "$($F run --rm alpine nslookup example.com 2>&1 | tail -2)"
check "limits warning" "resource limits" "$($F run --rm -m 32m alpine true 2>&1)"

$F run -d --name rl1 alpine sleep 300 >/dev/null
check "ps from new invocation" "rl1" "$($F ps)"
check "exec" "exec-ok" "$($F exec rl1 echo exec-ok)"
check "exec as user" "nobody" "$($F exec -u nobody rl1 id -un)"
$F stop -t 1 rl1 >/dev/null
check "stop" "exited" "$($F inspect -f '{{.State.Status}}' rl1)"
$F rm rl1 >/dev/null

$F network rm rlnet >/dev/null 2>&1
$F network create rlnet >/dev/null
$F run -d --name rls --network rlnet alpine sleep 300 >/dev/null
check "user network dns" "1 packets received" "$($F run --rm --network rlnet alpine ping -c1 -W2 rls)"
$F rm -f rls >/dev/null
$F network rm rlnet >/dev/null

$F run -d --name rlweb -p 18090:80 alpine sh -c 'while true; do echo -e "HTTP/1.0 200 OK\r\n\r\nrootless-http" | nc -l -p 80; done' >/dev/null
sleep 0.5
check "port publish" "rootless-http" "$(curl -s --max-time 5 http://127.0.0.1:18090/)"
$F rm -f rlweb >/dev/null

$F volume rm -f rlvol >/dev/null 2>&1
$F run --rm -v rlvol:/data alpine sh -c 'echo persisted > /data/f; chown nobody /data/f'
check "named volume" "persisted nobody" "$($F run --rm -v rlvol:/data alpine sh -c 'echo $(cat /data/f) $(stat -c %U /data/f)')"
$F volume rm rlvol >/dev/null
D=$(mktemp -d)
echo hostdata > $D/h
check "bind mount" "hostdata" "$($F run --rm -v $D:/m alpine cat /m/h)"

printf 'FROM alpine\nRUN adduser -D app && echo built > /home/app/f && chown app /home/app/f && rm /etc/motd\nUSER app\nCMD ["sh","-c","cat /home/app/f; whoami"]\n' > $D/Dockerfile
check "build" "Successfully built" "$($F build -t rlimg $D 2>&1)"
check "build run" "built" "$($F run --rm rlimg)"
check "build whiteout" "No such file" "$($F run --rm rlimg cat /etc/motd 2>&1)"
$F save -o $D/s.tar rlimg
$F rmi rlimg >/dev/null
check "save/load" "Loaded image: rlimg:latest" "$($F load -i $D/s.tar)"
check "loaded runs" "app" "$($F run --rm rlimg)"
rm -rf $D

SOCK=${XDG_RUNTIME_DIR}/fast-docker-e2e.sock
$F system service --socket $SOCK >/dev/null 2>&1 &
API=$!
for i in $(seq 1 100); do [ -S $SOCK ] && break; sleep 0.05; done
if command -v docker-cli >/dev/null; then
  check "docker cli via rootless api" "api-rootless" "$(DOCKER_HOST=unix://$SOCK docker-cli run --rm alpine echo api-rootless 2>&1)"
  if docker-cli buildx version >/dev/null 2>&1; then
    BD=$(mktemp -d)
    printf 'FROM alpine\nRUN echo bk-rootless > /f\n' > $BD/Dockerfile
    DOCKER_HOST=unix://$SOCK DOCKER_BUILDKIT=1 docker-cli build -q -t rlbk $BD >/dev/null 2>&1
    check "buildkit build via rootless api" "bk-rootless" "$($F run --rm rlbk cat /f 2>&1)"
    $F rmi rlbk >/dev/null 2>&1
    rm -rf $BD
  fi
fi
kill $API

echo "passed=$pass failed=$fail"
[ $fail -eq 0 ] || { printf '%s\n' "${failed[@]}"; exit 1; }
