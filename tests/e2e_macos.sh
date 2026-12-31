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
cat >"$dir/compose.yaml" <<'YAML'
name: mac-e2e-env
services:
  a:
    image: alpine
    volumes:
      - ${HOME}/${NAME_BELOW_HOME}/file:/from-home:ro
YAML
cat >"$dir/config.yaml" <<'YAML'
name: mac-e2e-env
services:
  a:
    image: alpine
    environment:
      ALL: "${HOME}|${USER}|${LOGNAME}|${SHELL}|${PWD}|${TMPDIR}|${PATH}"
      USER:
    volumes:
      - ~/x:/x
YAML
export NAME_BELOW_HOME=${dir##*/}
config=$(cd "$dir" && $F compose -f config.yaml config 2>&1)
check "compose expands the macOS environment" "ALL: $HOME|$USER|$LOGNAME|$SHELL|$dir|$TMPDIR|$PATH" "$config"
check "compose passes a macOS variable by name" " USER: $USER" "$config"
check "compose expands ~ to the macOS home" "source: $HOME/x" "$config"
check "compose run mounts a file below \${HOME}" "from-mac" "$(cd "$dir" && $F compose run --rm a cat /from-home 2>&1)"
(cd "$dir" && $F compose down >/dev/null 2>&1)
unset NAME_BELOW_HOME
check "run -v expands a quoted ~ to the macOS home" "from-mac" "$($F run --rm -v "~/${dir##*/}:/data" alpine cat /data/file 2>&1)"
check "run -v expands a quoted ~ for another engine" "from-mac" "$($F -H "$DOCKER_HOST" run --rm -v "~/${dir##*/}:/data" alpine cat /data/file 2>&1)"
$F run -d --name mac-e2e-exec alpine sleep 600 >/dev/null
check "exec -e passes macOS variables by name" "$USER|$HOME" "$($F exec -e USER -e HOME mac-e2e-exec sh -c 'echo "$USER|$HOME"' 2>&1)"
$F rm -f mac-e2e-exec >/dev/null
check "run -e passes macOS variables by name" "$USER|$HOME" "$($F run --rm -e USER -e HOME alpine sh -c 'echo "$USER|$HOME"' 2>&1)"
check "run keeps the image's own HOME and PATH" "/root|/usr/local/sbin:" "$($F run --rm alpine sh -c 'echo "$HOME|$PATH"' 2>&1)"
check "run -e reaches another engine" "$USER|$HOME" "$($F -H "$DOCKER_HOST" run --rm -e USER -e HOME alpine sh -c 'echo "$USER|$HOME"' 2>&1)"
if [ "$($F info --format '{{.Swarm.LocalNodeState}}')" = inactive ]; then
  cat >"$dir/stack.yaml" <<'YAML'
services:
  a:
    image: alpine
    deploy:
      replicas: 0
    environment:
      ALL: "${HOME}|$USER|${SHELL:-unset}"
      LOGNAME:
    volumes:
      - ~/x:/x
  b:
    image: alpine
    deploy:
      replicas: 0
    environment:
      - USER
YAML
  $F swarm init >/dev/null
  $F stack deploy -c "$dir/stack.yaml" mac-e2e-stack >/dev/null
  spec=$($F service inspect mac-e2e-stack_a --format '{{json .Spec.TaskTemplate.ContainerSpec}}' 2>&1)
  check "stack deploy expands the macOS environment" "\"ALL=$HOME|$USER|$SHELL\"" "$spec"
  check "stack deploy passes a macOS variable by name" "\"LOGNAME=$LOGNAME\"" "$spec"
  check "stack deploy expands ~ to the macOS home" "\"Source\":\"$HOME/x\"" "$spec"
  check "stack deploy passes a macOS variable from a list" "[\"USER=$USER\"]" "$($F service inspect mac-e2e-stack_b --format '{{json .Spec.TaskTemplate.ContainerSpec.Env}}' 2>&1)"
  $F stack rm mac-e2e-stack >/dev/null
  $F swarm leave --force >/dev/null
  $F network rm docker_gwbridge >/dev/null
else
  echo "SKIP: stack deploy needs a machine outside a swarm"
fi
rm -rf "$dir"

check "outbound network from a container" "Example Domain" "$($F run --rm alpine wget -qO- http://example.com 2>&1)"

$F run -d --name mac-e2e-web -p 18080:80 nginx:alpine >/dev/null
check "published port on macOS localhost" "Welcome to nginx" "$(wait_http http://127.0.0.1:18080/)"
$F rm -f mac-e2e-web >/dev/null
curl -s --max-time 2 http://127.0.0.1:18080/ >/dev/null
check "port closed after rm" "7" "$?"

check "docker CLI over the machine socket" "via-docker" "$(docker run --rm alpine echo via-docker 2>&1)"
check "tty size through docker CLI" "30 100" "$(python3 tests/pty_run.py 30 100 docker run --rm -it alpine stty size)"
docker run -d --name mac-e2e-exec alpine sleep 600 >/dev/null
check "exec tty size through docker CLI" "30 100" "$(python3 tests/pty_run.py 30 100 docker exec -it mac-e2e-exec stty size)"
check "exec tty size" "30 100" "$(python3 tests/pty_run.py 30 100 $F exec -it mac-e2e-exec stty size)"
docker rm -f mac-e2e-exec >/dev/null
docker run -d --name mac-e2e-web2 -p 18081:80 nginx:alpine >/dev/null
check "published port through docker CLI" "Welcome to nginx" "$(wait_http http://127.0.0.1:18081/)"
docker rm -f mac-e2e-web2 >/dev/null

docker run --rm --name mac-e2e-unread alpine yes 2>/dev/null | sleep 8 &
sleep 3
start=$SECONDS
check "commands work while another client reads nothing" "still-here" "$(docker run --rm alpine echo still-here 2>&1)"
check "no delay while another client reads nothing" "prompt" "$([ $((SECONDS - start)) -lt 4 ] && echo prompt)"
docker rm -f mac-e2e-unread >/dev/null
wait $!

id=$(docker run -d alpine sh -c 'until [ -e /go ]; do sleep 0.1; done; echo attached')
docker attach "$id" >/tmp/mac-e2e-attach 2>&1 &
sleep 1
docker exec "$id" touch /go
wait $!
check "docker attach" "attached" "$(cat /tmp/mac-e2e-attach)"
rm /tmp/mac-e2e-attach
docker rm "$id" >/dev/null

python3 -c '
import http.server
class Reply(http.server.BaseHTTPRequestHandler):
    def do_GET(self):
        self.send_response(200)
        self.end_headers()
        self.wfile.write(b"mac-loopback")
    def log_message(self, *args):
        pass
http.server.HTTPServer(("127.0.0.1", 18082), Reply).serve_forever()' &
server=$!
wait_http http://127.0.0.1:18082/ >/dev/null
for option in --network=bridge --network=host --add-host=host.docker.internal:host-gateway; do
  check "macOS loopback server with $option" "mac-loopback" "$(docker run --rm "$option" alpine wget -T 5 -qO- http://host.docker.internal:18082/ 2>&1)"
done
docker network create mac-e2e-net >/dev/null
check "macOS loopback server from a custom network" "mac-loopback" "$(docker run --rm --network mac-e2e-net alpine wget -T 5 -qO- http://host.docker.internal:18082/ 2>&1)"
docker network rm mac-e2e-net >/dev/null
kill $server
check "names resolve through macOS" "Address" "$(docker run --rm --network host alpine sh -c 'nslookup -type=a example.com' 2>&1)"

for parent in "$(getconf DARWIN_USER_TEMP_DIR)" /tmp; do
  dir=$(mktemp -d "${parent%/}/mac-e2e.XXXXXX")
  echo from-mac >"$dir/file"
  check "bind mount below $parent" "from-mac" "$(docker run --rm -v "$dir:/data" alpine sh -c 'cat /data/file; echo from-linux >/data/back' 2>&1)"
  check "writes below $parent reach macOS" "from-linux" "$(cat "$dir/back")"
  $F --config "$dir/config" context create mac-e2e-context --docker host=unix:///nowhere.sock >/dev/null 2>&1
  check "--config below $parent" "contexts" "$(ls "$dir/config")"
  rm -r "$dir"
done
check "bind mount of a path that is not shared" "Mounts denied" "$(docker run --rm -v /opt/mac-e2e-missing:/data alpine ls /data 2>&1)"

$F volume create mac-e2e-vol >/dev/null
$F run --rm -v mac-e2e-vol:/v alpine sh -c 'echo kept > /v/f'
state='{{.State.Status}} {{.State.ExitCode}} {{.State.FinishedAt}}'
docker rm -f mac-e2e-live mac-e2e-again mac-e2e-done mac-e2e-always mac-e2e-unless mac-e2e-stopped >/dev/null 2>&1
docker run -d --name mac-e2e-live alpine sleep 600 >/dev/null
docker run --name mac-e2e-again alpine sh -c '[ -e /ran ] && exec sleep 600; touch /ran'
docker start mac-e2e-again >/dev/null
docker run --name mac-e2e-done alpine sh -c 'exit 3'
done_before=$(docker inspect mac-e2e-done --format "$state")
docker run -d --name mac-e2e-always --restart always alpine sleep 600 >/dev/null
docker run -d --name mac-e2e-unless --restart unless-stopped alpine sleep 600 >/dev/null
docker run -d --name mac-e2e-stopped --restart unless-stopped alpine sleep 600 >/dev/null
docker stop -t 0 mac-e2e-stopped >/dev/null
stop_began=$(date -u +%Y-%m-%dT%H:%M:%S)
$F machine stop >/dev/null
stop_ended=$(date -u +%Y-%m-%dT%H:%M:%S)
check "status after stop" "stopped" "$($F machine status)"
sleep 3
$F machine start >/dev/null
for name in mac-e2e-live mac-e2e-again; do
  read -r status code finished <<<"$(docker inspect $name --format "$state")"
  check "$name was killed by the machine stop" "exited 137" "$status $code"
  check "$name finished while the machine stopped" "within" "$([[ ! "${finished%%.*}" < "$stop_began" && ! "${finished%%.*}" > "$stop_ended" ]] && echo within || echo "$stop_began $finished $stop_ended")"
  check "$name in ps" "Exited (137) " "$(docker ps -a --filter name=$name --format '{{.Status}}')"
done
check "earlier exit is unchanged by a machine stop" "$done_before" "$(docker inspect mac-e2e-done --format "$state")"
for name in mac-e2e-always mac-e2e-unless; do
  check "$name restarts with the machine" "true" "$(for _ in $(seq 1 50); do [ "$(docker inspect $name --format '{{.State.Running}}')" = true ] && echo true && break; sleep 0.1; done)"
done
check "stopped unless-stopped container stays stopped" "exited" "$(docker inspect mac-e2e-stopped --format '{{.State.Status}}')"
docker rm -f mac-e2e-live mac-e2e-again mac-e2e-done mac-e2e-always mac-e2e-unless mac-e2e-stopped >/dev/null
check "volume survives a restart" "kept" "$($F run --rm -v mac-e2e-vol:/v alpine cat /v/f)"
$F volume rm mac-e2e-vol >/dev/null

docker network create mac-e2e-crash >/dev/null
docker volume create mac-e2e-crash >/dev/null
for i in 1 2 3 4 5 6; do docker run -d --name mac-e2e-crash$i alpine sleep 600 >/dev/null; done
dir=$(mktemp -d "$HOME/.fast-docker-e2e.XXXXXX")
printf 'FROM alpine\nRUN echo layer-data >/kept\n' >"$dir/Dockerfile"
$F build -q -t mac-e2e-crash "$dir" >/dev/null
$F save -o "$dir/image.tar" mac-e2e-crash
$F rmi mac-e2e-crash >/dev/null
$F load -i "$dir/image.tar" >/dev/null
rm -r "$dir"
sleep 7
kill -9 "$(cat ~/.fast-docker/machine/vmhost.pid)"
sleep 1
$F machine start >/dev/null
check "containers survive a killed machine" "6" "$(docker ps -a --filter name=mac-e2e-crash --format '{{.Status}}' 2>&1 | grep -c 'Exited (137)')"
check "networks survive a killed machine" "mac-e2e-crash" "$(docker network ls 2>&1)"
check "volumes survive a killed machine" "mac-e2e-crash" "$(docker volume ls 2>&1)"
check "image layers survive a killed machine" "layer-data" "$(docker run --rm mac-e2e-crash cat /kept 2>&1)"
docker rm -f mac-e2e-crash{1,2,3,4,5,6} >/dev/null
docker rmi mac-e2e-crash >/dev/null
docker volume rm mac-e2e-crash >/dev/null
docker network rm mac-e2e-crash >/dev/null

$F machine stop >/dev/null
$F machine start >/dev/null
sleep 3
cached=$($F run --rm alpine sh -c 'dd if=/dev/zero of=/f bs=1M count=1500 2>/dev/null; cat /f >/dev/null; awk "/^Cached:/ {print int(\$2 / 1024)}" /proc/meminfo')
check "file cache leaves memory to macOS" "yes" "$([ "$cached" -lt 1200 ] && echo yes || echo "$cached MiB")"
check "a process gets memory beyond the first allowance" "rc=0" "$($F run --rm alpine dd if=/dev/zero of=/dev/null bs=1500M count=1 >/dev/null 2>&1; echo "rc=$?")"
boot_id=$($F run --rm alpine cat /proc/sys/kernel/random/boot_id)
$F run -d --name mac-e2e-busy alpine sleep 600 >/dev/null
sleep 65
check "a running container keeps the machine up" "$boot_id" "$($F run --rm alpine cat /proc/sys/kernel/random/boot_id)"
$F rm -f mac-e2e-busy >/dev/null
sleep 65
check "an unused machine restarts to return its memory" "yes" "$([ "$($F run --rm alpine cat /proc/sys/kernel/random/boot_id)" != "$boot_id" ] && echo yes)"

echo "passed=$pass failed=$fail"
[ "$fail" -eq 0 ]
