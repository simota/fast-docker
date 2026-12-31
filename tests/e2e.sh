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

cleanup() {
  $F rm -f $($F ps -aq) >/dev/null 2>&1
}
cleanup

check "run echo" "hello" "$($F run --rm alpine echo hello)"
$F run --rm alpine sh -c 'exit 7'
check "exit code" "7" "$?"
out=$($F run --rm alpine nosuchcmd 2>&1)
code=$?
check "not found message" 'executable file not found in $PATH' "$out"
check "not found code" "127" "$code"

check "stdin pipe" "piped" "$(echo piped | $F run --rm -i alpine cat)"
check "env" "BAR" "$($F run --rm -e FOO=BAR alpine sh -c 'echo $FOO')"
check "workdir" "/tmp" "$($F run --rm -w /tmp alpine pwd)"
check "user" "uid=1000" "$($F run --rm -u 1000:1000 alpine id)"
check "user name" "uid=65534(nobody)" "$($F run --rm -u nobody alpine id)"
check "hostname" "myhost" "$($F run --rm -h myhost alpine hostname)"
check "entrypoint" "x y" "$($F run --rm --entrypoint echo alpine x y)"
check "stderr" "to-stderr" "$($F run --rm alpine sh -c 'echo to-stderr >&2' 2>&1 >/dev/null)"
check "pid 1" "1" "$($F run --rm alpine sh -c 'echo $$')"
check "readonly rootfs" "Read-only file system" "$($F run --rm --read-only alpine touch /x 2>&1)"
check "tmpfs" "tmpfs" "$($F run --rm --tmpfs /data alpine sh -c 'mount | grep /data')"
check "memory limit" "67108864" "$($F run --rm -m 64m alpine cat /sys/fs/cgroup/memory.max)"
check "cpus" "50000 100000" "$($F run --rm --cpus 0.5 alpine cat /sys/fs/cgroup/cpu.max)"
check "pids limit" "20" "$($F run --rm --pids-limit 20 alpine cat /sys/fs/cgroup/pids.max)"
check "caps default" "00000000a80425fb" "$($F run --rm alpine grep CapEff /proc/self/status)"
check "caps drop all" "0000000000000000" "$($F run --rm --cap-drop ALL alpine grep CapEff /proc/self/status)"
check "privileged caps" "000001ffffffffff" "$($F run --rm --privileged alpine grep CapEff /proc/self/status)"
check "seccomp" "Seccomp:	2" "$($F run --rm alpine grep Seccomp: /proc/self/status)"
check "masked kcore" "0" "$($F run --rm alpine sh -c 'if [ -e /proc/kcore ]; then wc -c < /proc/kcore; else echo 0; fi')"
check "init" "docker-init" "$($F run --rm --init alpine ps -o args 2>&1 | head -2)"
check "oom" "true" "$($F run --name oomer -m 8m alpine sh -c 'x=a; while true; do x=$x$x; done' >/dev/null 2>&1; $F inspect -f '{{.State.OOMKilled}}' oomer)"
$F rm oomer >/dev/null

mkdir -p /tmp/bindsrc && echo bound > /tmp/bindsrc/f
check "bind mount" "bound" "$($F run --rm -v /tmp/bindsrc:/mnt alpine cat /mnt/f)"
check "bind ro" "Read-only" "$($F run --rm -v /tmp/bindsrc:/mnt:ro alpine touch /mnt/g 2>&1)"
$F volume rm -f e2evol >/dev/null 2>&1
$F run --rm -v e2evol:/data alpine sh -c 'echo persisted > /data/x'
check "named volume" "persisted" "$($F run --rm -v e2evol:/data alpine cat /data/x)"
check "volume ls" "e2evol" "$($F volume ls)"
check "volume copy-up" "passwd" "$($F run --rm -v e2evol2:/etc alpine ls /etc)"
$F volume rm e2evol e2evol2 >/dev/null

id=$($F run -d --name web alpine sh -c 'echo started; sleep 1000')
check "detached id" "64" "${#id}"
sleep 0.2
check "ps running" "web" "$($F ps)"
check "ps status" "Up" "$($F ps --format '{{.Status}}')"
check "logs" "started" "$($F logs web)"
check "exec" "inside" "$($F exec web echo inside)"
check "exec env" "/root" "$($F exec web sh -c 'echo $HOME')"
check "exec -e takes a value from the client by name" "[from-client]" "$(E2E_BY_NAME=from-client $F exec -e E2E_BY_NAME web sh -c 'echo "[$E2E_BY_NAME]"')"
check "exec -e leaves out a name the client has not set" "count=0" "count=$($F exec -e E2E_NOT_SET web env | grep -c E2E_NOT_SET)"
check "exec pid ns" "sleep 1000" "$($F exec web ps)"
$F exec web sh -c 'exit 5'
check "exec exit code" "5" "$?"
check "exec user" "uid=405" "$($F exec -u guest web id)"
check "exec workdir" "/etc" "$($F exec -w /etc web pwd)"
check "inspect pid" "running" "$($F inspect -f '{{.State.Status}}' web)"
bridge_prefix=$($F network inspect -f '{{range .IPAM.Config}}{{.Subnet}}{{end}}' bridge | cut -d. -f1-2)
check "inspect ip" "$bridge_prefix." "$($F inspect -f '{{range .NetworkSettings.Networks}}{{.IPAddress}}{{end}}' web)"
check "top" "sleep 1000" "$($F top web)"
check "stats" "web" "$($F stats --no-stream web)"
$F pause web
check "pause" "paused" "$($F inspect -f '{{.State.Status}}' web)"
$F unpause web
check "unpause" "running" "$($F inspect -f '{{.State.Status}}' web)"
start=$(date +%s%N)
$F stop -t 1 web >/dev/null
end=$(date +%s%N)
check "stop" "exited" "$($F inspect -f '{{.State.Status}}' web)"
check "stop exit code" "137" "$($F inspect -f '{{.State.ExitCode}}' web)"
$F start web >/dev/null
check "restart start" "running" "$($F inspect -f '{{.State.Status}}' web)"
check "logs after restart" "started
started" "$($F logs web)"
check "rm running fails" "container is running" "$($F rm web 2>&1)"
$F rm -f web >/dev/null
check "rm -f" "" "$($F ps -aq --filter name=web)"
check "name conflict" "already in use" "$($F create --name dup alpine true >/dev/null; $F create --name dup alpine true 2>&1)"
$F rm dup >/dev/null

$F run -d --name sig alpine sh -c 'trap "echo got-term; exit 0" TERM; while true; do sleep 0.1; done' >/dev/null
sleep 0.3
$F stop sig >/dev/null
check "graceful stop" "got-term" "$($F logs sig)"
check "graceful exit" "0" "$($F inspect -f '{{.State.ExitCode}}' sig)"
$F rm sig >/dev/null

check "outbound network" "200" "$($F run --rm alpine sh -c 'wget -q -S -O /dev/null http://example.com 2>&1 | grep HTTP/ | head -1')"
check "dns" "Address" "$($F run --rm alpine nslookup example.com 2>&1)"
$F run -d --name srv -p 18080:80 alpine sh -c 'while true; do echo -e "HTTP/1.0 200 OK\r\n\r\nfrom-container" | nc -l -p 80; done' >/dev/null
sleep 0.5
check "port publish" "from-container" "$(curl -s --max-time 5 http://127.0.0.1:18080/)"
check "port cmd" "80/tcp -> 0.0.0.0:18080" "$($F port srv)"
check "ps ports" "0.0.0.0:18080->80/tcp" "$($F ps)"
$F rm -f srv >/dev/null
$F run -d --name rnd -p 80 alpine sleep 100 >/dev/null
check "random port" "0.0.0.0:" "$($F port rnd 80)"
$F rm -f rnd >/dev/null

$F network rm e2enet >/dev/null 2>&1
$F network create e2enet >/dev/null
$F run -d --name peer1 --network e2enet alpine sleep 1000 >/dev/null
check "user network dns" "peer1" "$($F run --rm --network e2enet alpine sh -c 'ping -c1 -W2 peer1')"
check "network inspect" "peer1" "$($F network inspect e2enet)"
$F rm -f peer1 >/dev/null
$F network rm e2enet >/dev/null
check "host network" "fast-docker0" "$($F run --rm --network host alpine ip link)"
check "none network" "1: lo" "$($F run --rm --network none alpine ip link)"

$F run -d --name rs --restart on-failure:2 alpine sh -c 'exit 1' >/dev/null
sleep 2
check "restart count" "2" "$($F inspect -f '{{.RestartCount}}' rs)"
$F rm -f rs >/dev/null

check "tty" "/dev/pts/0" "$(script -qec "$F run --rm -t alpine tty" /dev/null | tr -d '\r')"
check "exec tty" "/dev/pts/" "$($F run -d --name tt alpine sleep 100 >/dev/null; script -qec "$F exec -t tt tty" /dev/null | tr -d '\r'; $F rm -f tt >/dev/null)"

$F run -d --name hc --health-cmd "test -f /tmp/ok" --health-interval 300ms --health-retries 2 alpine sh -c "sleep 1.5; touch /tmp/ok; sleep 100" >/dev/null
sleep 0.9
check "health unhealthy" "unhealthy" "$($F inspect -f '{{.State.Health.Status}}' hc)"
sleep 1.5
check "health healthy" "healthy 0" "$($F inspect -f '{{.State.Health.Status}} {{.State.Health.FailingStreak}}' hc)"
check "health ps" "(healthy)" "$($F ps)"
$F rm -f hc >/dev/null

$F run -d --name upd alpine sleep 100 >/dev/null
$F update -m 32m --cpus 0.25 --pids-limit 7 --restart on-failure:3 upd >/dev/null
check "update memory" "33554432" "$($F exec upd cat /sys/fs/cgroup/memory.max)"
check "update cpus" "25000 100000" "$($F exec upd cat /sys/fs/cgroup/cpu.max)"
check "update pids" "7" "$($F exec upd cat /sys/fs/cgroup/pids.max)"
check "update restart" "on-failure 3" "$($F inspect -f '{{.HostConfig.RestartPolicy.Name}} {{.HostConfig.RestartPolicy.MaximumRetryCount}}' upd)"
$F rm -f upd >/dev/null

$F run -d --name vsrc -v vfvol:/shared alpine sh -c 'echo from-src > /shared/f; sleep 100' >/dev/null
sleep 0.3
check "volumes-from" "from-src" "$($F run --rm --volumes-from vsrc alpine cat /shared/f)"
check "volumes-from ro" "Read-only" "$($F run --rm --volumes-from vsrc:ro alpine touch /shared/g 2>&1)"
check "link" "linked" "$($F run --rm --link vsrc:linked alpine cat /etc/hosts)"
check "link ping" "1 packets received" "$($F run --rm --link vsrc:linked alpine ping -c1 -W2 linked)"
$F rm -f vsrc >/dev/null
$F volume rm vfvol >/dev/null

$F run -d --name rot --log-opt max-size=2k --log-opt max-file=3 alpine sh -c 'i=0; while [ $i -lt 300 ]; do echo line-$i; i=$((i+1)); done; sleep 100' >/dev/null
sleep 1
check "log rotation files" "3" "$(ls $(dirname $($F inspect -f '{{.LogPath}}' rot)) | grep -c json.log)"
check "log rotation tail" "line-299" "$($F logs --tail 1 rot)"
check "log rotation bounded" "yes" "$([ $(cat $($F inspect -f '{{.LogPath}}' rot)* | wc -c) -lt 7000 ] && echo yes)"
$F rm -f rot >/dev/null
check "log driver none" "does not support reading" "$($F run -d --name nolog --log-driver none alpine true >/dev/null; sleep 0.2; $F logs nolog 2>&1; $F rm -f nolog >/dev/null)"
check "inspect size" "SizeRw" "$($F run --name sz alpine sh -c 'echo x > /x' >/dev/null; $F inspect -s sz; $F rm sz >/dev/null)"
sleep 1
check "system events" "destroy" "$($F system events --since 10s --until 0s --filter event=destroy)"

check "images" "alpine" "$($F images)"
$F tag alpine myalpine:v1
check "tag" "myalpine" "$($F images --format '{{.Repository}}:{{.Tag}}')"
check "rmi tag" "Untagged: myalpine:v1" "$($F rmi myalpine:v1)"
check "inspect image" "sha256:" "$($F inspect -f '{{.Id}}' alpine)"
check "image cmd" "[/bin/sh]" "$($F image inspect -f '{{.Config.Cmd}}' alpine)"
check "version" "API version" "$($F version)"
check "info" "Storage Driver: overlayfs" "$($F info)"
check "container ls" "CONTAINER ID" "$($F container ls -a)"
LR=$(mktemp -d)
python3 tests/log_receiver.py udp 15514 $LR/syslog & RS=$!
python3 tests/log_receiver.py udp 15515 $LR/gelf & RG=$!
python3 tests/log_receiver.py tcp 15516 $LR/fluentd & RF=$!
sleep 0.5
$F run --rm --log-driver syslog --log-opt syslog-address=udp://127.0.0.1:15514 --log-opt tag=sltag alpine echo hello-syslog >/dev/null
$F run --rm --log-driver gelf --log-opt gelf-address=udp://127.0.0.1:15515 --name gelfc alpine echo hello-gelf >/dev/null
$F run --rm --log-driver fluentd --log-opt fluentd-address=127.0.0.1:15516 --log-opt tag=fltag alpine echo hello-fluent >/dev/null
sleep 0.5
kill $RS $RG $RF 2>/dev/null; wait $RS $RG $RF 2>/dev/null
check "syslog driver sends daemon.info with tag" "<30>" "$(cat $LR/syslog)"
check "syslog driver message" "sltag[" "$(cat $LR/syslog)"
check "syslog driver payload" "hello-syslog" "$(cat $LR/syslog)"
check "gelf driver message" '"short_message":"hello-gelf"' "$(cat $LR/gelf)"
check "gelf driver container name" '"_container_name":"gelfc"' "$(cat $LR/gelf)"
check "fluentd driver record" "hello-fluent" "$(cat $LR/fluentd)"
check "fluentd driver tag" "fltag" "$(cat $LR/fluentd)"
check "journald driver without journald" "journald is not enabled on this host" "$($F run --rm --log-driver journald alpine true 2>&1)"
check "local driver keeps docker logs" "l1" "$($F run --name ldrv --log-driver local alpine echo l1 >/dev/null; $F logs ldrv; $F rm ldrv >/dev/null)"
rm -rf $LR
LH=$(mktemp -d)
bodies() { python3 -c 'import json,sys;[print(json.loads(l)["body"]) for l in open(sys.argv[1]) if json.loads(l)["path"]==sys.argv[2]]' "$@"; }
python3 tests/log_receiver.py http 15517 $LH/splunk & RH1=$!
python3 tests/log_receiver.py http 15518 $LH/aws & RH2=$!
python3 tests/log_receiver.py http 15519 $LH/gcp & RH3=$!
sleep 0.5
$F run --rm --log-driver splunk --log-opt splunk-url=http://127.0.0.1:15517 --log-opt splunk-token=tk --log-opt tag=sptag alpine echo hello-splunk >/dev/null
$F run --rm --log-driver splunk --log-opt splunk-url=http://127.0.0.1:15517 --log-opt splunk-token=tk --log-opt splunk-verify-connection=false --log-opt splunk-gzip=true --log-opt splunk-format=raw --log-opt tag=gz alpine echo hello-gzip >/dev/null
AWS_ACCESS_KEY_ID=AKIDTEST AWS_SECRET_ACCESS_KEY=secret $F run --rm --log-driver awslogs --log-opt awslogs-endpoint=http://127.0.0.1:15518 --log-opt awslogs-region=us-east-1 --log-opt awslogs-group=g1 --log-opt awslogs-create-group=true --log-opt awslogs-datetime-format=%Y-%m-%d alpine sh -c 'echo "2024-01-01 first"; echo "  continued"; echo "2024-01-02 second"' >/dev/null
openssl genpkey -algorithm RSA -pkeyopt rsa_keygen_bits:2048 -out $LH/k.pem 2>/dev/null
openssl pkey -in $LH/k.pem -pubout -out $LH/pub.pem
python3 -c 'import json,sys;json.dump({"type":"service_account","client_email":"sa@p.iam.gserviceaccount.com","private_key":open(sys.argv[1]).read(),"token_uri":"http://127.0.0.1:15519/token"},open(sys.argv[2],"w"))' $LH/k.pem $LH/sa.json
gcp_out=$(GOOGLE_APPLICATION_CREDENTIALS=$LH/sa.json $F run --rm --log-driver gcplogs --log-opt gcp-project=p --log-opt gcp-meta-zone=z --log-opt gcp-meta-name=n --log-opt gcp-meta-id=1 alpine true 2>&1)
check "splunk verifies the collector endpoint" '"method": "OPTIONS", "path": "/services/collector/event/1.0"' "$(cat $LH/splunk)"
check "splunk sends the token" '"authorization": "Splunk tk"' "$(cat $LH/splunk)"
check "splunk inline event" '"event":{"line":"hello-splunk","source":"stdout","tag":"sptag"}' "$(bodies $LH/splunk /services/collector/event/1.0)"
check "splunk gzip raw event" '"event":"gz hello-gzip"' "$(bodies $LH/splunk /services/collector/event/1.0)"
check "splunk gzip header" '"content-encoding": "gzip"' "$(cat $LH/splunk)"
check "splunk unreachable collector" 'Options "http://127.0.0.1:1/services/collector/event/1.0": dial tcp 127.0.0.1:1: connect: connection refused' "$($F run --rm --log-driver splunk --log-opt splunk-url=http://127.0.0.1:1 --log-opt splunk-token=tk alpine true 2>&1)"
check "awslogs signs with sigv4 scope" 'Credential=AKIDTEST/' "$(cat $LH/aws)"
check "awslogs sigv4 region and service" '/us-east-1/logs/aws4_request' "$(cat $LH/aws)"
check "awslogs creates group then stream" 'Logs_20140328.CreateLogGroup Logs_20140328.CreateLogStream Logs_20140328.PutLogEvents' "$(python3 -c 'import json,sys;print(" ".join(json.loads(l)["headers"]["x-amz-target"] for l in open(sys.argv[1])))' $LH/aws)"
check "awslogs groups lines by datetime format" '2024-01-01 first<NL>  continued|2024-01-02 second' "$(python3 -c 'import json,sys;print("|".join(e["message"].replace("\n","<NL>") for l in open(sys.argv[1]) if json.loads(l)["headers"]["x-amz-target"].endswith("PutLogEvents") for e in json.loads(json.loads(l)["body"])["logEvents"]))' $LH/aws)"
check "gcplogs reports token failure" 'unable to connect or authenticate with Google Cloud Logging: oauth2: cannot fetch token' "$gcp_out"
python3 -c 'import json,sys,urllib.parse,base64
b=[json.loads(l)["body"] for l in open(sys.argv[1]) if json.loads(l)["path"]=="/token"][0]
f=urllib.parse.parse_qs(b); a=f["assertion"][0].split(".")
open(sys.argv[2],"wb").write((a[0]+"."+a[1]).encode())
open(sys.argv[3],"wb").write(base64.urlsafe_b64decode(a[2]+"="*(-len(a[2])%4)))
print(f["grant_type"][0], json.loads(base64.urlsafe_b64decode(a[1]+"="*(-len(a[1])%4)))["scope"])' $LH/gcp $LH/jwt.in $LH/jwt.sig > $LH/jwt.txt
check "gcplogs requests a jwt-bearer token for logging.write" 'urn:ietf:params:oauth:grant-type:jwt-bearer https://www.googleapis.com/auth/logging.write' "$(cat $LH/jwt.txt)"
check "gcplogs jwt is RS256-signed by the service account key" 'Verified OK' "$(openssl dgst -sha256 -verify $LH/pub.pem -signature $LH/jwt.sig $LH/jwt.in 2>&1)"
kill $RH1 $RH2 $RH3 2>/dev/null; wait $RH1 $RH2 $RH3 2>/dev/null
rm -rf $LH
AT=$(mktemp -d)
$F save alpine -o $AT/src.tar
AD=$(python3 tests/oci_attest_archive.py $AT/src.tar $AT/att.tar attload:1)
check "load archive with attestation and absent platform" "Loaded image: attload:1" "$($F load -i $AT/att.tar 2>&1)"
check "image loaded from archive runs" "att-ok" "$($F run --rm attload:1 echo att-ok 2>&1)"
check "loaded image id is archive index digest" "$AD" "$($F image inspect attload:1 --format '{{.Id}}')"
$F rmi attload:1 >/dev/null
rm -rf $AT
$F run -d --name pidsrc alpine sleep 60 >/dev/null
check "pid namespace shared with container" "sleep 60" "$($F run --rm --pid container:pidsrc alpine ps)"
check "name filter is a regular expression" "pidsrc" "$($F ps --filter 'name=^pids.c$' --format '{{.Names}}')"
check "name filter anchors exclude partial names" "0" "$($F ps --filter 'name=^pids$' --format '{{.Names}}' | wc -l)"
$F rm -f pidsrc >/dev/null
$F run --name pfk --label keep=no alpine true
$F tag alpine pfimg:x
$F system prune -a -f --filter label=nosuch=1 >/dev/null
check "prune label filter keeps non-matching container" "pfk" "$($F ps -a --filter name=pfk --format '{{.Names}}')"
check "prune label filter keeps non-matching image" "x" "$($F images pfimg --format '{{.Tag}}')"
$F container prune -f --filter label=keep=no >/dev/null
check "prune label filter removes matching container" "0" "$($F ps -a --filter name=pfk --format '{{.Names}}' | wc -l)"
$F rmi pfimg:x >/dev/null
VH=$(mktemp -d); echo keep > $VH/keep.txt
$F volume create -o type=none -o o=bind -o device=$VH vbind >/dev/null
check "local volume bind option mounts device" "keep" "$($F run --rm -v vbind:/v alpine sh -c 'cat /v/keep.txt; echo new > /v/new.txt')"
$F volume rm vbind >/dev/null
check "removing bind option volume keeps host files" "keep.txt new.txt" "$(ls $VH | tr '\n' ' ')"
rm -rf $VH
$F volume create -o type=tmpfs -o device=tmpfs -o o=size=1m vtmpfs >/dev/null
check "local volume tmpfs option" "tmpfs 1024" "$($F run --rm -v vtmpfs:/v alpine sh -c 'df -k /v | tail -1 | awk "{print \$1, \$2}"')"
check "tmpfs option volume unmounted after last container" "0" "$(grep -c volumes/vtmpfs/_data /proc/self/mountinfo)"
$F volume rm vtmpfs >/dev/null

cleanup
echo "passed=$pass failed=$fail"
[ $fail -eq 0 ] || { printf '%s\n' "${failed[@]}"; exit 1; }
