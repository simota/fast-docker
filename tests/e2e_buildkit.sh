#!/bin/bash
F="env -u DOCKER_HOST ${FAST_DOCKER:-target/release/fast-docker}"
SOCK=/run/fast-docker-bk.sock
export DOCKER_HOST=unix://$SOCK
export DOCKER_BUILDKIT=1
export BUILDKIT_PROGRESS=plain
D="timeout -s KILL 120 docker-cli"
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

docker-cli buildx version >/dev/null 2>&1 || { echo "docker buildx plugin is required"; exit 2; }
$F system service --socket $SOCK 2>/tmp/bk-api.log &
API=$!
for i in $(seq 1 100); do [ -S $SOCK ] && break; sleep 0.05; done

check "buildx ls" "docker" "$($D buildx ls 2>&1)"
check "buildx inspect running" "running" "$($D buildx inspect 2>&1)"

B=$(mktemp -d)
mkdir -p $B/sub $B/ignored
echo ctx-file > $B/a.txt
echo secret-not-shipped > $B/ignored/x
echo "ignored" > $B/.dockerignore
cat > $B/Dockerfile <<'EOF'
FROM alpine AS base
ARG GREETING=default
RUN echo "run-$GREETING" > /greet && echo "log-line-from-run"
COPY a.txt /a.txt
COPY . /ctx
LABEL stage=base

FROM base AS final
RUN cat /greet
CMD ["cat", "/a.txt"]
EOF
out=$($D build -t bk1 --build-arg GREETING=hello --label lab=v1 --iidfile $B/iid $B 2>&1)
check "build succeeds" "naming to docker.io/library/bk1:latest" "$out"
mkdir -p $B/steps
printf 'FROM alpine AS base\nENV A=b\nWORKDIR /app\nRUN true\nRUN true\nFROM base\nRUN echo two-empty-layers > /r\nCMD ["cat", "/r"]\n' > $B/steps/Dockerfile
steps=$($D build --progress=plain --no-cache -t bksteps $B/steps 2>&1)
check "build step numbering counts filesystem steps" "[base 2/4] WORKDIR /app" "$steps"
check "build step numbering per stage" "[stage-1 1/1] RUN echo two-empty-layers" "$steps"
check "build transfer status" "#1 transferring dockerfile:" "$steps"
check "build repeated empty layers run" "two-empty-layers" "$($F run --rm bksteps 2>&1)"
$F rmi bksteps >/dev/null
check "build vertex names" "[base 3/4] COPY a.txt /a.txt" "$out"
check "build vertex names expand args" "[base 2/4] RUN echo \"run-hello\"" "$out"
check "build run log" "log-line-from-run" "$out"
check "build image runs" "ctx-file" "$($F run --rm bk1)"
check "build arg" "run-hello" "$($F run --rm bk1 cat /greet)"
check "label" "v1" "$($F inspect -f '{{index .Config.Labels "lab"}}' bk1)"
check "dockerignore applied" "No such file" "$($F run --rm bk1 ls /ctx/ignored 2>&1)"
check "iidfile" "$($F inspect -f '{{.Id}}' bk1)" "$(cat $B/iid)"
check "rebuild cached" "CACHED" "$($D build -t bk1 --build-arg GREETING=hello --label lab=v1 $B 2>&1)"
check "target stage" "stage" "$($D build -t bk2 --target base $B 2>&1 && $F inspect -f '{{json .Config.Labels}}' bk2)"
check "quiet prints id" "sha256:" "$($D build -q $B 2>/dev/null)"

$D build -o type=local,dest=$B/out $B >/dev/null 2>&1
check "output local file" "ctx-file" "$(cat $B/out/a.txt 2>&1)"
check "output local symlink" "/bin/busybox" "$(readlink $B/out/bin/sh 2>&1)"
check "output local mode" "755" "$(stat -c %a $B/out/bin/busybox 2>&1)"
$D build -o type=tar,dest=$B/out.tar $B >/dev/null 2>&1
check "output tar" "a.txt" "$(tar -tf $B/out.tar 2>&1)"

printf 'FROM alpine\nRUN echo from-sub-dockerfile\n' > $B/sub/Dockerfile.custom
check "custom dockerfile path" "from-sub-dockerfile" "$($D build -t bk3 -f $B/sub/Dockerfile.custom $B 2>&1)"
check "dockerfile from stdin" "naming to docker.io/library/bk4" "$(printf 'FROM alpine\nRUN true\n' | $D build -t bk4 -f - $B 2>&1)"

printf 'FROM alpine\nRUN exit 7\n' > $B/sub/Dockerfile.fail
out=$($D build -f $B/sub/Dockerfile.fail $B 2>&1)
check "failing build exit code" "1" "$?"
check "failing build message" "ERROR" "$out"

mkdir -p $B/named
echo named-ctx > $B/named/n.txt
printf 'FROM alpine\nCOPY --from=extra n.txt /n.txt\nCOPY --from=tools /bin/busybox /bb\nRUN --mount=from=extra,target=/m cat /m/n.txt\n' > $B/sub/Dockerfile.named
out=$($D build -t bk5 --build-context extra=$B/named --build-context tools=docker-image://busybox -f $B/sub/Dockerfile.named $B 2>&1)
check "named context mount" "named-ctx" "$out"
check "named context copy" "named-ctx" "$($F run --rm bk5 cat /n.txt 2>&1)"
check "named context image" "size=$($F run --rm busybox stat -c %s /bin/busybox)" "size=$($F run --rm bk5 stat -c %s /bb 2>&1)"

cat > $B/sub/Dockerfile.lint <<'EOF2'
ARG BASE=alpine
# builder compiles the app
FROM $BASE as Builder
# MODE selects the build mode
ARG MODE=release
RUN --mount=type=secret,id=npmrc true
CMD echo hi
EOF2
check "call outline" "MODE" "$($D build --call outline -f $B/sub/Dockerfile.lint $B 2>&1)"
check "call outline secret" "npmrc" "$($D build --call outline -f $B/sub/Dockerfile.lint $B 2>&1)"
check "call targets" "Builder (default)" "$($D build --call targets -f $B/sub/Dockerfile.lint $B 2>&1)"
out=$($D build --check -f $B/sub/Dockerfile.lint $B 2>&1)
check "check exit code" "1" "$?"
check "check finds casing" "WARNING: FromAsCasing" "$out"
check "check finds json args" "JSONArgsRecommended" "$out"
check "check source excerpt" ">>> FROM \$BASE as Builder" "$out"
check "check clean" "no warnings found" "$($D build --check -f $B/sub/Dockerfile.custom $B 2>&1)"
check "build shows warnings" "warnings found" "$($D build -f $B/sub/Dockerfile.lint $B 2>&1)"
printf '# check=error=true\nFROM alpine as x\n' > $B/sub/Dockerfile.strict
check "check error fails build" "lint violation found for rules: FromAsCasing" "$($D build -f $B/sub/Dockerfile.strict $B 2>&1)"

echo -n top-secret > $B/sfile
printf 'FROM alpine\nRUN --mount=type=secret,id=mysec cat /run/secrets/mysec\n' > $B/sub/Dockerfile.secret
check "secret mount" "top-secret" "$($D build --no-cache --secret id=mysec,src=$B/sfile -f $B/sub/Dockerfile.secret $B 2>&1)"

eval "$(ssh-agent -s)" >/dev/null
printf 'FROM alpine\nRUN apk add -q --no-cache openssh-client\nRUN --mount=type=ssh ssh-add -l; echo agent-exit=$?\n' > $B/sub/Dockerfile.ssh
check "ssh forward" "agent-exit=1" "$($D build --no-cache --ssh default -f $B/sub/Dockerfile.ssh $B 2>&1)"
ssh-agent -k >/dev/null

mkdir -p $B/comp
printf 'FROM alpine\nRUN echo compose-bk\n' > $B/comp/Dockerfile
printf 'services:\n  app:\n    build: .\n    image: bkcompose\n' > $B/comp/compose.yaml
(cd $B/comp && timeout -s KILL 120 docker-cli compose build >/dev/null 2>&1)
check "compose build" "sha256:" "$($F image inspect -f '{{.Id}}' bkcompose 2>&1)"

case $(uname -m) in aarch64) OTHER=linux/amd64; OTHER_M=x86_64;; *) OTHER=linux/arm64; OTHER_M=aarch64;; esac
mkdir -p $B/mp
printf 'FROM alpine\nRUN uname -m > /arch\n' > $B/mp/Dockerfile
out=$($D build --platform linux/amd64,linux/arm64 -t bkmp $B/mp 2>&1)
check "multi-platform build" "[$OTHER 2/2] RUN" "$out"
check "multi-platform default variant" "$(uname -m)" "$($F run --rm bkmp cat /arch 2>&1)"
check "multi-platform other variant" "$OTHER_M" "$($F run --rm --platform $OTHER bkmp cat /arch 2>&1)"
check "multi-platform single listing" "1" "$($F images -q bkmp | wc -l)"
MPID=$($F image inspect -f '{{.Id}}' bkmp)
check "multi-platform id is index digest" "application/vnd.oci.image.index.v1+json" "$(jq -r .mediaType /var/lib/fast-docker/image/blobs/sha256/${MPID#sha256:} 2>&1)"
check "docker cli sees index id" "$MPID" "$($D image inspect -f '{{.Id}}' bkmp 2>&1)"
check "run by index id" "$(uname -m)" "$($F run --rm ${MPID:7:12} cat /arch 2>&1)"
$F tag bkmp bkmp:copy
check "tag keeps index" "$MPID" "$($F image inspect -f '{{.Id}}' bkmp:copy 2>&1)"
check "tag keeps platforms" "$OTHER_M" "$($F run --rm --platform $OTHER bkmp:copy cat /arch 2>&1)"
$F rmi bkmp:copy >/dev/null
$D build --platform linux/amd64,linux/arm64 -o type=oci,dest=$B/mp/o.tar $B/mp >/dev/null 2>&1
mkdir -p $B/mp/o && tar -xf $B/mp/o.tar -C $B/mp/o
idx=$(jq -r '.manifests[0].digest' $B/mp/o/index.json | cut -d: -f2)
check "oci export index" "amd64 arm64" "$(jq -r '[.manifests[].platform.architecture] | sort | join(" ")' $B/mp/o/blobs/sha256/$idx 2>&1)"
mf=$(jq -r '.manifests[0].digest' $B/mp/o/blobs/sha256/$idx | cut -d: -f2)
check "oci export gzip layers" "application/vnd.oci.image.layer.v1.tar+gzip" "$(jq -r '.layers[0].mediaType' $B/mp/o/blobs/sha256/$mf 2>&1)"
$F save -o $B/mp/s.tar bkmp
$F rmi bkmp >/dev/null 2>&1
$F load -i $B/mp/s.tar >/dev/null 2>&1
check "save/load keeps default platform" "$(uname -m)" "$($F run --rm bkmp cat /arch 2>&1)"
check "save/load keeps other platform" "$OTHER_M" "$($F run --rm --platform $OTHER bkmp cat /arch 2>&1)"
$D build -o type=docker,dest=$B/mp/d.tar -t bkdocker $B/mp >/dev/null 2>&1
$F rmi bkdocker >/dev/null 2>&1
check "docker export loads" "Loaded image: bkdocker:latest" "$($F load -i $B/mp/d.tar 2>&1)"
$F run -d --name bkreg -p 15000:5000 registry:2 >/dev/null 2>&1
for i in $(seq 1 50); do curl -s http://127.0.0.1:15000/v2/ >/dev/null && break; sleep 0.2; done
$D build --platform linux/amd64,linux/arm64 -t localhost:15000/bk/mp:v1 --push $B/mp >/dev/null 2>&1
check "pushed digest matches local id" "$($F image inspect -f '{{.Id}}' localhost:15000/bk/mp:v1)" "$(curl -sI -H 'Accept: application/vnd.docker.distribution.manifest.list.v2+json' -H 'Accept: application/vnd.oci.image.index.v1+json' http://127.0.0.1:15000/v2/bk/mp/manifests/v1 | tr -d '\r' | grep -i docker-content-digest)"
check "multi-platform push index" "application/vnd.oci.image.index.v1+json" "$(curl -s -H 'Accept: application/vnd.docker.distribution.manifest.list.v2+json' -H 'Accept: application/vnd.oci.image.index.v1+json' -o /dev/null -w '%{content_type}' http://127.0.0.1:15000/v2/bk/mp/manifests/v1)"
$F rmi localhost:15000/bk/mp:v1 >/dev/null 2>&1
check "pull other platform from pushed index" "$OTHER_M" "$($F run --rm --platform $OTHER localhost:15000/bk/mp:v1 cat /arch 2>&1)"
$F rm -f bkreg >/dev/null 2>&1

check "buildx du" "Reclaimable" "$($D buildx du 2>&1)"
check "builder prune" "Total" "$($D builder prune -af 2>&1)"

$F rmi -f bk1 bk2 bk3 bk4 bk5 bkcompose bkmp bkdocker localhost:15000/bk/mp:v1 >/dev/null 2>&1
rm -rf $B
kill $API
echo "passed=$pass failed=$fail"
[ $fail -eq 0 ] || { printf '%s\n' "${failed[@]}"; exit 1; }
