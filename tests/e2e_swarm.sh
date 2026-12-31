#!/bin/bash
F=${FAST_DOCKER:-target/release/fast-docker}
F=$(cd "$(dirname "$F")" && pwd)/$(basename "$F")
SOCK=/run/fast-docker-swarm.sock
export DOCKER_HOST=unix://$SOCK
D="timeout -s KILL 180 docker-cli"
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

wait_for() {
  local cmd="$1" want="$2"
  for i in $(seq 1 60); do
    [[ "$(eval "$cmd" 2>&1)" == *"$want"* ]] && return 0
    sleep 0.5
  done
  return 1
}

$F system service --socket $SOCK 2>/tmp/swarm-api.log &
API=$!
for i in $(seq 1 100); do [ -S $SOCK ] && break; sleep 0.05; done
$D swarm leave --force >/dev/null 2>&1

check "overlay needs swarm" "not a swarm manager" "$($D network create -d overlay early 2>&1)"
check "swarm init" "is now a manager" "$($D swarm init 2>&1)"
check "info active" "Swarm: active" "$($D info 2>&1)"
check "init twice" "already part of a swarm" "$($D swarm init 2>&1)"
check "join token" "docker swarm join --token SWMTKN-1-" "$($D swarm join-token worker 2>&1)"
check "node ls" "Leader" "$($D node ls 2>&1)"
check "ingress network" "ingress overlay swarm" "$($D network ls --format '{{.Name}} {{.Driver}} {{.Scope}}' 2>&1)"

$D network create -d overlay --attachable appnet >/dev/null
check "overlay network" "overlay   swarm" "$($D network ls --filter name=appnet 2>&1)"
check "overlay subnet" "10.0." "$($D network inspect -f '{{range .IPAM.Config}}{{.Subnet}}{{end}}' appnet 2>&1)"

out=$($D service create --name web --replicas 2 --network appnet -p 18300:80 alpine sh -c 'while true; do echo -e "HTTP/1.0 200 OK\r\n\r\nfrom $(hostname)" | nc -l -p 80; done' 2>&1)
check "service create converges" "converged" "$out"
check "service ls" "2/2" "$($D service ls 2>&1)"
check "service ls ports" "*:18300->80/tcp" "$($D service ls 2>&1)"
check "service ps" "web.2" "$($D service ps web 2>&1)"
check "task containers" "web.1." "$($F ps --format '{{.Names}}' 2>&1)"
r1=$(curl -s --max-time 5 http://127.0.0.1:18300/); r2=$(curl -s --max-time 5 http://127.0.0.1:18300/)
check "ingress routes" "from " "$r1"
check "ingress balances" "different" "$([ "$r1" != "$r2" ] && echo different || echo "same: $r1")"

check "service scale" "converged" "$($D service scale web=3 2>&1)"
check "scaled" "3/3" "$($D service ls --filter name=web 2>&1)"
check "service update" "converged" "$($D service update --env-add MODE=two web 2>&1)"
wait_for "$D service inspect -f '{{.UpdateStatus.State}}' web" "completed"
check "update applied" "completed [MODE=two]" "$($D service inspect -f '{{.UpdateStatus.State}} {{.Spec.TaskTemplate.ContainerSpec.Env}}' web 2>&1)"
check "updated task env" "MODE=two" "$($F exec $($F ps -q -f name=web.1 | head -1) env 2>&1)"
check "rollback" "converged" "$($D service rollback web 2>&1)"
wait_for "$D service inspect -f '{{.UpdateStatus.State}}' web" "rollback_completed"
check "rolled back" "rollback_completed []" "$($D service inspect -f '{{.UpdateStatus.State}} {{.Spec.TaskTemplate.ContainerSpec.Env}}' web 2>&1)"
check "task history" "\\_ web.1" "$($D service ps web 2>&1)"
curl -s --max-time 3 http://127.0.0.1:18300/ >/dev/null
check "service logs" "| GET / HTTP/1.1" "$($D service logs web 2>&1)"
check "service logs task prefix" "web.1." "$($D service logs web 2>&1)"

$D service create -d --name db --network appnet alpine sleep 1d >/dev/null
wait_for "$D service ls --filter name=db" "1/1"
VIP=$($D service inspect -f '{{range .Endpoint.VirtualIPs}}{{.Addr}}{{end}}' db | cut -d/ -f1)
check "service has vip" "10.0." "$VIP"
check "service dns resolves vip" "Address: $VIP" "$($F exec $($F ps -q -f name=web.1 | head -1) nslookup db 2>&1)"
WC=$($F ps -q -f name=web.1 | head -1)
check "vip balances" "3" "$(for i in 1 2 3 4 5 6; do $F exec $WC wget -qO- -T 3 http://web; done | sort -u | wc -l)"
$D service create -d --name rr --endpoint-mode dnsrr --replicas 2 --network appnet alpine sleep 1d >/dev/null
wait_for "$D service ls --filter name=rr" "2/2"
check "dnsrr has no vip" "" "$($D service inspect -f '{{range .Endpoint.VirtualIPs}}{{.Addr}}{{end}}' rr)"
check "dnsrr resolves tasks" "2" "$($F exec $WC nslookup rr 2>&1 | grep -c 'Address: 10.0.')"
check "tasks dns" "Address" "$($F exec $($F ps -q -f name=web.1 | head -1) nslookup tasks.web 2>&1 | tail -3)"
check "attachable overlay run" "Address" "$($D run --rm --network appnet alpine nslookup db 2>&1 | tail -3)"

check "global service" "converged" "$($D service create --name agent --mode global alpine sleep 1d 2>&1)"
check "global ls" "global 1/1" "$($D service ls --filter name=agent --format '{{.Mode}} {{.Replicas}}' 2>&1)"
check "job runs to completion" "job complete" "$($D service create --name job1 --mode replicated-job --replicas 2 alpine true 2>&1)"
check "job completed tasks" "Complete" "$($D service ps job1 2>&1)"

$D service create -d --name flaky --restart-condition on-failure --restart-delay 1s --restart-max-attempts 2 alpine sh -c 'sleep 1; exit 3' >/dev/null
wait_for "$D service ps flaky --format '{{.Error}}' | wc -l" "3"
check "restart on failure" "non-zero exit (3)" "$($D service ps flaky --no-trunc 2>&1)"
sleep 3
check "restart max attempts" "3" "$($D service ps -q flaky | wc -l)"

$D service create -d --name pinned --constraint node.labels.zone==east alpine sleep 1d >/dev/null
wait_for "$D service ps pinned" "Pending"
check "constraint pending" "no suitable node" "$($D service ps --no-trunc pinned 2>&1)"
$D node update --label-add zone=east self >/dev/null
check "node label" "east" "$($D node inspect -f '{{.Spec.Labels.zone}}' self 2>&1)"
wait_for "$D service ls --filter name=pinned" "1/1"
check "constraint satisfied" "1/1" "$($D service ls --filter name=pinned 2>&1)"

$D service create -d --name healthy --health-cmd 'test -f /tmp/ok' --health-interval 1s alpine sh -c 'sleep 2; touch /tmp/ok; sleep 1d' >/dev/null
wait_for "$D service ps healthy --format '{{.CurrentState}}'" "Starting"
check "health starting" "Starting" "$($D service ps healthy --format '{{.CurrentState}}' 2>&1)"
wait_for "$D service ps healthy --format '{{.CurrentState}}'" "Running"
check "health running" "Running" "$($D service ps healthy --format '{{.CurrentState}}' 2>&1)"

$D service create -d --name hostport --publish mode=host,target=80,published=18320 alpine sh -c 'while true; do echo -e "HTTP/1.0 200 OK\r\n\r\nhostmode" | nc -l -p 80; done' >/dev/null
wait_for "curl -s --max-time 2 http://127.0.0.1:18320/" "hostmode"
check "host mode publish" "hostmode" "$(curl -s --max-time 3 http://127.0.0.1:18320/)"

echo -n s3cr3t | $D secret create token - >/dev/null
echo cfgdata > /tmp/swarm-cfg.txt
$D config create appcfg /tmp/swarm-cfg.txt >/dev/null
check "secret ls" "token" "$($D secret ls 2>&1)"
check "secret inspect" "token" "$($D secret inspect -f '{{.Spec.Name}}' token 2>&1)"
check "config inspect data" "cfgdata" "$($D config inspect --pretty appcfg 2>&1)"
$D service create -d --name usesec --secret token --secret source=token,target=/etc/tok,mode=0400 --config source=appcfg,target=/etc/app.cfg alpine sleep 1d >/dev/null
wait_for "$D service ls --filter name=usesec" "1/1"
C=$($F ps -q -f name=usesec.1)
check "secret mounted" "s3cr3t" "$($F exec $C cat /run/secrets/token 2>&1)"
check "secret target mode" "400 s3cr3t" "$($F exec $C sh -c 'stat -c %a /etc/tok; cat /etc/tok' 2>&1 | tr '\n' ' ')"
check "config mounted" "cfgdata" "$($F exec $C cat /etc/app.cfg 2>&1)"
check "secret in use" "is in use by the following service: usesec" "$($D secret rm token 2>&1)"

check "node drain" "Drain" "$($D node update --availability drain self >/dev/null; $D node ls 2>&1)"
wait_for "$D service ls --filter name=db" "0/1"
check "drain stops tasks" "0/1" "$($D service ls --filter name=db 2>&1)"
$D node update --availability active self >/dev/null
wait_for "$D service ls --filter name=db" "1/1"
check "activate restores" "1/1" "$($D service ls --filter name=db 2>&1)"

S=$(mktemp -d)
cat > $S/stack.yml <<'EOF'
version: "3.8"
services:
  api:
    image: alpine
    command: sh -c 'while true; do echo -e "HTTP/1.0 200 OK\r\n\r\nstack-$$(cat /run/secrets/key)" | nc -l -p 8080; done'
    networks: [back]
    secrets: [key]
    environment: [E2E_BY_NAME, E2E_GIVEN=as-written]
    deploy:
      replicas: 2
  edge:
    image: alpine
    command: sleep 1d
    networks: [back]
networks:
  back:
secrets:
  key:
    file: ./key.txt
EOF
echo k1 > $S/key.txt
check "stack deploy" "Creating service app_api" "$(cd $S && $D stack deploy -c stack.yml app 2>&1)"
check "stack ls" "app       2" "$($D stack ls 2>&1)"
wait_for "$D stack services app" "2/2"
check "stack services" "app_api replicated 2/2" "$($D stack services app --format '{{.Name}} {{.Mode}} {{.Replicas}}' 2>&1)"
wait_for "$D stack services app --format '{{.Replicas}}' | sort | head -1" "1/1"
check "stack ps" "app_edge.1" "$($D stack ps app 2>&1)"
check "stack service dns" "stack-k1" "$($F exec $($F ps -q -f name=app_edge.1) wget -qO- -T 3 http://api:8080 2>&1)"
out=$($D stack remove app 2>&1)
check "stack remove" "Removing network app_back" "$out"
check "stack remove clean" "" "$(echo "$out" | grep -i fail)"
check "stack networks gone" "" "$($D network ls --filter label=com.docker.stack.namespace=app -q 2>&1)"
check "builtin networks kept" "ingress" "$($D network ls 2>&1)"

check "service rm" "web" "$($D service rm web 2>&1)"
check "service gone" "no such service: web" "$($D service inspect web 2>&1)"
check "task containers removed" "" "$($F ps -a --format '{{.Names}}' | grep '^web\.')"
check "leave needs force" "--force" "$($D swarm leave 2>&1)"
check "swarm leave" "Node left the swarm" "$($D swarm leave --force 2>&1)"
check "info inactive" "Swarm: inactive" "$($D info 2>&1)"
check "no task containers after leave" "" "$($F ps -a --format '{{.Names}}' | grep -E '^(db|agent|healthy|usesec)\.')"
check "cli swarm init" "is now a manager" "$($F swarm init 2>&1)"
check "cli node ls" "Leader" "$($F node ls 2>&1)"
out=$($F service create --name cweb --replicas 2 -p 18330:80 alpine sh -c 'while true; do echo -e "HTTP/1.0 200 OK\r\n\r\ncli-$(hostname)" | nc -l -p 80; done' 2>&1)
check "cli service create" "converged" "$out"
check "cli service ls" "2/2" "$($F service ls 2>&1)"
check "cli service ps" "cweb.2" "$($F service ps cweb 2>&1)"
check "cli ingress" "cli-" "$(curl -s --max-time 5 http://127.0.0.1:18330/)"
check "cli service update" "converged" "$($F service update --env-add A=1 cweb 2>&1)"
check "cli update applied" "[A=1]" "$($F service inspect -f '{{.Spec.TaskTemplate.ContainerSpec.Env}}' cweb 2>&1)"
check "cli scale" "cweb scaled to 1" "$($F service scale cweb=1 2>&1)"
check "cli rollback" "converged" "$($F service rollback cweb 2>&1)"
check "cli service logs" "| GET / HTTP/1.1" "$($F service logs cweb 2>&1)"
check "cli secret create" "" "$(echo hi | $F secret create s1 - 2>&1 | grep -i error)"
check "cli secret ls" "s1" "$($F secret ls 2>&1)"
check "cli config create" "" "$($F config create c1 /etc/hostname 2>&1 | grep -i error)"
check "cli config inspect" "$(cat /etc/hostname)" "$($F config inspect --pretty c1 2>&1)"
check "docker cli sees cli service" "cweb" "$($D service ls 2>&1)"
check "cli service rm" "cweb" "$($F service rm cweb 2>&1)"
check "cli stack deploy" "Creating service cliapp_api" "$(cd $S && E2E_BY_NAME=from-client $F stack deploy -c stack.yml cliapp 2>&1)"
check "cli stack environment list" '["E2E_BY_NAME=from-client","E2E_GIVEN=as-written"]' "$($F service inspect cliapp_api --format '{{json .Spec.TaskTemplate.ContainerSpec.Env}}' 2>&1)"
check "cli stack ls" "cliapp" "$($F stack ls 2>&1)"
wait_for "$F stack services cliapp --format '{{.Replicas}}' | sort | head -1" "1/1"
check "cli stack services" "cliapp_api replicated 2/2" "$($F stack services cliapp --format '{{.Name}} {{.Mode}} {{.Replicas}}' 2>&1)"
check "cli stack ps" "cliapp_edge.1" "$($F stack ps cliapp 2>&1)"
check "cli stack vip dns" "stack-k1" "$($F exec $($F ps -q -f name=cliapp_edge.1) wget -qO- -T 3 http://api:8080 2>&1)"
check "cli stack redeploy updates" "Updating service cliapp_api" "$(cd $S && E2E_BY_NAME=from-client $F stack deploy -c stack.yml cliapp 2>&1)"
out=$($F stack rm cliapp 2>&1)
check "cli stack rm" "Removing network cliapp_back" "$out"
check "cli stack rm clean" "" "$(echo "$out" | grep -i fail)"
check "cli stack gone" "Nothing found in stack: cliapp" "$($F stack rm cliapp 2>&1)"
check "docker cli sees no cli stack" "" "$($D stack ls 2>&1 | grep cliapp)"
check "cli swarm leave" "Node left the swarm." "$($F swarm leave --force 2>&1)"
rm -rf $S /tmp/swarm-cfg.txt
kill $API
echo "passed=$pass failed=$fail"
[ $fail -eq 0 ] || { printf '%s\n' "${failed[@]}"; exit 1; }
