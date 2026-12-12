#!/bin/bash
F=${FAST_DOCKER:-target/release/fast-docker}
F=$(cd "$(dirname "$F")" && pwd)/$(basename "$F")
BR=fdswbr
export FAST_DOCKER_DATAPATH_KEY_INTERVAL=15
NET=192.168.77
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
  for i in $(seq 1 80); do
    [[ "$(eval "$cmd" 2>&1)" == *"$want"* ]] && return 0
    sleep 0.5
  done
  return 1
}

node() {
  local i=$1
  shift
  nsenter --net=/run/netns/fdsw$i unshare --uts sh -c 'hostname node'$i'; FAST_DOCKER_ROOT=/var/lib/fdsw'$i' exec "$@"' sh timeout -s KILL 120 "$F" "$@"
}

teardown() {
  [ -n "$SIGNER" ] && kill $SIGNER 2>/dev/null
  for i in 1 2; do
    pkill -f "socket /run/fdsw$i.sock" 2>/dev/null
    rm -f /run/fdsw$i.sock
  done
  for i in 1 2 3; do
    node $i swarm leave --force >/dev/null 2>&1
    for c in $(node $i ps -aq 2>/dev/null); do node $i rm -f "$c" >/dev/null 2>&1; done
    [ -f /var/lib/fdsw$i/swarm/swarmd.pid ] && kill -9 "$(cat /var/lib/fdsw$i/swarm/swarmd.pid)" 2>/dev/null
    ip netns del fdsw$i 2>/dev/null
    umount -l /var/lib/fdsw$i 2>/dev/null
    rm -rf /var/lib/fdsw$i
  done
  ip link del $BR 2>/dev/null
}

teardown
ip link add $BR type bridge && ip addr add $NET.1/24 dev $BR && ip link set $BR up
"$F" pull -q alpine >/dev/null
for i in 1 2 3; do
  ip netns add fdsw$i
  ip link add fdsw$i-h type veth peer name eth0 netns fdsw$i
  ip link set fdsw$i-h master $BR up
  ip netns exec fdsw$i ip addr add $NET.1$i/24 dev eth0
  ip netns exec fdsw$i ip link set eth0 up
  ip netns exec fdsw$i ip link set lo up
  ip netns exec fdsw$i ip route add default via $NET.1
  mkdir -p /var/lib/fdsw$i
  mount -t tmpfs tmpfs /var/lib/fdsw$i
  "$F" save alpine | node $i load >/dev/null
done

check "init" "is now a manager" "$(node 1 swarm init --advertise-addr $NET.11 2>&1)"
WT=$(node 1 swarm join-token -q worker)
check "join bad token" "A valid join token is necessary" "$(node 2 swarm join --token "${WT%?}$([ "${WT: -1}" = 0 ] && echo 1 || echo 0)" $NET.11:2377 2>&1)"
for i in 1 2; do
  nsenter --net=/run/netns/fdsw$i unshare --uts sh -c 'hostname node'$i'; FAST_DOCKER_ROOT=/var/lib/fdsw'$i' exec "$@"' sh "$F" system service --socket /run/fdsw$i.sock 2>/dev/null &
  for k in $(seq 1 100); do [ -S /run/fdsw$i.sock ] && break; sleep 0.05; done
done
check "docker cli join" "This node joined a swarm as a worker." "$(DOCKER_HOST=unix:///run/fdsw2.sock timeout 60 docker-cli swarm join --token "$WT" $NET.11:2377 2>&1)"
CERTS=/var/lib/fdsw2/swarm/certificates
check "worker cert issued" "OK" "$(openssl verify -CAfile $CERTS/swarm-root-ca.crt $CERTS/swarm-node.crt 2>&1)"
check "worker cert role" "OU = swarm-worker" "$(openssl x509 -noout -subject -in $CERTS/swarm-node.crt 2>&1)"
D=$(echo "$WT" | cut -d- -f3)
BAD="SWMTKN-1-$( [ "${D:0:1}" = 0 ] && echo 1 || echo 0 )${D:1}-$(echo "$WT" | cut -d- -f4)"
check "join wrong CA digest" "remote CA does not match fingerprint" "$(node 3 swarm join --token "$BAD" $NET.11 2>&1)"
check "join node3" "This node joined a swarm as a worker." "$(node 3 swarm join --token "$WT" $NET.11 2>&1)"
check "join twice" "already part of a swarm" "$(node 3 swarm join --token "$WT" $NET.11 2>&1)"
wait_for "node 1 node ls --format '{{.Hostname}} {{.Status}}' | grep -c Ready" "3"
out=$(node 1 node ls --format '{{.Hostname}} {{.Status}} {{.ManagerStatus}}' 2>&1)
check "node ls manager" "node1 Ready Leader" "$out"
check "node ls worker2" "node2 Ready" "$out"
check "node ls worker3" "node3 Ready" "$out"
check "worker cannot list" "Worker nodes can't be used to view or modify cluster state" "$(node 2 node ls 2>&1)"
check "docker cli node ls" "node2 Ready Active" "$(DOCKER_HOST=unix:///run/fdsw1.sock timeout 60 docker-cli node ls --format '{{.Hostname}} {{.Status}} {{.Availability}}' 2>&1)"
check "docker cli worker info" "Is Manager: false" "$(DOCKER_HOST=unix:///run/fdsw2.sock timeout 60 docker-cli info 2>&1)"
check "worker info" "Is Manager: false" "$(node 2 info 2>&1)"
check "worker info manager addr" "$NET.11:2377" "$(node 2 info 2>&1)"
check "manager info nodes" "Nodes: 3" "$(node 1 info 2>&1)"
check "worker overlay create refused" "not a swarm manager" "$(node 2 network create -d overlay nope 2>&1)"
check "docker cli swarm ca" "BEGIN CERTIFICATE" "$(DOCKER_HOST=unix:///run/fdsw1.sock timeout 60 docker-cli swarm ca 2>&1)"
out=$(node 1 swarm ca --rotate 2>&1)
check "ca rotate progress" "rotated CA certificates: [==================================================>] 3/3 nodes" "$out"
check "ca rotate prints root" "BEGIN CERTIFICATE" "$out"
check "rotated root on worker" "same" "$(cmp -s /var/lib/fdsw1/swarm/certificates/swarm-root-ca.crt /var/lib/fdsw3/swarm/certificates/swarm-root-ca.crt && echo same)"
check "rotated cert verifies" "OK" "$(openssl verify -CAfile /var/lib/fdsw3/swarm/certificates/swarm-root-ca.crt /var/lib/fdsw3/swarm/certificates/swarm-node.crt 2>&1)"
check "token digest follows CA" "changed" "$([ "$(node 1 swarm join-token -q worker)" != "$WT" ] && echo changed)"
check "info force rotate" "Force Rotate: 1" "$(node 1 info 2>&1)"
check "manager presents swarm cert" "OU = swarm-manager" "$(openssl s_client -connect $NET.11:2377 </dev/null 2>/dev/null | openssl x509 -noout -subject 2>&1)"
check "unauthenticated peer denied" "Permission denied" "$(python3 - $NET.11 <<'PY'
import json, socket, ssl, struct, sys
ctx = ssl.create_default_context()
ctx.check_hostname = False
ctx.verify_mode = ssl.CERT_NONE
s = ctx.wrap_socket(socket.create_connection((sys.argv[1], 2377)))
d = json.dumps({"method": "sync", "body": {"NodeID": "x"}}).encode()
s.sendall(struct.pack(">I", len(d)) + d)
n = struct.unpack(">I", s.recv(4))[0]
b = b""
while len(b) < n:
    b += s.recv(n - len(b))
print(b.decode())
PY
)"
EXT=$(mktemp -d)
openssl ecparam -name prime256v1 -genkey -noout -out $EXT/ca.key 2>/dev/null
openssl req -x509 -new -key $EXT/ca.key -subj /CN=external-ca -days 365 -out $EXT/ca.crt -addext basicConstraints=critical,CA:TRUE -addext keyUsage=critical,keyCertSign,cRLSign,digitalSignature 2>/dev/null
python3 tests/swarm/cfssl_signer.py $EXT/ca.crt $EXT/ca.key 18888 &
SIGNER=$!
sleep 0.5
out=$(node 1 swarm ca --rotate --ca-cert $EXT/ca.crt --external-ca protocol=cfssl,url=http://$NET.1:18888/api/v1/cfssl/sign 2>&1)
check "external ca rotate" "rotated CA certificates: [==================================================>] 3/3 nodes" "$out"
check "external root on worker" "CN = external-ca" "$(openssl x509 -noout -subject -in /var/lib/fdsw3/swarm/certificates/swarm-root-ca.crt 2>&1)"
check "external ca signs worker cert" "issuer=CN = external-ca" "$(openssl x509 -noout -issuer -in /var/lib/fdsw3/swarm/certificates/swarm-node.crt 2>&1)"
check "external signed cert verifies" "OK" "$(openssl verify -CAfile $EXT/ca.crt /var/lib/fdsw3/swarm/certificates/swarm-node.crt 2>&1)"
check "ca key flag needs cert" "--ca-key is only allowed with --ca-cert" "$(node 1 swarm ca --rotate --ca-key $EXT/ca.key 2>&1)"
out=$(node 1 swarm ca --rotate 2>&1)
check "rotate away from keyless external ca" "rotated CA certificates: [==================================================>] 3/3 nodes" "$out"
check "new internal root active" "CN = swarm-ca" "$(openssl x509 -noout -subject -in /var/lib/fdsw3/swarm/certificates/swarm-root-ca.crt 2>&1)"
WT=$(node 1 swarm join-token -q worker)

node 1 network create -d overlay mnet >/dev/null
printf multisecret | node 1 secret create msec - >/dev/null
check "service create" "converged" "$(node 1 service create --name mweb --replicas 3 --network mnet --secret msec -p 18500:80 alpine sh -c 'while true; do echo -e "HTTP/1.0 200 OK\r\n\r\nfrom $(hostname)" | nc -l -p 80; done' 2>&1)"
out=$(node 1 service ps mweb --format '{{.Node}} {{.CurrentState}}' 2>&1)
check "spread node1" "node1 Running" "$out"
check "spread node2" "node2 Running" "$out"
check "spread node3" "node3 Running" "$out"
check "service ls" "3/3" "$(node 1 service ls 2>&1)"
check "node ps worker" "mweb." "$(node 1 node ps node2 2>&1)"
check "worker runs task" "mweb." "$(node 2 ps --format '{{.Names}}' 2>&1)"
check "secret on worker" "multisecret" "$(node 3 exec "$(node 3 ps -q -f name=mweb)" cat /run/secrets/msec 2>&1)"

seen=""
for ip in $NET.11 $NET.12 $NET.13; do
  for k in 1 2 3; do seen+="$(curl -s --max-time 5 http://$ip:18500/)"$'\n'; done
done
check "routing mesh all nodes" "9" "$(echo "$seen" | grep -c '^from ')"
check "routing mesh balances" "3" "$(echo "$seen" | grep '^from ' | sort -u | wc -l)"

c2=$(node 2 ps -q -f name=mweb)
wait_for "node 2 exec $c2 nslookup tasks.mweb 2>&1 | grep -c '^Address: 10\.'" "3"
check "vip across nodes" "3" "$(for k in 1 2 3 4 5 6; do node 2 exec $c2 wget -qO- -T 3 http://mweb/; done | grep '^from ' | sort -u | wc -l)"
check "tasks dns across nodes" "3" "$(node 2 exec $c2 nslookup tasks.mweb 2>&1 | grep -c '^Address: 10\.')"
node 1 network create -d overlay --opt encrypted enet >/dev/null
check "encrypted network option" "encrypted" "$(node 1 network inspect -f '{{json .Options}}' enet 2>&1)"
check "encrypted service" "converged" "$(node 1 service create --name eweb --replicas 3 --network enet alpine sh -c 'while true; do echo -e "HTTP/1.0 200 OK\r\n\r\nenc $(hostname)" | nc -l -p 80; done' 2>&1)"
ce=$(node 2 ps -q -f name=eweb)
wait_for "node 2 exec $ce nslookup tasks.eweb 2>&1 | grep -c '^Address: 10\.'" "3"
check "encrypted overlay reaches all nodes" "3" "$(for k in 1 2 3 4 5 6; do node 2 exec $ce wget -qO- -T 3 http://eweb/; done | grep '^enc ' | sort -u | wc -l)"
check "ipsec SAs programmed" "rfc4106(gcm(aes))" "$(nsenter --net=/run/netns/fdsw2 ip xfrm state 2>&1)"
check "ipsec carries vxlan" "yes" "$(nsenter --net=/run/netns/fdsw2 ip -s xfrm state | awk '/lifetime current/{getline; if ($1+0 > 0) n++} END{print (n>0?"yes":"no")}')"
check "plain vxlan dropped on encrypted vni" "DROP" "$(nsenter --net=/run/netns/fdsw2 iptables -S FAST-DOCKER-SWARM-ENC 2>&1)"
EVNI=$(node 1 network inspect -f '{{index .Options "com.docker.network.driver.overlay.vxlanid_list"}}' enet)
MVNI=$(node 1 network inspect -f '{{index .Options "com.docker.network.driver.overlay.vxlanid_list"}}' mnet)
marks=$(nsenter --net=/run/netns/fdsw2 iptables -t mangle -S FAST-DOCKER-SWARM-ENC-MARK 2>&1)
check "only encrypted vni marked" "yes" "$([[ $marks == *"=$(printf '0x%x' $EVNI)\""* && $marks != *"=$(printf '0x%x' $MVNI)\""* ]] && echo yes || echo "$marks")"
check "ipsec policy keyed by mark" "mark 0xd0c4e3" "$(nsenter --net=/run/netns/fdsw2 ip xfrm policy 2>&1)"
spis() { nsenter --net=/run/netns/fdsw2 ip xfrm state | grep -o 'spi 0x[0-9a-f]*' | sort | tr '\n' ' '; }
before=$(spis)
wait_for "[ \"\$(spis)\" != \"$before\" ] && echo rotated" "rotated"
check "datapath keys rotate" "rotated" "$([ "$(spis)" != "$before" ] && echo rotated)"
check "traffic survives key rotation" "3" "$(for k in 1 2 3 4 5 6; do node 2 exec $ce wget -qO- -T 3 http://eweb/; done | grep '^enc ' | sort -u | wc -l)"
node 1 service rm eweb >/dev/null
for k in 1 2 3; do curl -s --max-time 5 http://$NET.12:18500/ >/dev/null; done
out=$(node 1 service logs mweb 2>&1)
check "logs from node2" "@node2" "$out"
check "logs from node3" "@node3" "$out"
check "logs from node1" "@node1" "$out"
node 1 service logs -f --tail 0 mweb >/tmp/fdsw-follow.txt 2>&1 &
LF=$!
sleep 1.5
for k in 1 2 3; do curl -s --max-time 5 http://$NET.11:18500/ >/dev/null; done
sleep 1.5
kill $LF 2>/dev/null
check "logs follow across nodes" "GET / HTTP" "$(cat /tmp/fdsw-follow.txt)"

check "global service" "converged" "$(node 1 service create --name mglob --mode global alpine sleep 1d 2>&1)"
check "global on all nodes" "3/3" "$(node 1 service ls --filter name=mglob 2>&1)"

node 1 node update --availability drain node3 >/dev/null
wait_for "node 1 service ps mweb --filter desired-state=running --format '{{.Node}}' | grep -c node3" "0"
check "drain moves tasks" "0" "$(node 1 service ps mweb --filter desired-state=running --format '{{.Node}}' | grep -c node3)"
wait_for "node 3 ps -q -f name=mweb | wc -l" "0"
check "drained worker stops task" "0" "$(node 3 ps -q -f name=mweb | wc -l)"
check "drain global" "2/2" "$(node 1 service ls --filter name=mglob 2>&1)"
node 1 node update --availability active node3 >/dev/null

kill -9 "$(cat /var/lib/fdsw2/swarm/swarmd.pid)"
wait_for "node 1 node ls --format '{{.Hostname}} {{.Status}}'" "node2 Down"
check "heartbeat down" "node2 Down" "$(node 1 node ls --format '{{.Hostname}} {{.Status}}' 2>&1)"
wait_for "node 1 service ps mweb --filter desired-state=running --format '{{.Node}} {{.CurrentState}}' | grep -c 'Running'" "3"
check "rescheduled off down node" "0" "$(node 1 service ps mweb --filter desired-state=running --format '{{.Node}}' | grep -c node2)"
node 2 ps >/dev/null 2>&1
wait_for "node 1 node ls --format '{{.Hostname}} {{.Status}}'" "node2 Ready"
check "node recovers" "node2 Ready" "$(node 1 node ls --format '{{.Hostname}} {{.Status}}' 2>&1)"
wait_for "node 2 ps -q -f name=mweb | wc -l" "0"
check "recovered node stops stale task" "0" "$(node 2 ps -q -f name=mweb | wc -l)"

check "node rm ready refused" "is not down and can't be removed" "$(node 1 node rm node3 2>&1)"
check "worker leave" "Node left the swarm." "$(node 3 swarm leave 2>&1)"
check "left worker clean" "0" "$(node 3 ps -aq | wc -l)"
check "left worker no overlay" "0" "$(node 3 network ls --format '{{.Driver}}' | grep -c overlay)"
wait_for "node 1 node ls --format '{{.Hostname}} {{.Status}}'" "node3 Down"
check "node rm" "node3" "$(node 1 node rm node3 2>&1)"
check "node gone" "0" "$(node 1 node ls --format '{{.Hostname}}' | grep -c node3)"
check "rejoin" "This node joined a swarm as a worker." "$(node 3 swarm join --token "$WT" $NET.11:2377 2>&1)"
wait_for "node 1 service ls --filter name=mglob" "3/3"
check "rejoined runs global task" "3/3" "$(node 1 service ls --filter name=mglob 2>&1)"

check "service rm" "mweb" "$(node 1 service rm mweb mglob 2>&1)"
wait_for "node 2 ps -aq | wc -l" "0"
check "service rm cleans workers" "0" "$(node 2 ps -aq | wc -l)"

check "promote" "Node node2 promoted to a manager in the swarm." "$(node 1 node promote node2 node3 2>&1)"
wait_for "node 2 node ls --format '{{.Hostname}} {{.ManagerStatus}}'" "node3 Reachable"
out=$(node 2 node ls --format '{{.Hostname}} {{.ManagerStatus}}' 2>&1)
check "follower sees leader" "node1 Leader" "$out"
check "follower sees peers" "node2 Reachable" "$out"
check "manager info" "Managers: 3" "$(node 3 info 2>&1)"
wait_for "openssl x509 -noout -subject -in $CERTS/swarm-node.crt" "OU = swarm-manager"
check "promoted cert role" "OU = swarm-manager" "$(openssl x509 -noout -subject -in $CERTS/swarm-node.crt 2>&1)"
check "autolock on" "SWMKEY-1-" "$(node 1 swarm update --autolock=true 2>&1)"
UK=$(node 1 swarm unlock-key -q)
wait_for "node 2 swarm unlock-key -q" "$UK"
check "unlock key replicated" "$UK" "$(node 2 swarm unlock-key -q 2>&1)"
check "node key sealed" "FDKENC1" "$(head -c 7 $CERTS/swarm-node.key)"
kill -9 "$(cat /var/lib/fdsw2/swarm/swarmd.pid)"
node 2 ps >/dev/null 2>&1
check "restarted manager locked" "Swarm: locked" "$(node 2 info 2>&1)"
check "locked manager refuses" "Swarm is encrypted and needs to be unlocked" "$(node 2 service ls 2>&1)"
check "unlock wrong key" "invalid key" "$(echo SWMKEY-1-wrong | node 2 swarm unlock 2>&1)"
echo "$UK" | node 2 swarm unlock
check "unlocked manager works" "node2" "$(node 2 node ls --format '{{.Hostname}}' 2>&1)"
check "docker cli unlock-key" "$UK" "$(DOCKER_HOST=unix:///run/fdsw1.sock timeout 60 docker-cli swarm unlock-key 2>&1)"
check "autolock off" "Swarm updated." "$(node 1 swarm update --autolock=false 2>&1)"
wait_for "node 2 swarm unlock-key 2>&1" "no unlock key is set"
check "autolock off replicated" "no unlock key is set" "$(node 2 swarm unlock-key 2>&1)"
check "node key unsealed" "-----BEGIN" "$(head -c 10 $CERTS/swarm-node.key)"
check "create via follower" "converged" "$(node 3 service create --name mm --replicas 3 alpine sleep 1d 2>&1)"
check "replicated to other follower" "mm replicated 3/3" "$(node 2 service ls --format '{{.Name}} {{.Mode}} {{.Replicas}}' 2>&1)"
check "network via follower" "overlay" "$(node 2 network create -d overlay fnet 2>&1 >/dev/null; node 1 network ls --filter name=fnet --format '{{.Driver}}' 2>&1)"
check "manager leave guarded" "participating as a manager" "$(node 2 swarm leave 2>&1)"

kill -9 "$(cat /var/lib/fdsw1/swarm/swarmd.pid)"
wait_for "node 2 node ls --format '{{.Hostname}} {{.ManagerStatus}}' | grep Leader | grep -vc node1" "1"
ldr=$(node 2 node ls --format '{{.Hostname}} {{.ManagerStatus}}' 2>/dev/null | grep Leader | cut -d' ' -f1)
check "failover elects new leader" "yes" "$([[ $ldr == node2 || $ldr == node3 ]] && echo yes || echo "leader=$ldr")"
check "state survives failover" "mm replicated 3/3" "$(node 2 service ls --format '{{.Name}} {{.Mode}} {{.Replicas}}' 2>&1)"
check "write after failover" "converged" "$(node 3 service scale mm=4 2>&1)"
node 1 ps >/dev/null 2>&1
wait_for "node 1 node ls --format '{{.Hostname}} {{.ManagerStatus}}'" "node1 Reachable"
check "old leader rejoins as follower" "node1 Reachable" "$(node 1 node ls --format '{{.Hostname}} {{.ManagerStatus}}' 2>&1)"
wait_for "node 1 service ls --filter name=mm" "4/4"
check "old leader sees new state" "4/4" "$(node 1 service ls --filter name=mm 2>&1)"

kill -9 "$(cat /var/lib/fdsw2/swarm/swarmd.pid)" "$(cat /var/lib/fdsw3/swarm/swarmd.pid)"
wait_for "node 1 service ls" "does not have a leader"
check "quorum loss" "The swarm does not have a leader" "$(node 1 service ls 2>&1)"
check "force new cluster" "is now a manager" "$(node 1 swarm init --force-new-cluster 2>&1)"
check "state after force new cluster" "mm" "$(node 1 service ls --format '{{.Name}}' 2>&1)"
check "single leader after force" "node1 Leader" "$(node 1 node ls --format '{{.Hostname}} {{.ManagerStatus}}' 2>&1)"
node 2 ps >/dev/null 2>&1
node 3 ps >/dev/null 2>&1
wait_for "node 2 node ls 2>&1" "Worker nodes can't be used"
check "stale managers rejoin as workers" "Worker nodes can't be used" "$(node 2 node ls 2>&1)"
wait_for "node 1 node ls --format '{{.Hostname}} {{.Status}}'" "node3 Ready"

check "demote refused on last manager" "attempting to demote the last manager" "$(node 1 node demote node1 2>&1)"
check "leave worker for manager join" "Node left the swarm." "$(node 3 swarm leave 2>&1)"
wait_for "node 1 node ls --format '{{.Hostname}} {{.Status}}'" "node3 Down"
node 1 node rm node3 >/dev/null 2>&1
MT=$(node 1 swarm join-token -q manager)
check "join as manager" "This node joined a swarm as a manager." "$(node 3 swarm join --token "$MT" $NET.11:2377 2>&1)"
wait_for "node 1 node ls --format '{{.Hostname}} {{.ManagerStatus}}'" "node3 Reachable"
check "joined manager reachable" "node3 Reachable" "$(node 1 node ls --format '{{.Hostname}} {{.ManagerStatus}}' 2>&1)"
check "joined manager serves reads" "mm" "$(node 3 service ls --format '{{.Name}}' 2>&1)"
check "demote" "Manager node3 demoted in the swarm." "$(node 1 node demote node3 2>&1)"
wait_for "node 3 node ls 2>&1" "Worker nodes can't be used"
check "demoted node is worker" "Worker nodes can't be used" "$(node 3 node ls 2>&1)"
check "service rm multi-manager" "mm" "$(node 1 service rm mm 2>&1)"
rm -f /tmp/fdsw-follow.txt
teardown
echo "passed=$pass failed=$fail"
[ $fail -eq 0 ] || { printf '%s\n' "${failed[@]}"; exit 1; }
