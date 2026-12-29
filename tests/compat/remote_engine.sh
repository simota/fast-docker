#!/bin/bash
usage="usage: REF=docker FAST_DOCKER=fast-docker $0 CONTEXT [NAME...]: runs each case on the engine of CONTEXT with both CLIs and compares output and exit status"
[ -n "$1" ] || { echo "$usage" >&2; exit 2; }
CONTEXT=$1
shift
REF=${REF:-docker}
LIMIT=${CASE_TIMEOUT:-60}
FAST=${FAST_DOCKER:-$PWD/target/release/fast-docker}
work=$(mktemp -d "$HOME/.fast-docker-remote.XXXXXX")
trap 'rm -rf "$work"' EXIT
only=" $* "
failed=0
total=0

normalize() {
perl -pe 's/\e\[[0-9;]*[A-Za-z]//g; s/sha256:[0-9a-f]{64}/SHA/g; s/\b[0-9a-f]{64}\b/ID/g; s/\b[0-9a-f]{12}\b/ID/g; s/[ \t\r]+$//; s/\d{4}-\d\d-\d\dT[0-9:.]+(Z|[+-][0-9:]+)/TIME/g'
}

run() {
  local side=$1 cli=$2 name=$3 script=$4
  local dir="$work/$name/$side"
  mkdir -p "$dir"
  (
    cd "$dir" || exit 99
    d() { "$cli" --context "$CONTEXT" "$@"; }
    eval "$script"
  ) >"$work/$name.$side.out" 2>"$work/$name.$side.err" </dev/null &
  local pid=$! waited=0
  while kill -0 "$pid" 2>/dev/null; do
    if [ "$waited" -ge "$((LIMIT * 5))" ]; then
      pkill -P "$pid"
      kill "$pid"
      echo "timed out after ${LIMIT}s" | tee -a "$work/$name.$side.err" >>"$work/$name.$side.out"
      break
    fi
    sleep 0.2
    waited=$((waited + 1))
  done
  wait "$pid" 2>/dev/null
  echo "exit $?" >>"$work/$name.$side.out"
}

same() {
  local name=$1 script=$2
  [ "$only" = "  " ] || [[ "$only" == *" $name "* ]] || return
  total=$((total + 1))
  run ref "$REF" "$name" "$script"
  run fast "$FAST" "$name" "$script"
  if ! diff <(normalize <"$work/$name.ref.out") <(normalize <"$work/$name.fast.out") >"$work/$name.diff"; then
    failed=$((failed + 1))
    echo "FAIL $name (< official, > fast-docker)"
    cat "$work/$name.diff"
    echo "  official stderr: $(tail -2 "$work/$name.ref.err" | cut -c1-300)"
    echo "  fast-docker stderr: $(tail -2 "$work/$name.fast.err" | cut -c1-300)"
  fi
}

"$REF" --context "$CONTEXT" pull -q alpine >/dev/null || exit 1

same run 'd run --rm alpine echo hi; d run --rm alpine sh -c "echo e >&2; exit 7"; echo $?'
same run-missing 'd run --rm alpine nope 2>/dev/null; echo $?; d run --rm alpine /etc 2>/dev/null; echo $?; d run --rm --pull never no/such 2>/dev/null; echo $?'
same run-stdin 'echo abc | d run --rm -i alpine wc -c; head -c 3000000 /dev/zero | d run --rm -i alpine sh -c "wc -c; echo done"'
same run-output 'd run --rm alpine sh -c "head -c 5000000 /dev/zero" | wc -c | tr -d " "'
same run-options 'X=1 d run --rm -e A=b -e X -e NOPE -w /tmp -u 1:2 --hostname h --tmpfs /t:size=1m --ulimit nofile=1024:2048 --read-only --label l=1 --add-host q:1.2.3.4 alpine sh -c "echo \$A \$X \${NOPE-unset}; pwd; id -u; hostname; ulimit -n; touch /x 2>&1; grep q /etc/hosts; df /t | tail -1 | tr -s \" \" | cut -d\" \" -f2"'
same run-entrypoint 'd run --rm --entrypoint echo alpine a b; d run --rm --entrypoint "" alpine echo c'
same run-tty 'd run --rm -t alpine sh -c "test -t 1 && echo tty"'
same run-volume 'd volume create rv >/dev/null; d run --rm -v rv:/v alpine sh -c "echo x >/v/f"; d run --rm --mount type=volume,src=rv,dst=/v,readonly alpine sh -c "cat /v/f; touch /v/g 2>&1"; d run --rm -v /anon alpine sh -c "mount | grep -c /anon"; d volume rm rv'
same run-signal 'd run --name rsig alpine sh -c "trap \"echo got; exit 5\" TERM; echo up; while :; do sleep 0.1; done" & sleep 2; d kill -s TERM rsig; wait $!; echo $?; d rm rsig'
same detached 'd run -d --name rdet alpine sleep 60 | wc -c | tr -d " "; d ps --filter name=rdet --format "{{.Names}} {{.Image}} {{.Command}} {{.State}} {{.Networks}} {{.LocalVolumes}}"; d ps -q --filter name=rdet; d exec rdet echo in; d exec rdet sh -c "exit 3"; echo $?; echo abc | d exec -i rdet cat; d exec -e K=v -w /tmp -u 3 rdet sh -c "echo \$K; pwd; id -u"; d exec rdet nope 2>/dev/null; echo $?; d rename rdet rdet2; d pause rdet2; d ps --filter name=rdet2 --format "{{.State}}"; d unpause rdet2; d update --memory 64m --memory-swap 64m rdet2; d inspect -f "{{.HostConfig.Memory}} {{.Config.Cmd}}" rdet2; d top rdet2 | wc -l | tr -d " "; d stats --no-stream --format "{{.Name}} {{.PIDs}}" rdet2; d stop -t 0 rdet2; d wait rdet2; d start rdet2; d restart -t 0 rdet2; d rm rdet2; echo $?; d rm -f rdet2 gone; echo $?'
same create-start 'd create --name rcs alpine sh -c "echo out; sleep 0.3; echo err >&2; exit 4"; d start -a rcs 2>/dev/null; echo $?; d logs rcs 2>/dev/null; d logs --tail 1 rcs 2>&1 >/dev/null; d ps -a --filter name=rcs --format "{{.Status}}" | cut -d" " -f1-2; d ps -a --filter name=rcs --no-trunc --format "{{.Command}}"; d rm rcs'
same follow-logs 'd run -d --name rfl alpine sh -c "for i in 1 2 3; do echo \$i; sleep 0.3; done" >/dev/null; d logs -f rfl; d logs -t rfl | cut -c1-2; d rm rfl'
same attach 'd run -d -i --name rat alpine sh -c "read x; sleep 1; echo got \$x; sleep 1; exit 6" >/dev/null; echo hey | d attach rat; echo $?; d rm rat'
same ports 'd run -d --name rpt -p 127.0.0.1:18099:80 -p 18098:53/udp alpine sleep 60 >/dev/null; d port rpt; d port rpt 80; d port rpt 81 2>/dev/null; echo $?; d ps --filter name=rpt --format "{{.Ports}}"; d rm -f rpt'
same copy 'd create --name rcp alpine sleep 1 >/dev/null; mkdir -p s/n; echo 1 >s/a; echo 2 >s/n/b; ln -s a s/l; chmod 750 s/n; echo f >f; d cp f rcp:/tmp; d cp f rcp:/tmp/g; d cp s rcp:/tmp; d cp s/. rcp:/opt; d cp s rcp:/tmp/newdir; d cp f rcp:/no/such/ 2>/dev/null; echo $?; d cp rcp:/tmp out; find out | sort; ls -l out/s | cut -c1-10; readlink out/s/l; d cp rcp:/tmp/g .; cat g; d cp rcp:/opt/. o2; d cp rcp:/tmp/s - | tar tf - | sort; COPYFILE_DISABLE=1 tar cf - s | d cp - rcp:/srv; d cp rcp:/srv/s/n/b -| tar xOf -; d cp rcp:/nope . 2>/dev/null; echo $?; d diff rcp | sort; d cp -L rcp:/tmp/s/l ll; cat ll; d rm rcp'
same copy-owner 'echo f >f; d run -d --name rco alpine sleep 60 >/dev/null; d cp f rco:/f; d exec rco stat -c "%a" /f; d rm -f rco'
same images 'd tag alpine rimg:v1; d images --format "{{.Repository}}:{{.Tag}} {{.Size}}" rimg; d images -q rimg | wc -l | tr -d " "; d history --format "{{.CreatedBy}}|{{.Size}}" rimg:v1; d image inspect -f "{{.Os}} {{.RepoTags}}" rimg:v1 | tr " " "\n" | grep -c rimg; d rmi rimg:v1; d rmi rimg:v1 2>/dev/null; echo $?'
same commit 'd run --name rcm alpine sh -c "echo z >/z"; d commit -m msg -a me -c "ENV Q=1" rcm rcmi:t | wc -c | tr -d " "; d run --rm rcmi:t sh -c "cat /z; echo \$Q"; d rm rcm; d rmi rcmi:t | wc -l | tr -d " "'
same save-load 'd tag alpine rsv:1; d save rsv:1 | tar tf - | grep -c manifest.json; d save -o s.tar rsv:1; d rmi rsv:1 >/dev/null; d load -i s.tar; d load -q <s.tar; d rmi rsv:1 >/dev/null'
same export-import 'd create --name rex alpine true >/dev/null; d export rex | tar tf - | grep -c "^bin/$"; d export -o e.tar rex; d import -c "CMD [\"echo\",\"imp\"]" e.tar rimp:1 | wc -c | tr -d " "; d run --rm rimp:1; d rm rex; d rmi rimp:1 >/dev/null'
same build 'printf "FROM alpine AS a\nARG V=0\nCOPY . /ctx\nRUN echo v=\$V >/v && ls /ctx | sort >/ls\nRUN <<EOT\necho here >/h\nEOT\nFROM a AS b\nLABEL x=y\n" >Dockerfile; echo skip >.dockerignore; echo 1 >skip; echo 2 >keep; d build -q -t rbd --build-arg V=9 . | wc -c | tr -d " "; d run --rm rbd sh -c "cat /v /ls /h"; mkdir o; printf "FROM alpine\nCOPY keep /k\n" >o/Df; d build -q -f o/Df -t rbd2 . >/dev/null; d run --rm rbd2 cat /k; echo FROM alpine | d build -q -t rbd3 - >/dev/null; echo $?; printf "FROM alpine\nRUN exit 3\n" | d build - 2>/dev/null; echo $?; d build -t x nope 2>/dev/null; echo $?; d rmi rbd rbd2 rbd3 >/dev/null'
same network 'd network create --subnet 10.77.0.0/24 --label a=b rnet | wc -c | tr -d " "; d network ls --filter name=rnet --format "{{.Name}} {{.Driver}} {{.Scope}} {{.Internal}} {{.Labels}}"; d network inspect -f "{{range .IPAM.Config}}{{.Subnet}}{{end}}" rnet; d run -d --name rnc --network rnet --network-alias al --ip 10.77.0.9 alpine sleep 60 >/dev/null; d run --rm --network rnet alpine sh -c "getent hosts al | tr -s \" \""; d network disconnect rnet rnc; d network connect --alias z rnet rnc; d inspect -f "{{range \$k, \$v := .NetworkSettings.Networks}}{{\$k}}{{end}}" rnc; d network rm rnet 2>/dev/null; echo $?; d rm -f rnc; d network rm rnet; d network inspect rnet 2>/dev/null; echo $?'
same volume 'd volume create --label k=v rvol; d volume ls --filter name=rvol --format "{{.Driver}} {{.Name}}"; d volume ls -q --filter label=k=v; d volume inspect -f "{{.Name}} {{.Driver}} {{.Labels}}" rvol; d volume rm rvol; d volume rm rvol 2>/dev/null; echo $?'
same inspect 'd create --name rin alpine true >/dev/null; d inspect rin | grep -c "\"Name\": \"/rin\""; d inspect --type image rin 2>/dev/null; echo $?; d inspect rin -f "{{.Nope}}" >/dev/null 2>&1; echo $?; d rm rin'
same events 'd run --rm --name rev-$side alpine true; sleep 1; d events --since 20s --until 0s --filter container=rev-$side --format "{{.Type}} {{.Action}}" | sort'
same prune 'd run --name rpr --label prune=me alpine true; d container prune -f --filter label=prune=me; d network create --label prune=me rprn >/dev/null; d network prune -f --filter label=prune=me; d volume create --label prune=me rprv; d volume prune -af --filter label=prune=me; echo n | d system prune | tail -1'
same system 'd system df --format "{{.Type}}"; d info -f "{{.OSType}} {{.Driver}}"; d version -f "{{.Server.Version}}"; d search --limit 1 --format "{{.Name}}" alpine'
same errors 'for c in "start gone" "stop gone" "logs gone" "exec gone true" "port gone" "top gone" "cp gone:/x ." "commit gone" "rename gone a" "tag gone a" "history gone" "wait gone" "attach gone" "diff gone" "export gone" "update --memory 64m gone" "network connect gone gone" "pull no/such/image/x" "push gone" "save gone" "stats --no-stream gone"; do d $c >/dev/null 2>&1; echo "$c: $?"; done'
same compose 'printf "services:\n  web:\n    build: .\n    command: sh -c \"echo web-up; exec sleep 60\"\n    environment: {A: b}\n    ports: [\"18097:80\"]\n    volumes: [data:/d]\n    healthcheck: {test: \"true\", interval: 1s}\n  dep:\n    image: alpine\n    command: echo dep-done\n    depends_on: {web: {condition: service_healthy}}\nvolumes: {data: {}}\n" >compose.yaml; echo FROM alpine >Dockerfile; d compose -p rcomp up -d >/dev/null 2>&1; echo $?; d compose -p rcomp ps -a --format "{{.Service}} {{.State}}" | sort; d compose ls --format json | grep -c rcomp; d compose -p rcomp logs --no-color --no-log-prefix web; d compose -p rcomp exec -T web sh -c "echo \$A; exit 2"; echo $?; d compose -p rcomp run --rm -T web echo once 2>/dev/null; echo t >t; d compose -p rcomp cp t web:/t 2>/dev/null; d compose -p rcomp exec -T web cat /t; d compose -p rcomp stop -t 0 2>/dev/null; d compose -p rcomp down -v --rmi local 2>/dev/null; echo $?; d ps -aq --filter label=com.docker.compose.project=rcomp; d volume ls -q --filter label=com.docker.compose.project=rcomp'
same compose-foreground 'printf "services:\n  a:\n    image: alpine\n    command: sh -c \"echo one; exit 3\"\n" >compose.yaml; d compose -p rcfg up --exit-code-from a 2>/dev/null | grep -E "one|exited" | sed "s/ *|/ |/"; echo ${PIPESTATUS[0]}; d compose -p rcfg down 2>/dev/null; echo $?'
same swarm 'd swarm init --advertise-addr 127.0.0.1 >/dev/null; d node ls --format "{{.Status}} {{.ManagerStatus}}"; d service create -q --name rsv --replicas 2 alpine sleep 600 | wc -c | tr -d " "; d service ls --format "{{.Name}} {{.Mode}} {{.Replicas}}"; d service scale rsv=1 >/dev/null; d service inspect -f "{{.Spec.Mode.Replicated.Replicas}}" rsv; echo sec | d secret create rsec - | wc -c | tr -d " "; d secret ls --format "{{.Name}}"; d secret rm rsec | wc -c | tr -d " "; d service rm rsv; printf "services:\n  s:\n    image: alpine\n    command: sleep 600\n" >st.yml; d stack deploy -d -c st.yml rst; d stack services --format "{{.Name}}" rst; d stack rm rst 2>/dev/null >/dev/null; echo $?; d swarm leave --force >/dev/null; echo $?'

echo "cases=$total failed=$failed"
[ "$failed" -eq 0 ]
