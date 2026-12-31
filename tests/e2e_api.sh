#!/bin/bash
F=${FAST_DOCKER:-target/release/fast-docker}
SOCK=/run/fast-docker-test.sock
export DOCKER_HOST=unix://$SOCK
export DOCKER_BUILDKIT=0
D="timeout -s KILL 60 docker-cli"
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

$F system service --socket $SOCK 2>/tmp/api.log &
API=$!
for i in $(seq 1 100); do [ -S $SOCK ] && break; sleep 0.05; done
$D rm -f $($D ps -aq) >/dev/null 2>&1

check "docker version" "fast-docker Engine" "$($D version 2>&1)"
check "docker info" "Storage Driver: overlayfs" "$($D info 2>&1)"
check "docker pull" "alpine" "$($D pull alpine 2>&1)"
check "docker run" "hello-api" "$($D run --rm alpine echo hello-api 2>&1)"
$D run --rm alpine sh -c 'exit 9' >/dev/null 2>&1
check "docker run exit code" "9" "$?"
check "docker run stdin" "via-stdin" "$(echo via-stdin | $D run --rm -i alpine cat 2>&1)"
check "docker run stderr" "err-out" "$($D run --rm alpine sh -c 'echo err-out >&2' 2>&1 >/dev/null)"
check "docker run env" "v1" "$($D run --rm -e K=v1 alpine sh -c 'echo $K' 2>&1)"
check "docker run auto pull" "busybox" "$($D run --rm busybox echo busybox 2>&1)"
check "docker run not found" "executable file not found" "$($D run --rm alpine nosuch 2>&1)"
id=$($D run -d --name apiweb -p 18081:80 alpine sh -c 'echo api-started; while true; do echo -e "HTTP/1.0 200 OK\r\n\r\napi-http" | nc -l -p 80; done' 2>&1)
check "docker run -d" "64" "${#id}"
sleep 0.5
check "docker ps" "apiweb" "$($D ps 2>&1)"
check "docker ps ports" "0.0.0.0:18081->80/tcp" "$($D ps 2>&1)"
check "port forward" "api-http" "$(curl -s --max-time 5 http://127.0.0.1:18081/)"
check "docker logs" "api-started" "$($D logs apiweb 2>&1)"
check "docker exec" "in-exec" "$($D exec apiweb echo in-exec 2>&1)"
$D exec apiweb sh -c 'exit 4' >/dev/null 2>&1
check "docker exec code" "4" "$?"
check "docker exec stdin" "exec-stdin" "$(echo exec-stdin | $D exec -i apiweb cat 2>&1)"
check "docker inspect" "running" "$($D inspect -f '{{.State.Status}}' apiweb 2>&1)"
check "docker top" "nc -l" "$($D top apiweb 2>&1)"
check "docker stats" "apiweb" "$($D stats --no-stream apiweb 2>&1)"
echo cpdata > /tmp/cpf
$D cp /tmp/cpf apiweb:/tmp/cpf >/dev/null 2>&1
check "docker cp in" "cpdata" "$($D exec apiweb cat /tmp/cpf 2>&1)"
rm -f /tmp/cpout; $D cp apiweb:/tmp/cpf /tmp/cpout >/dev/null 2>&1
check "docker cp out" "cpdata" "$(cat /tmp/cpout 2>&1)"

owned_tar() { tar --owner=12 --group=34 --numeric-owner -C /tmp -cf - cpf; }
owner_in() { $D cp "$1:$2" - 2>/dev/null | tar --numeric-owner -tvf - 2>&1; }
for spec in "guest|405/100" "405|405/100" "|12/34"; do
  c=$($D create --user "${spec%|*}" alpine true)
  owned_tar | $D cp -a - "$c:/tmp" >/dev/null 2>&1
  check "cp -a owner for user '${spec%|*}'" "${spec#*|}" "$(owner_in "$c" /tmp/cpf)"
  $D rm "$c" >/dev/null 2>&1
done
c=$($D create --user guest alpine true)
owned_tar | $D cp - "$c:/tmp" >/dev/null 2>&1
check "cp keeps archive owner" "12/34" "$(owner_in "$c" /tmp/cpf)"
$D rm "$c" >/dev/null 2>&1
for user in 1000 1000:1000 guest:users nosuch; do
  c=$($D create --user "$user" alpine true)
  check "cp -a rejects user $user" "getent unable to find entry \"$user\" in passwd database" "$(owned_tar | $D cp -a - "$c:/tmp" 2>&1)"
  $D rm "$c" >/dev/null 2>&1
done
c=$($D create --read-only alpine true)
check "cp into read-only rootfs (created)" "container rootfs is marked read-only" "$($D cp /tmp/cpf "$c:/tmp" 2>&1)"
$D rm "$c" >/dev/null 2>&1
c=$($D run -d --read-only -v cpro:/etc/apk:ro -v cprw:/tmp alpine sleep 60)
check "cp into read-only rootfs (running)" "container rootfs is marked read-only" "$($D cp /tmp/cpf "$c:/home" 2>&1)"
check "cp into read-only volume" "mounted volume is marked read-only" "$($D cp /tmp/cpf "$c:/etc/apk" 2>&1)"
$D cp /tmp/cpf "$c:/tmp" >/dev/null 2>&1
check "cp into volume of a read-only rootfs" "cpdata" "$($D exec "$c" cat /tmp/cpf 2>&1)"
$D rm -f "$c" >/dev/null 2>&1
$D volume rm cpro cprw >/dev/null 2>&1
check "docker diff" "/tmp/cpf" "$($D diff apiweb 2>&1)"
$D stop -t 1 apiweb >/dev/null 2>&1
check "docker stop" "exited" "$($D inspect -f '{{.State.Status}}' apiweb 2>&1)"
$D start apiweb >/dev/null 2>&1
check "docker start" "running" "$($D inspect -f '{{.State.Status}}' apiweb 2>&1)"
$D restart -t 1 apiweb >/dev/null 2>&1
check "docker restart" "running" "$($D inspect -f '{{.State.Status}}' apiweb 2>&1)"
$D rm -f apiweb >/dev/null 2>&1
check "docker rm" "" "$($D ps -aq --filter name=apiweb 2>&1)"
check "docker images" "alpine" "$($D images 2>&1)"
$D tag alpine apitag:x >/dev/null 2>&1
check "docker tag" "apitag" "$($D images 2>&1)"
check "docker rmi" "Untagged: apitag:x" "$($D rmi apitag:x 2>&1)"
check "docker network create" "" "$($D network create apinet 2>&1 | grep -i error)"
check "docker network ls" "apinet" "$($D network ls 2>&1)"
$D run -d --name n1 --network apinet alpine sleep 100 >/dev/null 2>&1
check "docker network dns" "1 packets received" "$($D run --rm --network apinet alpine ping -c1 -W2 n1 2>&1)"
$D rm -f n1 >/dev/null 2>&1
$D network rm apinet >/dev/null 2>&1
check "docker volume create" "apivol" "$($D volume create apivol 2>&1)"
$D run --rm -v apivol:/v alpine sh -c 'echo volv > /v/f' >/dev/null 2>&1
check "docker volume data" "volv" "$($D run --rm -v apivol:/v alpine cat /v/f 2>&1)"
$D volume rm apivol >/dev/null 2>&1
check "docker run tty" "/dev/pts/0" "$(script -qec "$D run --rm -t alpine tty" /dev/null 2>&1 | tr -d '\r')"
check "docker exec tty" "/dev/pts/" "$($D run -d --name tt alpine sleep 100 >/dev/null 2>&1; script -qec "$D exec -t tt tty" /dev/null 2>&1 | tr -d '\r'; $D rm -f tt >/dev/null 2>&1)"

B=$(mktemp -d)
printf 'FROM alpine\nRUN echo built > /b\nCMD ["cat", "/b"]\n' > $B/Dockerfile
check "docker build" "Successfully built" "$($D build -t apibuild $B 2>&1)"
check "docker build run" "built" "$($D run --rm apibuild 2>&1)"
$D save -o $B/s.tar apibuild >/dev/null 2>&1
$D rmi apibuild >/dev/null 2>&1
check "docker load" "Loaded image: apibuild:latest" "$($D load -i $B/s.tar 2>&1)"

codes=$(for i in $(seq 1 60); do $D run -d --name wq$i alpine sh -c 'exit 42' >/dev/null; $D wait wq$i; $D rm wq$i >/dev/null; done | sort -u | tr '\n' ' ')
check "wait right after exit reports only the process exit code" "[42 ]" "[$codes]"
mkdir -p $B/compose
cat > $B/compose/compose.yaml <<'YML'
services:
  web:
    image: alpine
    command: sh -c 'while true; do echo -e "HTTP/1.0 200 OK\r\n\r\ncompose-web" | nc -l -p 80; done'
    ports:
      - "18082:80"
    healthcheck:
      test: ["CMD", "wget", "-q", "-O", "/dev/null", "http://127.0.0.1/"]
      interval: 1s
      retries: 5
  client:
    image: alpine
    command: sh -c 'wget -q -O - http://web/ ; sleep 100'
    depends_on:
      web:
        condition: service_healthy
YML
(cd $B/compose && $D compose -p e2e up -d >/tmp/compose.log 2>&1)
check "compose up" "Started" "$(cat /tmp/compose.log)"
sleep 2
check "compose ps" "e2e-web-1" "$(cd $B/compose && $D compose -p e2e ps 2>&1)"
check "compose port" "compose-web" "$(curl -s --max-time 5 http://127.0.0.1:18082/)"
check "compose service dns" "compose-web" "$(cd $B/compose && $D compose -p e2e logs client 2>&1)"
(cd $B/compose && $D compose -p e2e down >/tmp/compose-down.log 2>&1)
check "compose down" "Removed" "$(cat /tmp/compose-down.log)"
mkdir -p $B/multi
cat > $B/multi/compose.yaml <<'YML'
services:
  db:
    image: alpine
    command: sleep 1000
    networks: [back]
  api:
    image: alpine
    command: sleep 1000
    networks: [front, back]
  web:
    image: alpine
    command: sleep 1000
    networks: [front]
networks:
  front: {}
  back:
    enable_ipv6: true
YML
(cd $B/multi && $D compose -p mn up -d >/tmp/compose-mn.log 2>&1)
check "compose multi-network up" "Started" "$(cat /tmp/compose-mn.log)"
check "compose api reaches db" "1 packets received" "$($D exec mn-api-1 ping -c1 -W2 db 2>&1)"
check "compose api reaches web" "1 packets received" "$($D exec mn-api-1 ping -c1 -W2 web 2>&1)"
check "compose web isolated from db" "bad address" "$($D exec mn-web-1 ping -c1 -W1 db 2>&1)"
check "compose ipv6 network" "inet6 fd" "$($D exec mn-db-1 ip -6 addr show eth0 2>&1)"
(cd $B/multi && $D compose -p mn down >/dev/null 2>&1)
$D network create apiconn >/dev/null 2>&1
$D run -d --name ac1 alpine sleep 1000 >/dev/null 2>&1
$D network connect apiconn ac1 >/dev/null 2>&1
check "docker network connect" "eth1" "$($D exec ac1 ip -4 addr 2>&1)"
$D network disconnect apiconn ac1 >/dev/null 2>&1
check "docker network disconnect" "" "$($D exec ac1 ip link 2>&1 | grep eth1)"
$D rm -f ac1 >/dev/null 2>&1
$D network rm apiconn >/dev/null 2>&1
sleep 1
check "docker events" "container destroy" "$($D events --since 60s --until 0s --filter container=ac1 2>&1)"
rm -rf $B

C=$(mktemp -d)
cat > $C/compose.yml <<'EOF'
services:
  web:
    image: alpine
    command: sh -c 'while true; do echo -e "HTTP/1.0 200 OK\r\n\r\ncompose-web" | nc -l -p 80; done'
    ports: ["18781:80"]
  client:
    image: alpine
    command: sleep 1d
EOF
check "compose up" "Started" "$(cd $C && timeout 120 docker-cli compose -p ctest up -d 2>&1)"
sleep 1
check "compose published port" "compose-web" "$(curl -s --max-time 5 http://127.0.0.1:18781/)"
check "compose service dns" "compose-web" "$(cd $C && timeout 30 docker-cli compose -p ctest exec -T client wget -qO- -T 3 http://web 2>&1)"
check "df shared size" "ok" "$(curl -s --unix-socket $SOCK http://localhost/system/df | python3 -c 'import json,sys; d=json.load(sys.stdin); print("ok" if d["LayersSize"] > 0 and all(i["SharedSize"] >= 0 and i["Containers"] >= 0 for i in d["Images"]) else d["LayersSize"])')"
check "df counts image users" "ok" "$(curl -s --unix-socket $SOCK http://localhost/system/df | python3 -c 'import json,sys; d=json.load(sys.stdin); print("ok" if any(i["Containers"] >= 2 for i in d["Images"]) else "none")')"
check "compose down" "Removed" "$(cd $C && timeout 120 docker-cli compose -p ctest down 2>&1)"
rm -rf $C
check "docker search" "alpine         A minimal Docker image" "$($D search --limit 3 alpine 2>&1)"
check "docker search official filter" "[OK]" "$($D search --limit 5 --filter is-official=true nginx 2>&1)"
$D create --name lbl1 -l app=x -l tier=web alpine true >/dev/null 2>&1
$D create --name lbl2 -l app=x -l tier=db alpine true >/dev/null 2>&1
check "label filters all match" "lbl1" "$($D ps -a --filter label=app=x --filter label=tier=web --format '{{.Names}}' 2>&1 | tr '\n' ' ')"
check "label filters exclude partial match" "1" "$($D ps -a --filter label=app=x --filter label=tier=web -q 2>&1 | wc -l)"
$D rm lbl1 lbl2 >/dev/null 2>&1
check "default network id" "ok" "$($D network ls --filter name=bridge -q 2>&1 | grep -qv '^000000000000$' && echo ok)"

A=$(mktemp -d)
long=$(head -c 3000 /dev/urandom | base64 -w0)
$D run --rm httpd:alpine sh -c "htpasswd -nbB u p; htpasswd -nbB long '${long:0:72}'" 2>/dev/null | grep : > $A/htpasswd
$D rm -f apireg >/dev/null 2>&1
$D run -d --name apireg -p 5055:5000 -v $A:/auth:ro -e REGISTRY_AUTH=htpasswd -e REGISTRY_AUTH_HTPASSWD_REALM=r -e REGISTRY_AUTH_HTPASSWD_PATH=/auth/htpasswd registry:2 >/dev/null 2>&1
for i in $(seq 1 50); do [ "$(curl -s -o /dev/null -w '%{http_code}' http://localhost:5055/v2/)" = 401 ] && break; sleep 0.1; done
with_auth() { curl -s --unix-socket $SOCK -X POST ${2:+-H "X-Registry-Auth: $2"} "http://d/images/$1"; }
auth_header() { printf '{"username":"%s","password":"%s","serveraddress":"localhost:5055"}' "$1" "$2" | base64 -w0 | tr '+/' '-_'; }
push="localhost:5055/t/push?tag=1"
pull="create?fromImage=localhost:5055/t&tag=1"
denied="unauthorized: authentication required"
$D tag alpine localhost:5055/t:1
check "push without credentials is refused" "$denied" "$(with_auth "$push")"
check "push with an empty X-Registry-Auth is refused" "$denied" "$(with_auth "$push" "$(printf '{}' | base64)")"
check "push with a wrong password is refused" "$denied" "$(with_auth "$push" "$(auth_header u wrong)")"
check "push with X-Registry-Auth" "digest: sha256:" "$(with_auth "$push" "$(auth_header u p)")"
check "push with a password of several KB" "digest: sha256:" "$(with_auth "$push" "$(auth_header long "$long")")"
check "push credentials are not kept" "$denied" "$(with_auth "$push")"
for user in u long; do
  password=p; [ $user = long ] && password=$long
  $D rmi localhost:5055/t:1 >/dev/null 2>&1
  check "pull without credentials is refused before $user" "$denied" "$(with_auth "$pull")"
  check "pull with a wrong password is refused before $user" "pull access denied for localhost:5055/t" "$(with_auth "$pull" "$(auth_header u wrong)")"
  check "pull with X-Registry-Auth as $user" "localhost:5055/t:1" "$(with_auth "$pull" "$(auth_header $user "$password")" | grep 'Status: ')"
done
check "docker login" "Login Succeeded" "$(echo p | $D --config $A/config login -u u --password-stdin localhost:5055 2>&1)"
$D tag alpine localhost:5055/t:1
check "docker push after docker login" "digest: sha256:" "$($D --config $A/config push localhost:5055/t:1 2>&1)"
$D rmi localhost:5055/t:1 >/dev/null 2>&1
check "docker pull after docker login" "Status: " "$($D --config $A/config pull localhost:5055/t:1 2>&1)"
$D rm -fv apireg >/dev/null 2>&1
$D rmi localhost:5055/t:1 >/dev/null 2>&1
rm -r $A

kill $API
echo "passed=$pass failed=$fail"
[ $fail -eq 0 ] || { printf '%s\n' "${failed[@]}"; exit 1; }
