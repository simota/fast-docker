import os
import re
import subprocess
import sys
import tempfile

REF, UNDER = sys.argv[1], sys.argv[2]
ONLY = sys.argv[3:]

API = "api() { p=$1; case $p in /v[0-9]*|/_ping) ;; *) p=/v1.47$p;; esac; case $DOCKER_HOST in unix://*) curl -s --unix-socket ${DOCKER_HOST#unix://} -X ${2:-GET} http://d$p;; *) curl -s -X ${2:-GET} http://${DOCKER_HOST#tcp://}$p;; esac; }; keys() { python3 -c 'import json,sys\ndef w(v,p):\n    if isinstance(v,dict):\n        for k in sorted(v): print(p+\"/\"+k); w(v[k],p+\"/\"+k)\n    elif isinstance(v,list) and v: w(v[0],p+\"[]\")\nw(json.load(sys.stdin),\"\")'; }; "

CASES = [
    ("run echo", "$D run --rm alpine echo hello"),
    ("run exit code", "$D run --rm alpine sh -c 'exit 3'; echo rc=$?"),
    ("run env workdir user", "$D run --rm -e A=1 -w /tmp -u 1000:1000 alpine sh -c 'echo $A $(pwd) $(id -u):$(id -g)'"),
    ("run hostname", "$D run --rm --hostname hh alpine hostname"),
    ("run stdin", "echo piped | $D run --rm -i alpine cat"),
    ("run entrypoint", "$D run --rm --entrypoint echo alpine hi there"),
    ("run missing command", "$D run --rm alpine nonexistentcmd; echo rc=$?"),
    ("run read-only", "$D run --rm --read-only alpine touch /x; echo rc=$?"),
    ("run memory limit", "$D run --rm -m 64m alpine cat /sys/fs/cgroup/memory.max"),
    ("run init", "$D run --rm --init alpine sh -c 'cat /proc/1/comm'"),
    ("create start ps", "$D create --name c1 alpine sleep 60 >/dev/null; $D ps -a --filter name=c1 --format '{{.Names}} {{.Image}} {{.Command}} {{.State}}'; $D start c1 >/dev/null; $D ps --filter name=c1 --format '{{.Names}} {{.State}}'; $D rm -f c1"),
    ("inspect fields", "$D run -d --name c2 -e X=1 --label l=v alpine sleep 60 >/dev/null; $D inspect c2 --format '{{.Config.Env}} {{.Config.Labels}} {{.State.Status}} {{.HostConfig.RestartPolicy.Name}} {{.Config.Cmd}} {{.Path}} {{.Args}} {{.Config.Image}} {{.Name}}'; $D rm -f c2"),
    ("exec", "$D run -d --name c3 alpine sleep 60 >/dev/null; $D exec c3 sh -c 'echo in; exit 4'; echo rc=$?; $D exec -w /etc -e Q=2 c3 sh -c 'echo $Q $(pwd)'; $D exec c3 nosuchcmd; echo rc=$?; $D rm -f c3"),
    ("logs", "$D run --name c4 alpine sh -c 'echo out1; sleep 0.3; echo err >&2; sleep 0.3; echo out2' >/dev/null 2>&1; $D logs c4 2>/dev/null; $D logs c4 2>&1 >/dev/null; $D logs --tail 1 c4 2>/dev/null; $D rm c4"),
    ("cp", "$D create --name c5 alpine >/dev/null; echo data > $T/f.txt; $D cp $T/f.txt c5:/f.txt; $D cp c5:/f.txt $T/g.txt; cat $T/g.txt; $D cp c5:/etc/hostname - | tar -t; $D cp c5:/nope $T/x; echo rc=$?; $D rm c5"),
    ("errors", "$D rm nope; $D inspect nope; $D stop nope; $D network rm nope; $D volume rm nope; $D image inspect nope:latest; $D exec nope true; $D logs nope; true"),
    ("volumes", "$D volume create v1; $D volume ls --filter name=v1 --format '{{.Name}} {{.Driver}}'; $D run --rm -v v1:/d alpine sh -c 'echo x > /d/f'; $D run --rm -v v1:/d alpine cat /d/f; $D volume inspect v1 --format '{{.Name}} {{.Driver}} {{.Scope}}'; $D volume rm v1"),
    ("networks", "$D network create n1 >/dev/null; $D network ls --filter name=n1 --format '{{.Name}} {{.Driver}} {{.Scope}}'; $D run -d --name a1 --network n1 alpine sleep 60 >/dev/null; $D run --rm --network n1 alpine ping -c1 -W2 a1 | grep -c '1 packets received'; $D network inspect n1 --format '{{.Name}} {{.Driver}} {{len .Containers}}'; $D network disconnect n1 a1; $D network inspect n1 --format '{{len .Containers}}'; $D rm -f a1 >/dev/null; $D network rm n1"),
    ("ports", "$D run -d --name p1 -p 18990:80 alpine sleep 60 >/dev/null; $D port p1; $D ps --filter name=p1 --format '{{.Ports}}'; $D rm -f p1"),
    ("image tag rmi", "$D tag alpine myalp:1; $D images myalp --format '{{.Repository}}:{{.Tag}}'; $D rmi myalp:1; $D image inspect alpine --format '{{.Os}} {{.Config.Cmd}}'"),
    ("build", "cd $T && printf 'FROM alpine\\nARG A=1\\nENV B=$A\\nWORKDIR /w\\nRUN echo hi > f\\nCMD [\"sh\",\"-c\",\"echo $B $(pwd) $(cat f)\"]\\n' > Dockerfile && $D build -q -t compatbuild . >/dev/null && $D run --rm compatbuild && $D rmi compatbuild >/dev/null"),
    ("stop graceful", "$D run -d --name r1 alpine sh -c 'trap \"exit 0\" TERM; sleep 60 & wait' >/dev/null; $D stop -t 5 r1; $D inspect r1 --format '{{.State.Status}} {{.State.ExitCode}}'; $D rm r1"),
    ("kill wait", "$D run -d --name k1 alpine sleep 60 >/dev/null; $D kill k1 >/dev/null; $D wait k1; $D rm k1"),
    ("rename pause", "$D run -d --name o1 alpine sleep 60 >/dev/null; $D rename o1 o2; $D pause o2; $D inspect o2 --format '{{.State.Status}}'; $D unpause o2; $D inspect o2 --format '{{.State.Status}}'; $D rm -f o2 >/dev/null"),
    ("diff commit", "$D run --name d1 alpine sh -c 'echo x > /root/new'; $D diff d1; $D commit d1 dimg >/dev/null; $D run --rm dimg cat /root/new; $D rm d1 >/dev/null; $D rmi dimg >/dev/null"),
    ("save load", "$D save alpine | $D load"),
    ("history", "$D history alpine --format '{{.CreatedBy}}'"),
    ("health", "$D run -d --name h1 --health-cmd true --health-interval 1s alpine sleep 60 >/dev/null; sleep 4; $D inspect h1 --format '{{.State.Health.Status}}'; $D ps --filter name=h1 --format '{{.Status}}'; $D rm -f h1 >/dev/null"),
    ("restart policy", "$D run -d --name rp --restart on-failure:2 alpine sh -c 'exit 1' >/dev/null; sleep 6; $D inspect rp --format '{{.RestartCount}} {{.State.Status}}'; $D rm -f rp >/dev/null"),
    ("ps filters", "$D run --name f1 alpine true; $D ps -a --filter name=f1 --filter status=exited --format '{{.Names}} {{.Status}}'; $D rm f1"),
    ("container prune", "$D run --name pr1 alpine true; $D container prune -f; true"),
    ("env file and labels", "printf 'K=v1\\nL=v2\\n' > $T/e.env; $D run --rm --env-file $T/e.env alpine sh -c 'echo $K $L'"),
    ("tmpfs mount", "$D run --rm --tmpfs /scratch:size=1m alpine sh -c 'df -k /scratch | tail -1 | awk \"{print \\$2}\"'"),
]

KEYS = "python3 -c 'import json,sys\nd=json.load(sys.stdin)\nd=d[0] if isinstance(d,list) else d\ndef w(v,p):\n  if isinstance(v,dict):\n    [w(v[k],p+\".\"+k) for k in sorted(v)]\n  else:\n    print(p)\nw(d,\"\")'"

CASES += [
    ("container inspect keys", "$D run -d --name ki alpine sleep 60 >/dev/null; $D inspect ki | " + KEYS + "; $D rm -f ki >/dev/null"),
    ("image inspect keys", "$D image inspect alpine | " + KEYS),
    ("network inspect keys", "$D network create kn >/dev/null; $D network inspect kn | " + KEYS + "; $D network rm kn >/dev/null"),
    ("volume inspect keys", "$D volume create kv >/dev/null; $D volume inspect kv | " + KEYS + "; $D volume rm kv >/dev/null"),
    ("exec inspect keys", "$D run -d --name ke alpine sleep 60 >/dev/null; curl -s --unix-socket ${DOCKER_HOST#unix://} -X POST -H 'Content-Type: application/json' -d '{\"Cmd\":[\"true\"]}' http://x/containers/ke/exec >/dev/null 2>&1; $D rm -f ke >/dev/null; true"),
    ("ps table", "$D run -d --name t1 alpine sleep 60 >/dev/null; $D run --name t2 alpine true; $D wait t2 >/dev/null; $D ps -a --filter name=t --format 'table {{.Names}}\t{{.Status}}'; $D rm -f t1 t2 >/dev/null"),
    ("images table header", "$D images alpine | head -1"),
    ("name conflict", "$D create --name dup alpine >/dev/null; $D create --name dup alpine; $D rm dup >/dev/null"),
    ("bad restart policy", "$D create --restart bogus alpine; true"),
    ("bad port spec", "$D create -p notaport alpine; true"),
    ("port already allocated", "$D run -d --name pa1 -p 18991:80 alpine sleep 60 >/dev/null; $D run -d --name pa2 -p 18991:80 alpine sleep 60 2>&1 | sed -E 's/Bind for (:::|[0-9.]+:)18991/Bind for <ADDR>:18991/'; $D rm -f pa1 pa2 >/dev/null"),
    ("update memory", "$D run -d --name u1 alpine sleep 60 >/dev/null; $D update --memory 32m --memory-swap 64m u1; $D inspect u1 --format '{{.HostConfig.Memory}}'; $D exec u1 cat /sys/fs/cgroup/memory.max; $D rm -f u1 >/dev/null"),
    ("network alias", "$D network create na >/dev/null; $D run -d --name al1 --network na --network-alias svc alpine sleep 60 >/dev/null; $D run --rm --network na alpine sh -c 'ping -c1 -W2 svc >/dev/null && echo reach'; $D rm -f al1 >/dev/null; $D network rm na"),
    ("events", "$D run --name ev1 alpine true; $D rm ev1 >/dev/null; sleep 1; $D events --since 30s --until 0s --filter container=ev1 --format '{{.Type}} {{.Action}}'"),
    ("top process", "$D run -d --name tp alpine sleep 60 >/dev/null; $D top tp | tail -1 | awk '{print $(NF-1), $NF}'; $D rm -f tp >/dev/null"),
    ("stop removed container", "$D run --rm --name sr alpine true; $D stop sr; true"),
    ("rm running", "$D run -d --name rr alpine sleep 60 >/dev/null; $D rm rr; $D rm -f rr"),
    ("image prune", "$D image prune -f | tail -1"),
    ("volume prune", "$D volume create vp >/dev/null; $D volume prune -f -a | grep -c '^vp$'; $D volume prune -f -a | tail -1"),
    ("network prune", "$D network prune -f >/dev/null; $D network create np >/dev/null; $D network prune -f"),
]

DF = "cd $T && printf '%s' > Dockerfile && "

CASES += [
    ("build multistage", DF % "FROM alpine AS b\nRUN echo built > /out\nFROM alpine\nCOPY --from=b /out /out\nCMD cat /out\n" + "$D build -q -t cms . >/dev/null && $D run --rm cms && $D rmi cms >/dev/null"),
    ("build copy chown", "cd $T && echo payload > p.txt && printf 'FROM alpine\nCOPY --chown=1000:1000 p.txt /p.txt\nRUN stat -c \"%%u:%%g\" /p.txt > /own\nCMD cat /own /p.txt\n' > Dockerfile && $D build -q -t cco . >/dev/null && $D run --rm cco && $D rmi cco >/dev/null"),
    ("build args env", DF % "FROM alpine\nARG V=def\nENV E=${V}-x\nRUN echo $E > /e\nCMD cat /e\n" + "$D build -q --build-arg V=given -t cae . >/dev/null && $D run --rm cae && $D rmi cae >/dev/null"),
    ("build target", DF % "FROM alpine AS one\nCMD echo one\nFROM alpine AS two\nCMD echo two\n" + "$D build -q --target one -t ctg . >/dev/null && $D run --rm ctg && $D rmi ctg >/dev/null"),
    ("build failing run", DF % "FROM alpine\nRUN exit 7\n" + "$D build -q -t cfail . >/dev/null 2>&1; echo rc=$?"),
    ("build labels user workdir", DF % "FROM alpine\nLABEL a=b\nUSER nobody\nWORKDIR /tmp/w\nCMD id -un; pwd\n" + "$D build -q -t clu . >/dev/null && $D run --rm clu && $D image inspect clu --format '{{.Config.Labels}} {{.Config.User}} {{.Config.WorkingDir}}' && $D rmi clu >/dev/null"),
    ("build dockerignore", "cd $T && echo keep > k && echo drop > d && printf 'd\n' > .dockerignore && printf 'FROM alpine\nCOPY . /c\nCMD ls /c\n' > Dockerfile && $D build -q -t cdi . >/dev/null && $D run --rm cdi && $D rmi cdi >/dev/null"),
    ("build healthcheck expose", DF % "FROM alpine\nEXPOSE 8080\nHEALTHCHECK --interval=5s CMD true\n" + "$D build -q -t che . >/dev/null && $D image inspect che --format '{{json .Config.ExposedPorts}} {{json .Config.Healthcheck.Test}}' && $D rmi che >/dev/null"),
    ("build entrypoint shell form", DF % "FROM alpine\nENTRYPOINT echo hi\n" + "$D build -q -t cep . >/dev/null && $D run --rm cep ignored && $D image inspect cep --format '{{json .Config.Entrypoint}} {{json .Config.Cmd}}' && $D rmi cep >/dev/null"),
    ("volumes from", "$D create --name vf1 -v /data alpine >/dev/null; $D run --rm --volumes-from vf1 alpine sh -c 'echo x > /data/f; ls /data'; $D rm -v vf1 >/dev/null"),
    ("anonymous volume rm -v", "$D run --name av1 -v /anon alpine true; n=$($D inspect av1 --format '{{range .Mounts}}{{.Name}}{{end}}'); $D rm -v av1 >/dev/null; $D volume inspect $n >/dev/null 2>&1; echo gone=$?"),
    ("mount flag volume", "$D run --rm --mount type=volume,src=mv1,dst=/m alpine sh -c 'echo ok > /m/x'; $D run --rm --mount type=volume,src=mv1,dst=/m,readonly alpine sh -c 'cat /m/x; touch /m/y; echo rc=$?'; $D volume rm mv1 >/dev/null"),
    ("mount tmpfs flag", "$D run --rm --mount type=tmpfs,dst=/t,tmpfs-size=65536 alpine sh -c 'grep \" /t \" /proc/mounts | cut -d\" \" -f3'"),
    ("add-host and dns", "$D run --rm --add-host foo.example:10.9.8.7 alpine sh -c 'grep foo.example /etc/hosts | cut -f1'; $D run --rm --dns 9.9.9.9 --dns-search ex.com alpine sh -c 'grep -E \"^(nameserver|search)\" /etc/resolv.conf'"),
    ("network host none", "$D run --rm --network none alpine sh -c 'ip -o link | wc -l'; $D run --rm --network host alpine true; echo host=$?"),
    ("network connect disconnect", "$D network create nc1 >/dev/null; $D run -d --name ncc alpine sleep 60 >/dev/null; $D network connect --alias extra nc1 ncc; $D inspect ncc --format '{{len .NetworkSettings.Networks}}'; $D network disconnect nc1 ncc; $D inspect ncc --format '{{len .NetworkSettings.Networks}}'; $D rm -f ncc >/dev/null; $D network rm nc1"),
    ("container dns by name", "$D network create dn1 >/dev/null; $D run -d --name dnsrv --network dn1 alpine sleep 60 >/dev/null; $D run --rm --network dn1 alpine sh -c 'nslookup dnsrv >/dev/null && echo resolved'; $D rm -f dnsrv >/dev/null; $D network rm dn1"),
    ("internal network", "$D network create --internal in1 >/dev/null; $D network inspect in1 --format '{{.Internal}}'; $D network rm in1"),
    ("export import", "$D create --name ex1 alpine >/dev/null; $D export ex1 | $D import - eximg >/dev/null; $D run --rm eximg cat /etc/alpine-release >/dev/null && echo imported; $D rm ex1 >/dev/null; $D rmi eximg >/dev/null"),
    ("attach output", "$D run -d --name at1 alpine sh -c 'sleep 1; echo attached' >/dev/null; $D attach at1; $D rm at1 >/dev/null"),
    ("start attach", "$D create --name sa1 alpine echo started >/dev/null; $D start -a sa1; $D rm sa1 >/dev/null"),
    ("wait exit code", "$D run -d --name wt1 alpine sh -c 'exit 42' >/dev/null; $D wait wt1; $D rm wt1 >/dev/null"),
    ("restart container", "$D run -d --name rs1 alpine sleep 60 >/dev/null; $D restart -t 0 rs1; $D inspect rs1 --format '{{.State.Status}} {{.RestartCount}}'; $D rm -f rs1 >/dev/null"),
    ("kill signal", "$D run -d --name ks1 alpine sh -c 'trap \"echo got-usr1; exit 3\" USR1; while true; do sleep 0.1; done' >/dev/null; sleep 0.5; $D kill -s USR1 ks1 >/dev/null; $D wait ks1; $D logs ks1; $D rm ks1 >/dev/null"),
    ("ps format json", "$D run -d --name pj1 --label x=y alpine sleep 60 >/dev/null; $D ps --filter label=x=y --format '{{.Names}} {{.Labels}}'; $D rm -f pj1 >/dev/null"),
    ("cp directory", "$D run --name cd1 alpine sh -c 'mkdir -p /d/sub && echo a > /d/sub/f'; mkdir -p $T/out; $D cp cd1:/d $T/out/; find $T/out -type f | sed \"s|$T||\"; $D rm cd1 >/dev/null"),
    ("logs timestamps since", "$D run --name lt1 alpine sh -c 'echo line' >/dev/null; $D logs -t lt1 | cut -d' ' -f2-; $D logs --since 1h lt1; $D rm lt1 >/dev/null"),
    ("inspect format errors", "$D inspect --format '{{.Nope}}' alpine; echo rc=$?"),
    ("image rm in use", "$D tag alpine inuse:1; $D create --name iu1 inuse:1 >/dev/null; $D rmi inuse:1; $D rm iu1 >/dev/null; $D rmi inuse:1"),
    ("pull tag digest", "$D pull -q alpine:3.20 >/dev/null; $D images alpine:3.20 --format '{{.Repository}}:{{.Tag}}'; $D rmi alpine:3.20 >/dev/null"),
    ("run user group-add", "$D run --rm -u 1234 --group-add 4321 alpine id"),
    ("run privileged caps", "$D run --rm --cap-drop ALL alpine sh -c 'grep CapEff /proc/self/status'; $D run --rm --cap-add NET_ADMIN alpine sh -c 'grep CapEff /proc/self/status'"),
    ("run pids limit", "$D run --rm --pids-limit 50 alpine cat /sys/fs/cgroup/pids.max"),
    ("run cpus", "$D run --rm --cpus 0.5 alpine cat /sys/fs/cgroup/cpu.max"),
    ("run ulimit", "$D run --rm --ulimit nofile=1024:2048 alpine sh -c 'ulimit -n; ulimit -Hn'"),
    ("run sysctl", "$D run --rm --sysctl net.ipv4.ip_forward=1 alpine cat /proc/sys/net/ipv4/ip_forward"),
    ("run shm size", "$D run --rm --shm-size 32m alpine sh -c 'df -k /dev/shm | tail -1 | awk \"{print \\$2}\"'"),
    ("run workdir create", "$D run --rm -w /new/dir alpine pwd"),
    ("run label file", "printf 'a=1\nb=2\n' > $T/l; $D run -d --name lf1 --label-file $T/l alpine sleep 1 >/dev/null; $D inspect lf1 --format '{{.Config.Labels}}'; $D rm -f lf1 >/dev/null"),
    ("compose lifecycle", "mkdir -p $T/cp && cd $T/cp && printf 'services:\n  a:\n    image: alpine\n    command: sleep 60\n  b:\n    image: alpine\n    command: sh -c \"echo from-b\"\n' > compose.yml && $D compose -p cmpx up -d 2>/dev/null; sleep 2; $D compose -p cmpx ps -a --format '{{.Service}} {{.State}}' | sort; $D compose -p cmpx logs b --no-log-prefix; $D compose -p cmpx down 2>/dev/null; $D compose -p cmpx ps -a -q | wc -l"),
    ("compose build", "mkdir -p $T/cb && cd $T/cb && printf 'FROM alpine\nCMD echo built-by-compose\n' > Dockerfile && printf 'services:\n  app:\n    build: .\n' > compose.yml && $D compose -p cmpb up 2>/dev/null | grep -o built-by-compose; $D compose -p cmpb down --rmi local >/dev/null 2>&1; true"),
    ("build progress steps", DF % "FROM alpine AS base\nARG X=1\nENV A=b\nWORKDIR /app\nRUN true\nRUN true\nFROM base\nRUN echo $A\nCMD x\n" + "$D build --no-cache --progress=plain -t cbp . 2>&1 | grep -oE '\\[(base|stage-1) +[0-9]+/[0-9]+\\] .*' ; $D rmi cbp >/dev/null"),
    ("build onbuild", DF % "FROM alpine\nONBUILD RUN echo triggered > /t\n" + "$D build -q -t cob . >/dev/null && printf 'FROM cob\\nCMD cat /t\\n' > Dockerfile && $D build -q -t cob2 . >/dev/null && $D run --rm cob2; $D image inspect cob --format '{{.Config.OnBuild}}'; $D rmi cob2 cob >/dev/null"),
    ("build arg before from", DF % "ARG TAG=latest\nFROM alpine:${TAG}\nARG TAG\nRUN echo tag=$TAG > /t\nCMD cat /t\n" + "$D build -q -t caf . >/dev/null && $D run --rm caf && $D rmi caf >/dev/null"),
    ("build copy chmod", "cd $T && echo x > f && printf 'FROM alpine\\nCOPY --chmod=751 f /f\\nRUN stat -c %%a /f > /m\\nCMD cat /m\\n' > Dockerfile && $D build -q -t ccm . >/dev/null && $D run --rm ccm && $D rmi ccm >/dev/null"),
    ("build shell stopsignal", DF % "FROM alpine\nSHELL [\"/bin/sh\", \"-ec\"]\nSTOPSIGNAL SIGINT\nUSER 1234\nRUN id -u > /tmp/u\nCMD cat /tmp/u\n" + "$D build -q -t css . >/dev/null && $D run --rm css; $D image inspect css --format '{{.Config.Shell}} {{.Config.StopSignal}} {{.Config.User}}'; $D rmi css >/dev/null"),
    ("build heredoc run", DF % "FROM alpine\nRUN <<EOT\necho one > /h\necho two >> /h\nEOT\nCMD cat /h\n" + "$D build -q -t chd . >/dev/null && $D run --rm chd && $D rmi chd >/dev/null"),
    ("build output local", DF % "FROM alpine AS b\nRUN echo exported > /out.txt\nFROM scratch\nCOPY --from=b /out.txt /\n" + "$D build -q -o type=local,dest=$T/out . >/dev/null 2>&1; cat $T/out/out.txt"),
    ("build missing file", DF % "FROM alpine\nCOPY nope.txt /\n" + "$D build -q -t cmf . 2>&1 | grep '^ERROR' | sed -E 's/ref [a-z0-9]+::[a-z0-9]+/ref <REF>/'; echo rc=${PIPESTATUS[0]}"),
    ("build empty wildcard", DF % "FROM alpine\nCOPY *.zz /d/\nRUN ls /d 2>&1 | head -1\n" + "$D build -q -t cew . >/dev/null; echo rc=$?; $D rmi cew >/dev/null 2>&1; true"),
    ("network subnet ip", "$D network create --subnet 10.231.0.0/24 --gateway 10.231.0.1 nsub >/dev/null; $D run --rm --network nsub --ip 10.231.0.50 alpine sh -c 'ip -4 -o addr show eth0 | awk \"{print \\$4}\"'; $D network inspect nsub --format '{{range .IPAM.Config}}{{.Subnet}} {{.Gateway}}{{end}}'; $D network rm nsub"),
    ("network alias and mac", "$D network create nal >/dev/null; $D run -d --name na1 --network nal --network-alias svc --mac-address 02:42:ac:11:00:99 alpine sleep 60 >/dev/null; $D run --rm --network nal alpine sh -c 'ping -c1 -W2 svc >/dev/null && echo alias-ok'; $D inspect na1 --format '{{range .NetworkSettings.Networks}}{{.MacAddress}} {{.Aliases}}{{end}}'; $D rm -f na1 >/dev/null; $D network rm nal"),
    ("publish all", "$D run -d --name pa --expose 8080 -P alpine sleep 60 >/dev/null; $D port pa | sed -E 's/:[0-9]+$/:<PORT>/' | sort; $D inspect pa --format '{{.HostConfig.PublishAllPorts}}'; $D rm -f pa >/dev/null"),
    ("link env", "$D run -d --name lsrc -e SECRET=v alpine sleep 60 >/dev/null; $D run --rm --link lsrc:db alpine sh -c 'sed -E \"s/[0-9a-f]{12}/<ID>/g\" /etc/hosts'; $D rm -f lsrc >/dev/null"),
    ("volume ro", "$D volume create vro >/dev/null; $D run --rm -v vro:/d:ro alpine touch /d/x; echo rc=$?; $D run --rm -v vro:/d alpine sh -c 'touch /d/x && echo rw-ok'; $D volume rm vro"),
    ("bind mount missing source", "$D run --rm --mount type=bind,src=$T/missing,dst=/m alpine true; echo rc=$?"),
    ("log driver none", "$D run -d --name ldn --log-driver none alpine echo hi >/dev/null; $D wait ldn >/dev/null; $D logs ldn; echo rc=$?; $D inspect ldn --format '{{.HostConfig.LogConfig.Type}}'; $D rm ldn >/dev/null"),
    ("cidfile", "$D run -d --cidfile $T/cid --name cf alpine sleep 60 >/dev/null; test \"$(cat $T/cid)\" = \"$($D inspect -f '{{.Id}}' cf)\" && echo cid-match; $D run --cidfile $T/cid alpine true; echo rc=$?; $D rm -f cf >/dev/null"),
    ("pull never and missing", "$D run --rm --pull never nosuchimage-xyz:1 true; echo rc=$?; $D pull nosuchimage-xyz-fdock:latest; echo rc=$?"),
    ("tag invalid", "$D tag alpine 'Bad:Tag:x'; echo rc=$?; $D tag nosuch:img x:1; echo rc=$?"),
    ("stop rm multiple", "$D run -d --name sm1 alpine sleep 60 >/dev/null; $D run -d --name sm2 alpine sleep 60 >/dev/null; $D stop -t 1 sm1 sm2 nosm; echo rc=$?; $D rm sm1 sm2"),
    ("wait multiple", "$D run -d --name wm1 alpine sh -c 'exit 3' >/dev/null; $D run -d --name wm2 alpine sh -c 'exit 5' >/dev/null; $D wait wm1 wm2; $D rm wm1 wm2 >/dev/null"),
    ("attach stderr only", "$D run --rm -a stderr alpine sh -c 'echo to-out; echo to-err >&2'"),
    ("memory swap oom", "$D run --rm -m 64m --memory-swap 128m alpine cat /sys/fs/cgroup/memory.swap.max; $D run --rm --memory-reservation 32m alpine cat /sys/fs/cgroup/memory.low"),
    ("tmpfs size mode", "$D run --rm --tmpfs /t:size=1m,mode=1770 alpine sh -c 'stat -c %a /t; df -k /t | tail -1 | awk \"{print \\$2}\"'"),
    ("image prune all filter", "$D tag alpine ipa:x; $D image prune -a -f --filter label=nosuchlabel=1 | tail -1; $D images ipa --format '{{.Tag}}'; $D rmi ipa:x >/dev/null"),
    ("save multiple tags", "$D tag alpine smt:a; $D tag alpine smt:b; $D save smt:a smt:b | tar -xO manifest.json | tr ',' '\\n' | grep -o 'smt:[ab]' | sort; $D rmi smt:a smt:b >/dev/null"),
    ("events filter container", "$D run --name evf alpine true; $D events --since 1m --until 0s --filter container=evf --filter event=die --format '{{.Type}} {{.Action}} {{.Actor.Attributes.name}}'; $D rm evf >/dev/null"),
    ("container ls size format", "$D run --name cls alpine sh -c 'echo x > /f'; $D ps -a -s --filter name=cls --format '{{.Names}} {{.Size}}' | sed -E 's/[0-9.]+[kMG]?B/<S>/g'; $D rm cls >/dev/null"),
    ("build multiple tags", DF % "FROM alpine\n" + "DOCKER_BUILDKIT=0 $D build -q -t bmt1 -t bmt2:v . >/dev/null 2>&1; $D build -q -t bmt3 -t bmt4 . >/dev/null; $D images --filter reference='bmt*' --format '{{.Repository}}:{{.Tag}}' | sort; $D rmi bmt1 bmt2:v bmt3 bmt4 >/dev/null 2>&1; true"),
    ("commit change and message", "$D run --name cc1 alpine sh -c 'echo c > /c'; $D commit -c 'ENV CC=1' -c 'CMD [\"cat\",\"/c\"]' -m 'msg here' -a 'auth' cc1 ccimg >/dev/null; $D run --rm ccimg; $D image inspect ccimg --format '{{.Comment}} {{.Author}} {{.Config.Env}} {{.Config.Cmd}}'; $D rm cc1 >/dev/null; $D rmi ccimg >/dev/null"),
    ("import with change", "$D create --name ic1 alpine >/dev/null; $D export ic1 | $D import -c 'CMD [\"echo\",\"imported\"]' -c 'ENV X=y' - icimg >/dev/null; $D run --rm icimg; $D image inspect icimg --format '{{.Config.Env}}'; $D rm ic1 >/dev/null; $D rmi icimg >/dev/null"),
    ("run rm detached auto remove", "$D run -d --rm --name rmd alpine true >/dev/null; sleep 2; $D ps -a --filter name=rmd --format '{{.Names}}' | wc -l"),
    ("start attach exit code", "$D create --name sa1 alpine sh -c 'echo started; exit 7' >/dev/null; $D start -a sa1; echo rc=$?; $D rm sa1 >/dev/null"),
    ("restart unless stopped after stop", "$D run -d --name rus --restart unless-stopped alpine sleep 60 >/dev/null; $D stop -t 1 rus >/dev/null; sleep 1; $D inspect rus --format '{{.State.Status}} {{.RestartCount}}'; $D rm rus >/dev/null"),
    ("rename conflicts", "$D create --name rn1 alpine >/dev/null; $D create --name rn2 alpine >/dev/null; $D rename rn1 rn2; echo rc=$?; $D rename nope rn3; echo rc=$?; $D rm rn1 rn2 >/dev/null"),
    ("top args", "$D run -d --name tpa alpine sleep 60 >/dev/null; $D top tpa -o pid,comm | awk 'NR==1{print} NR>1{print $2}'; $D rm -f tpa >/dev/null"),
    ("update memory running", "$D run -d --name umr -m 64m alpine sleep 60 >/dev/null; $D update -m 128m --memory-swap 256m umr >/dev/null; $D exec umr cat /sys/fs/cgroup/memory.max; $D inspect umr --format '{{.HostConfig.Memory}} {{.HostConfig.MemorySwap}}'; $D rm -f umr >/dev/null"),
    ("cp archive and follow", "$D run -d --name cpa alpine sh -c 'mkdir -p /d && echo f > /d/f && ln -s /d/f /d/l && sleep 60' >/dev/null; sleep 0.5; $D cp -L cpa:/d/l $T/l; cat $T/l; $D cp cpa:/d/l $T/l2; test -L $T/l2 && echo link-kept; $D rm -f cpa >/dev/null"),
    ("cp into stopped and missing parent", "$D create --name cpm alpine >/dev/null; echo z > $T/z; $D cp $T/z cpm:/nope/dir/z; echo rc=$?; $D cp $T/z cpm:/tmp/; $D start -a cpm >/dev/null 2>&1; $D rm cpm >/dev/null"),
    ("volume create driver opts tmpfs", "$D volume create -d local -o type=tmpfs -o device=tmpfs -o o=size=1m vtmp >/dev/null; $D run --rm -v vtmp:/v alpine sh -c 'df -k /v | tail -1 | awk \"{print \\$1, \\$2}\"'; $D volume inspect vtmp --format '{{.Options}}'; $D volume rm vtmp"),
    ("volumes from readonly", "$D run -d --name vfr -v /data alpine sleep 60 >/dev/null; $D run --rm --volumes-from vfr:ro alpine touch /data/x; echo rc=$?; $D rm -f -v vfr >/dev/null"),
    ("history no trunc human", "$D tag alpine hnt:x; $D history --no-trunc --format '{{.CreatedBy}}|{{.Comment}}' hnt:x; $D history -q hnt:x | wc -l; $D rmi hnt:x >/dev/null"),
    ("network inspect bridge options", "$D network create -o com.docker.network.bridge.name=fdbr0 --label nl=1 nbo >/dev/null; $D network inspect nbo --format '{{.Options}} {{.Labels}} {{.Internal}} {{.Attachable}} {{.EnableIPv6}}'; $D network rm nbo"),
    ("network create duplicate and rm in use", "$D network create ndup >/dev/null; $D network create ndup; echo rc=$?; $D run -d --name ndu --network ndup alpine sleep 60 >/dev/null; $D network rm ndup; echo rc=$?; $D rm -f ndu >/dev/null; $D network rm ndup"),
    ("events image tag untag", "$D tag alpine evt:1; $D rmi evt:1 >/dev/null; $D events --since 30s --until 0s --filter type=image --filter image=evt:1 --format '{{.Type}} {{.Action}}'"),
    ("system prune volumes", "$D run --name spv alpine true; $D volume create spvv >/dev/null; $D system prune -f --volumes --filter label=nosuch=1 | tail -1; $D ps -a --filter name=spv --format '{{.Names}}'; $D volume ls -q --filter name=spvv; $D rm spv >/dev/null; $D volume rm spvv >/dev/null"),
    ("run workdir relative error", "$D run --rm -w relative alpine pwd; echo rc=$?"),
    ("exec on stopped and paused", "$D create --name eop alpine sleep 60 >/dev/null; $D exec eop true; echo rc=$?; $D start eop >/dev/null; $D pause eop >/dev/null; $D exec eop true; echo rc=$?; $D rm -f eop >/dev/null"),
    ("kill stopped and bad signal", "$D create --name ksb alpine sleep 60 >/dev/null; $D kill ksb; echo rc=$?; $D start ksb >/dev/null; $D kill -s NOPE ksb; echo rc=$?; $D rm -f ksb >/dev/null"),
    ("namespaces host", "$D run --rm --pid host alpine sh -c 'test $(ls /proc | grep -c \"^[0-9]\") -gt 5 && echo pidhost'; $D run --rm --ipc host alpine true && echo ipchost; $D run --rm --uts host alpine true && echo utshost; $D run --rm --cgroupns private alpine cat /proc/self/cgroup"),
    ("hostname with host network", "$D run --rm --network host -h nope alpine true; echo rc=$?"),
    ("runtime and gpus", "$D run --rm --runtime nosuchrt alpine true; echo rc=$?; $D run --rm --runtime runc alpine echo runc-ok"),
    ("container share ns", "$D run -d --name shn alpine sleep 60 >/dev/null; $D run --rm --network container:shn --pid container:shn alpine sh -c 'ps | grep -c \"sleep 60\"'; $D run --rm --network container:shn -p 80:80 alpine true; echo rc=$?; $D rm -f shn >/dev/null"),
    ("images all digests", "$D images --digests alpine --format '{{.Repository}} {{.Digest}}' | sed 's/sha256:[0-9a-f]*/<D>/'; $D images -a --filter reference=alpine --format '{{.Repository}}'"),
    ("network ls default", "$D network ls --format '{{.Name}} {{.Driver}} {{.Scope}}' --filter name=^bridge$ --filter name=^host$ --filter name=^none$ | sort"),
    ("stats no stream format", "$D run -d --name stn alpine sleep 60 >/dev/null; $D stats --no-stream --format '{{.Name}} {{.PIDs}}' stn; $D rm -f stn >/dev/null"),
    ("update pids and restart", "$D run -d --name upr alpine sleep 60 >/dev/null; $D update --pids-limit 50 upr >/dev/null; $D exec upr cat /sys/fs/cgroup/pids.max; $D update --restart on-failure:3 upr >/dev/null; $D inspect upr --format '{{.HostConfig.RestartPolicy.Name}} {{.HostConfig.RestartPolicy.MaximumRetryCount}} {{.HostConfig.PidsLimit}}'; $D rm -f upr >/dev/null"),
    ("swarm service lifecycle", "$D swarm init --advertise-addr 127.0.0.1 >/dev/null 2>&1; $D service create -q --name svc1 --replicas 2 alpine sleep 600 >/dev/null; sleep 3; $D service ls --format '{{.Name}} {{.Mode}} {{.Replicas}} {{.Image}}' | sed 's/@sha256:[0-9a-f]*//'; $D service scale svc1=1 >/dev/null 2>&1; sleep 2; $D service ps svc1 --filter desired-state=running --format '{{.Name}} {{.DesiredState}}'; $D service inspect svc1 --format '{{.Spec.Name}} {{.Spec.Mode.Replicated.Replicas}}'; $D service rm svc1; $D swarm leave --force >/dev/null"),
    ("swarm secrets configs", "$D swarm init --advertise-addr 127.0.0.1 >/dev/null 2>&1; echo s3cr3t | $D secret create sec1 - >/dev/null; echo cfgdata | $D config create cfg1 - >/dev/null; $D secret ls --format '{{.Name}}'; $D config inspect cfg1 --format '{{.Spec.Name}} {{printf \"%s\" .Spec.Data}}'; $D service create -q --name svcs --secret sec1 --config src=cfg1,target=/cfg alpine sh -c 'cat /run/secrets/sec1 /cfg; sleep 600' >/dev/null; sleep 4; $D service logs --raw svcs 2>/dev/null | sort; $D service rm svcs >/dev/null; sleep 1; $D secret rm sec1; $D config rm cfg1; $D swarm leave --force >/dev/null"),
    ("swarm errors", "$D service ls; echo rc=$?; $D swarm init --advertise-addr 127.0.0.1 >/dev/null 2>&1; $D swarm init --advertise-addr 127.0.0.1; echo rc=$?; $D service create --name bad --replicas -1 alpine true; echo rc=$?; $D swarm leave; echo rc=$?; $D swarm leave --force >/dev/null"),
    ("swarm node ls", "$D swarm init --advertise-addr 127.0.0.1 >/dev/null 2>&1; $D node ls --format '{{.Self}} {{.Status}} {{.Availability}} {{.ManagerStatus}}'; $D node inspect self --format '{{.Spec.Role}} {{.Spec.Availability}}'; $D swarm leave --force >/dev/null"),
    ("stack deploy", "$D swarm init --advertise-addr 127.0.0.1 >/dev/null 2>&1; printf 'services:\\n  web:\\n    image: alpine\\n    command: sleep 600\\n    deploy:\\n      replicas: 2\\n' > $T/stack.yml; $D stack deploy -c $T/stack.yml stk 2>&1 | sort; sleep 3; $D stack ls --format '{{.Name}} {{.Services}}'; $D stack services stk --format '{{.Name}} {{.Replicas}}'; $D stack rm stk; sleep 2; $D swarm leave --force >/dev/null"),
    ("exec tty", "$D run -d --name etty alpine sleep 60 >/dev/null; $D exec -t etty sh -c 'test -t 1 && echo is-tty'; $D exec etty sh -c 'test -t 1 || echo not-tty'; $D rm -f etty >/dev/null"),
    ("run tty", "$D run --rm -t alpine sh -c 'test -t 0 && echo tty-in; tty' | tr -d '\\r'"),
    ("inspect size", "$D run --name isz alpine sh -c 'head -c 2048 /dev/zero > /f'; $D inspect -s isz --format '{{.SizeRw}}'; $D container inspect --size isz --format '{{if .SizeRootFs}}hasroot{{end}}'; $D rm isz >/dev/null"),
    ("plugin ls empty", "$D plugin ls --format '{{.Name}}'; $D plugin inspect nosuchplugin; echo rc=$?"),
    ("volume inspect missing and rm force", "$D volume inspect nov; echo rc=$?; $D volume rm -f nov; echo rc=$?; $D volume create vuse >/dev/null; $D run -d --name vu -v vuse:/v alpine sleep 60 >/dev/null; $D volume rm vuse; echo rc=$?; $D rm -f vu >/dev/null; $D volume rm vuse"),
    ("container rm volumes anonymous", "$D run --name cra -v /anon alpine true; V=$($D inspect cra --format '{{range .Mounts}}{{.Name}}{{end}}'); $D rm -v cra >/dev/null; $D volume inspect $V >/dev/null 2>&1; echo exists=$?"),
    ("network connect alias ip", "$D network create --subnet 10.232.0.0/24 nca >/dev/null; $D run -d --name nc1 alpine sleep 60 >/dev/null; $D network connect --alias extra --ip 10.232.0.9 nca nc1; $D inspect nc1 --format '{{(index .NetworkSettings.Networks \"nca\").IPAddress}} {{(index .NetworkSettings.Networks \"nca\").Aliases}}'; $D network connect nca nc1; echo rc=$?; $D rm -f nc1 >/dev/null; $D network rm nca"),
    ("build secret mount", "cd $T && echo topsecret > s.txt && printf 'FROM alpine\\nRUN --mount=type=secret,id=mys cat /run/secrets/mys > /copy\\nCMD cat /copy\\n' > Dockerfile && $D build -q --secret id=mys,src=s.txt -t bsec . >/dev/null && $D run --rm bsec && $D rmi bsec >/dev/null"),
    ("build cache mount", DF % "FROM alpine\nRUN --mount=type=cache,target=/c echo one > /c/f\nRUN --mount=type=cache,target=/c cat /c/f > /seen\nCMD cat /seen\n" + "$D build -q --no-cache -t bcm . >/dev/null && $D run --rm bcm && $D rmi bcm >/dev/null"),
    ("build bind mount from stage", DF % "FROM alpine AS src\nRUN echo from-stage > /data\nFROM alpine\nRUN --mount=type=bind,from=src,source=/data,target=/m cat /m > /out\nCMD cat /out\n" + "$D build -q -t bbm . >/dev/null && $D run --rm bbm && $D rmi bbm >/dev/null"),
    ("build tmpfs mount", DF % "FROM alpine\nRUN --mount=type=tmpfs,target=/scratch echo x > /scratch/f && grep -c \" /scratch tmpfs \" /proc/mounts > /out\nRUN ls /scratch 2>/dev/null | wc -l >> /out\nCMD cat /out\n" + "$D build -q -t btm . >/dev/null && $D run --rm btm && $D rmi btm >/dev/null"),
    ("build unknown first instruction", DF % "17\nFROM alpine\n" + "$D build -q -t bu1 . 2>&1 | grep '^ERROR'; echo rc=${PIPESTATUS[0]}"),
    ("build platform args", DF % "FROM alpine\nARG TARGETPLATFORM\nARG TARGETOS\nARG TARGETARCH\nARG BUILDPLATFORM\nRUN echo $TARGETOS > /o\nCMD cat /o\n" + "$D build -q -t bpa . >/dev/null && $D run --rm bpa && $D rmi bpa >/dev/null"),
    ("build volume expose udp", DF % "FROM alpine\nVOLUME /data\nEXPOSE 53/udp 80\nHEALTHCHECK NONE\n" + "$D build -q -t bve . >/dev/null; $D image inspect bve --format '{{json .Config.Volumes}} {{json .Config.ExposedPorts}} {{json .Config.Healthcheck}}'; $D rmi bve >/dev/null"),
    ("build entrypoint cmd combo", DF % "FROM alpine\nENTRYPOINT [\"echo\", \"ep\"]\nCMD [\"default\"]\n" + "$D build -q -t bec . >/dev/null; $D run --rm bec; $D run --rm bec override; $D rmi bec >/dev/null"),
    ("build dockerfile path and stdin context", "mkdir -p $T/ctx $T/df && echo ctxfile > $T/ctx/f && printf 'FROM alpine\\nCOPY f /f\\nCMD cat /f\\n' > $T/df/Custom.dockerfile && $D build -q -f $T/df/Custom.dockerfile -t bdf $T/ctx >/dev/null && $D run --rm bdf; printf 'FROM alpine\\nCMD echo from-stdin\\n' | $D build -q -t bds - >/dev/null && $D run --rm bds; $D rmi bdf bds >/dev/null"),
    ("build target missing", DF % "FROM alpine AS a\nFROM alpine AS b\n" + "$D build -q --target nope -t btn . 2>&1 | grep '^ERROR'; echo rc=${PIPESTATUS[0]}"),
    ("build arg from env", DF % "FROM alpine\nARG FROMENV\nRUN echo v=$FROMENV > /o\nCMD cat /o\n" + "FROMENV=envval $D build -q --build-arg FROMENV -t bae . >/dev/null && $D run --rm bae && $D rmi bae >/dev/null"),
    ("build iidfile label", DF % "FROM alpine\n" + "$D build -q --iidfile $T/iid --label bl=1 -t bil . >/dev/null; test \"$(cat $T/iid)\" = \"$($D image inspect bil --format '{{.Id}}')\" && echo iid-ok; $D image inspect bil --format '{{.Config.Labels}}'; $D rmi bil >/dev/null"),
    ("build network none", DF % "FROM alpine\nRUN --network=none sh -c 'ip -o link | grep -vc lo' > /o || true\nCMD cat /o\n" + "$D build -q -t bnn . >/dev/null && $D run --rm bnn && $D rmi bnn >/dev/null"),
    ("build add-host", DF % "FROM alpine\nRUN grep -c myhost /etc/hosts > /o\nCMD cat /o\n" + "$D build -q --add-host myhost:10.1.2.3 -t bah . >/dev/null && $D run --rm bah && $D rmi bah >/dev/null"),
    ("build copy link and parents", "cd $T && mkdir -p a/b && echo deep > a/b/f && printf 'FROM alpine\\nCOPY --link a/b/f /linked\\nCOPY --parents a/b/f /p/\\nCMD cat /linked /p/a/b/f\\n' > Dockerfile && $D build -q -t bcl . >/dev/null 2>&1; $D run --rm bcl; $D rmi bcl >/dev/null 2>&1; true"),
    ("build copy exclude", "cd $T && mkdir -p src && echo keep > src/keep.txt && echo drop > src/drop.log && printf '# syntax=docker/dockerfile:1.7-labs\\nFROM alpine\\nCOPY --exclude=*.log src/ /src/\\nCMD ls /src\\n' > Dockerfile && $D build -q -t bce . >/dev/null 2>&1; $D run --rm bce; $D rmi bce >/dev/null 2>&1; true"),
    ("build add checksum", "cd $T && echo payload > p.txt && tar -cf p.tar p.txt && printf 'FROM alpine\\nADD p.tar /x/\\nADD --chown=1:1 p.txt /owned\\nRUN stat -c %%u /owned > /o\\nCMD cat /x/p.txt /o\\n' > Dockerfile && $D build -q -t bak . >/dev/null && $D run --rm bak && $D rmi bak >/dev/null"),
    ("build workdir env expansion", DF % "FROM alpine\nENV BASE=/opt\nWORKDIR $BASE/app\nENV P=${BASE:-x}/bin:$PATH\nRUN pwd > /o && echo $P | cut -d: -f1 >> /o\nCMD cat /o\n" + "$D build -q -t bwe . >/dev/null && $D run --rm bwe && $D rmi bwe >/dev/null"),
    ("build user group", DF % "FROM alpine\nRUN adduser -D -u 4321 bob\nUSER bob:root\nRUN id > /tmp/o\nCMD cat /tmp/o\n" + "$D build -q -t bug . >/dev/null && $D run --rm bug && $D rmi bug >/dev/null"),
    ("build no-cache pull flags", DF % "FROM alpine\nRUN echo n > /n\n" + "$D build -q -t bnc . >/dev/null; $D build -q --no-cache --pull -t bnc . >/dev/null; echo rc=$?; $D rmi bnc >/dev/null"),
    ("build syntax error", DF % "FROM alpine\nNOTACMD foo\n" + "$D build -q -t bse . 2>&1 | grep -E '^ERROR|unknown instruction'; echo rc=${PIPESTATUS[0]}"),
    ("network icc disabled", "$D network create -o com.docker.network.bridge.enable_icc=false nicc >/dev/null; $D run -d --name ic1 --network nicc alpine sleep 60 >/dev/null; $D run --rm --network nicc alpine ping -c1 -W1 ic1 >/dev/null 2>&1; echo ping_rc=$?; $D rm -f ic1 >/dev/null; $D network rm nicc"),
    ("network custom bridge name", "$D network create -o com.docker.network.bridge.name=fdcbr1 ncb >/dev/null; $D run --rm --network host alpine ip -o link show fdcbr1 | grep -c fdcbr1; $D network rm ncb"),
    ("api containers json keys", API + "$D run -d --name ak1 -p 18992:80 -v /av --label a=b alpine sleep 60 >/dev/null; api '/containers/json?all=1&filters=%7B%22name%22%3A%5B%22ak1%22%5D%7D' | keys; $D rm -f -v ak1 >/dev/null"),
    ("api images json keys", API + "api '/images/json?filters=%7B%22reference%22%3A%5B%22alpine%22%5D%7D' | keys"),
    ("api networks json keys", API + "$D network create akn >/dev/null; api /networks/akn | keys; $D network rm akn >/dev/null"),
    ("api volumes json keys", API + "$D volume create akv >/dev/null; api /volumes | python3 -c 'import json,sys; d=json.load(sys.stdin); d[\"Volumes\"]=[v for v in d[\"Volumes\"] if v[\"Name\"]==\"akv\"]; print(json.dumps(d))' | keys; $D volume rm akv >/dev/null"),
    ("api exec inspect keys", API + "$D run -d --name ake alpine sleep 60 >/dev/null; E=$(curl -s $( [ ${DOCKER_HOST%%://*} = unix ] && echo --unix-socket ${DOCKER_HOST#unix://} ) -X POST -H 'Content-Type: application/json' -d '{\"Cmd\":[\"true\"]}' http://$( [ ${DOCKER_HOST%%://*} = unix ] && echo d || echo ${DOCKER_HOST#tcp://} )/v1.47/containers/ake/exec | python3 -c 'import json,sys; print(json.load(sys.stdin)[\"Id\"])'); api /exec/$E/json | keys; $D rm -f ake >/dev/null"),
    ("api container wait and errors", API + "api /containers/nonexist/json; echo; api /containers/nonexist/wait POST; echo; api /images/nonexist:1/json; echo; api /networks/nonexist; echo; api /volumes/nonexist; echo"),
    ("api system df keys", API + "api /system/df | keys | grep -v '^/Images\\[\\]\\|^/Containers\\[\\]\\|^/Volumes\\[\\]\\|^/BuildCache\\[\\]'"),
    ("api version keys", API + "api /version | keys | grep -v Components"),
    ("api ping and headers", API + "api /_ping; echo; case $DOCKER_HOST in unix://*) curl -sI --unix-socket ${DOCKER_HOST#unix://} http://d/_ping;; *) curl -sI http://${DOCKER_HOST#tcp://}/_ping;; esac | grep -io '^\\(api-version\\|ostype\\|docker-experimental\\|cache-control\\|pragma\\):' | tr A-Z a-z | sort"),
    ("api unknown endpoint", API + "api /nosuchendpoint; echo; api /v1.12/version; echo; api /v1.99/version | sed -E 's/version is 1\\.[0-9]+/version is <MAX>/'; echo"),
    ("api v1.57 container shapes", API + "$D run -d --name ak57 --health-cmd true alpine sleep 60 >/dev/null; api '/v1.57/containers/json?filters=%7B%22name%22%3A%5B%22ak57%22%5D%7D' | keys | grep -v '^\\[\\]/ImageManifestDescriptor/annotations/'; api /v1.57/containers/ak57/json | keys | grep -v '^/ImageManifestDescriptor/annotations/\\|^/State/Health/Log\\|^/Config/Healthcheck'; $D rm -f ak57 >/dev/null"),
    ("api v1.57 image shapes", API + "api '/v1.57/images/json?filters=%7B%22reference%22%3A%5B%22alpine%22%5D%7D' | keys; api /v1.57/images/alpine/json | keys"),
    ("api v1.57 network shapes", API + "$D network create --subnet 10.233.0.0/24 ak57n >/dev/null; api /v1.57/networks/ak57n | keys; api /v1.57/networks/ak57n | python3 -c 'import json,sys; print(json.dumps(json.load(sys.stdin)[\"Status\"], sort_keys=True))'; $D network rm ak57n >/dev/null"),
    ("api v1.57 info and df shapes", API + "printf 'FROM alpine\\nRUN echo df-cache > /c\\n' | $D build -q -t dfc - >/dev/null; api /v1.57/info | keys | grep -v '^/Swarm/\\|^/Plugins/\\|^/Runtimes/\\|^/Containerd/\\|^/RegistryConfig/\\|^/FirewallBackend/Info\\|^/DefaultAddressPools\\|^/GenericResources\\|^/CDISpecDirs\\|^/Warnings\\|^/DriverStatus\\|^/SecurityOptions\\|^/Labels'; api /v1.57/system/df | python3 -c 'import json,sys; d=json.load(sys.stdin); print(sorted(d.keys())); print(sorted(d[\"ImageUsage\"].keys()), sorted(d[\"ContainerUsage\"].keys()), sorted(d[\"BuildCacheUsage\"].keys()))'; $D rmi dfc >/dev/null"),
    ("exec detached and privileged", "$D run -d --name edp alpine sleep 60 >/dev/null; $D exec -d edp sh -c 'echo d > /tmp/d'; sleep 0.5; $D exec edp cat /tmp/d; $D exec --privileged edp sh -c 'grep CapEff /proc/self/status'; $D rm -f edp >/dev/null"),
    ("exec user env", "$D run -d --name xe -e BASE=1 alpine sleep 60 >/dev/null; $D exec -u 1000 xe id -u; $D exec -e EXTRA=2 xe sh -c 'echo $BASE $EXTRA'; $D exec -i xe cat <<< piped; $D rm -f xe >/dev/null"),
    ("logs tail follow exit", "$D run -d --name lt alpine sh -c 'for i in 1 2 3 4 5; do echo l$i; done; sleep 1' >/dev/null; $D logs -f --tail 2 lt; $D rm -f lt >/dev/null"),
    ("ps last and quiet", "$D run --name pl1 alpine true; $D run --name pl2 alpine true; $D ps -a -n 1 --format '{{.Names}}'; $D ps -a -l --format '{{.Names}}'; $D ps -aq --filter name=pl | wc -l; $D rm pl1 pl2 >/dev/null"),
    ("ps filter exited label ancestor", "$D run --name pe1 --label k=v alpine sh -c 'exit 2'; $D run --name pe2 alpine true; $D ps -a --filter exited=2 --format '{{.Names}}'; $D ps -a --filter label=k=v --format '{{.Names}}'; $D ps -a --filter ancestor=alpine --filter name=pe --format '{{.Names}}' | sort; $D rm pe1 pe2 >/dev/null"),
    ("images filters", "$D tag alpine imgf:one; $D images --filter reference='imgf*' --format '{{.Repository}}:{{.Tag}}'; $D images --filter dangling=true --filter reference=imgf --format '{{.Repository}}'; $D rmi imgf:one >/dev/null"),
    ("inspect type and multiple", "$D run -d --name it1 alpine sleep 60 >/dev/null; $D inspect --type container --format '{{.Name}}' it1; $D inspect --type image --format '{{.Os}}' alpine; $D inspect --type volume it1; echo rc=$?; $D inspect --format '{{.Name}}' it1 nope; echo rc=$?; $D rm -f it1 >/dev/null"),
    ("run cap drop and nnp", "$D run --rm --cap-drop ALL alpine sh -c 'grep CapEff /proc/self/status'; $D run --rm --security-opt no-new-privileges alpine sh -c 'grep NoNewPrivs /proc/self/status'"),
    ("run stop signal timeout inspect", "$D create --name ss --stop-signal SIGUSR1 --stop-timeout 7 alpine >/dev/null; $D inspect ss --format '{{.Config.StopSignal}} {{.Config.StopTimeout}}'; $D rm ss >/dev/null"),
    ("run invalid name and ref", "$D run --name 'bad name' alpine true; echo rc=$?; $D run --rm 'UPPER/Case' true; echo rc=$?; $D create --name ok-1 alpine >/dev/null && $D rm ok-1"),
    ("run env passthrough", "export PASS_ME=fromhost; $D run --rm -e PASS_ME -e UNSET_VAR alpine sh -c 'echo ${PASS_ME}; env | grep -c UNSET_VAR'"),
    ("container update restart", "$D run -d --name cu alpine sleep 60 >/dev/null; $D update --restart always cu >/dev/null; $D inspect cu --format '{{.HostConfig.RestartPolicy.Name}}'; $D update --cpus 0.5 cu >/dev/null; $D inspect cu --format '{{.HostConfig.NanoCpus}}'; $D rm -f cu >/dev/null"),
    ("volume ls filters", "$D volume create --label a=b vlf1 >/dev/null; $D volume create vlf2 >/dev/null; $D volume ls --filter label=a=b --format '{{.Name}}'; $D volume ls -q --filter name=vlf | sort; $D volume rm vlf1 vlf2"),
]

PATTERNS = [
    (r"sha256:[0-9a-f]{64}", "sha256:<ID>"),
    (r"\b[0-9a-f]{64}\b", "<ID64>"),
    (r"\b[0-9a-f]{12}\b", "<ID12>"),
    (r"\d{4}-\d{2}-\d{2}T\d{2}:\d{2}:\d{2}(\.\d+)?(Z|[+-]\d{2}:\d{2})", "<TIME>"),
    (r"(Less than a second|About a minute|About an hour|\d+ (seconds|minutes|hours|days|weeks|months|years)) ago", "<AGO>"),
    (r"Up (Less than a second|About a minute|About an hour|\d+ (seconds|minutes|hours))", "Up <DUR>"),
    (r"\b\d{1,3}\.\d{1,3}\.\d{1,3}\.\d{1,3}\b", "<IP>"),
    (r"\b\d+(\.\d+)?\s?(B|kB|KB|MB|GB)\b", "<SIZE>"),
    (r"/tmp/tmp[a-z0-9_]{8}", "<TMP>"),
    (r"[ \t]+", " "),
]


def normalize(text):
    for pat, rep in PATTERNS:
        text = re.sub(pat, rep, text)
    return "\n".join(l.rstrip() for l in text.strip().splitlines())


def run(host, script, tmp):
    env = dict(os.environ, DOCKER_HOST=host, D="timeout -s KILL 120 " + os.environ.get("DOCKER_CLI", "docker-cli"), T=tmp)
    p = subprocess.run(["bash", "-c", script], env=env, capture_output=True, text=True, timeout=300)
    return normalize(p.stdout + "\n--stderr--\n" + p.stderr + f"\n--exit {p.returncode}--")


mismatch = 0
for name, script in CASES:
    if ONLY and name not in ONLY:
        continue
    with tempfile.TemporaryDirectory() as a, tempfile.TemporaryDirectory() as b:
        ref, got = run(REF, script, a), run(UNDER, script, b)
    if ref == got:
        print(f"ok    {name}")
        continue
    mismatch += 1
    print(f"DIFF  {name}")
    import difflib
    for line in difflib.unified_diff(ref.splitlines(), got.splitlines(), "docker", "fdock", lineterm="", n=1):
        print("      " + line)

print(f"cases={len(CASES) if not ONLY else len(ONLY)} mismatched={mismatch}")
sys.exit(1 if mismatch else 0)
