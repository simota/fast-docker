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

$F rm -f $($F ps -aq) >/dev/null 2>&1

B=$(mktemp -d)
mkdir -p $B/app/sub $B/ignored
echo one > $B/app/one.txt
echo two > $B/app/sub/two.txt
echo secret > $B/ignored/s.txt
printf 'ignored\n*.log\n' > $B/.dockerignore
echo log > $B/x.log
tar -C $B/app -czf $B/arch.tgz one.txt
cat > $B/Dockerfile <<'DF'
ARG BASE=alpine
FROM ${BASE} AS builder
ARG MSG=default
RUN echo "built-$MSG" > /artifact
FROM alpine
LABEL org.test=yes
ENV GREETING="hello world" PATH=/opt/bin:$PATH
WORKDIR /work
COPY app/ ./app/
COPY . /ctx/
COPY --from=builder /artifact /artifact
ADD arch.tgz /extracted/
COPY --chown=nobody:nobody app/one.txt /owned.txt
RUN <<EOT
echo heredoc > /heredoc.txt
mkdir -p /opt/bin
EOT
RUN rm /etc/motd || true
EXPOSE 8080
USER nobody
CMD ["sh", "-c", "echo $GREETING"]
DF
check "build" "Successfully tagged e2eimg:latest" "$($F build -t e2eimg --build-arg MSG=arg $B 2>&1)"
check "build cmd" "hello world" "$($F run --rm e2eimg)"
check "build copy dir" "two" "$($F run --rm e2eimg cat /work/app/sub/two.txt)"
check "build from stage" "built-arg" "$($F run --rm e2eimg cat /artifact)"
check "build add tar" "one" "$($F run --rm e2eimg cat /extracted/one.txt)"
check "build chown" "nobody" "$($F run --rm e2eimg stat -c %U /owned.txt)"
check "build heredoc" "heredoc" "$($F run --rm e2eimg cat /heredoc.txt)"
check "build whiteout" "No such file" "$($F run --rm e2eimg cat /etc/motd 2>&1)"
check "build dockerignore dir" "No such file" "$($F run --rm e2eimg ls /ctx/ignored 2>&1)"
check "build dockerignore glob" "No such file" "$($F run --rm e2eimg ls /ctx/x.log 2>&1)"
check "build context copy" "one.txt" "$($F run --rm e2eimg ls /ctx/app)"
check "build user" "nobody" "$($F run --rm e2eimg whoami)"
check "build workdir" "/work" "$($F run --rm e2eimg pwd)"
check "build label" "yes" "$($F inspect -f '{{index .Config.Labels "org.test"}}' e2eimg)"
check "build path env" "/opt/bin:" "$($F run --rm e2eimg sh -c 'echo $PATH')"
check "build exposed" "8080/tcp" "$($F inspect -f '{{json .Config.ExposedPorts}}' e2eimg)"
check "build cache" "Using cache" "$($F build -t e2eimg --build-arg MSG=arg $B 2>&1)"
check "build fail code" "returned a non-zero code: 3" "$(printf 'FROM alpine\nRUN exit 3\n' | $F build - 2>&1)"
check "history" "CMD" "$($F history e2eimg)"

echo s3cr3t > $B/tok
cat > $B/Dockerfile.bk <<'DF'
# syntax=docker/dockerfile:1
FROM alpine AS src
RUN echo from-src > /f
FROM --platform=$BUILDPLATFORM alpine AS base
ARG TARGETARCH
ARG CID
RUN echo "arch=$TARGETARCH" > /arch
RUN --mount=type=cache,target=/cache,id=$CID sh -c 'echo x >> /cache/count; wc -l < /cache/count > /cachecount'
RUN --mount=type=bind,source=app/one.txt,target=/mnt/one.txt cat /mnt/one.txt > /bound
RUN --mount=type=secret,id=tok cat /run/secrets/tok > /secretcopy
RUN --mount=type=tmpfs,target=/scratch sh -c 'touch /scratch/x; grep -c " /scratch " /proc/mounts > /tmpfscount'
RUN --mount=type=bind,from=src,source=/f,target=/stagef cat /stagef > /fromstage
RUN test ! -e /run/secrets/tok && test ! -e /mnt/one.txt && test ! -e /cache && echo clean > /clean
DF
CID=e2e-$RANDOM-$$
$F build -q --no-cache --build-arg CID=$CID --secret id=tok,src=$B/tok -f $B/Dockerfile.bk -t bkimg $B >/dev/null 2>&1
$F build -q --no-cache --build-arg CID=$CID --secret id=tok,src=$B/tok -f $B/Dockerfile.bk -t bkimg $B >/tmp/bk.log 2>&1
check "bk build" "sha256:" "$(cat /tmp/bk.log)"
check "bk platform arg" "arch=$(uname -m | sed 's/aarch64/arm64/;s/x86_64/amd64/')" "$($F run --rm bkimg cat /arch)"
check "bk cache mount persists" "2" "$($F run --rm bkimg cat /cachecount)"
check "bk bind mount" "one" "$($F run --rm bkimg cat /bound)"
check "bk secret mount" "s3cr3t" "$($F run --rm bkimg cat /secretcopy)"
check "bk tmpfs mount" "1" "$($F run --rm bkimg cat /tmpfscount)"
check "bk bind from stage" "from-src" "$($F run --rm bkimg cat /fromstage)"
check "bk mounts not in layer" "clean" "$($F run --rm bkimg cat /clean)"
check "bk missing required secret" "secret" "$(printf 'FROM alpine\nRUN --mount=type=secret,id=nope,required=true true\n' | $F build - 2>&1)"

$F run -d --name cpc alpine sleep 1000 >/dev/null
echo hostfile > $B/hf
$F cp $B/hf cpc:/tmp/hf
check "cp in" "hostfile" "$($F exec cpc cat /tmp/hf)"
$F exec cpc sh -c 'echo fromctr > /tmp/out'
$F cp cpc:/tmp/out $B/out
check "cp out" "fromctr" "$(cat $B/out)"
$F exec cpc rm /etc/motd
check "diff" "D /etc/motd" "$($F diff cpc)"
check "diff add" "A /tmp/out" "$($F diff cpc)"
$F commit cpc committed:v1 >/dev/null
check "commit" "fromctr" "$($F run --rm committed:v1 cat /tmp/out)"
check "commit whiteout" "No such file" "$($F run --rm committed:v1 cat /etc/motd 2>&1)"
$F stop -t 0 cpc >/dev/null
$F cp $B/hf cpc:/stopped.txt
check "cp stopped" "/stopped.txt" "$($F diff cpc)"
$F export cpc -o $B/exp.tar
check "export" "tmp/out" "$(tar -tf $B/exp.tar)"
$F import $B/exp.tar imported:v1 >/dev/null
check "import" "fromctr" "$($F run --rm imported:v1 cat /tmp/out)"
$F rm cpc >/dev/null

$F save -o $B/save.tar e2eimg committed:v1
check "save" "manifest.json" "$(tar -tf $B/save.tar)"
$F rmi -f e2eimg committed:v1 >/dev/null
check "load" "Loaded image: e2eimg:latest" "$($F load -i $B/save.tar)"
check "loaded runs" "hello world" "$($F run --rm e2eimg)"
FR=$($F info --format '{{.DockerRootDir}}')/fresh-root-$$
check "load into empty store" "Loaded image: e2eimg:latest" "$(FAST_DOCKER_ROOT=$FR $F load -i $B/save.tar 2>&1)"
check "fresh store runs loaded image" "hello world" "$(FAST_DOCKER_ROOT=$FR $F run --rm e2eimg 2>&1)"
check "fresh store diff_ids" "$($F inspect -f '{{.RootFS.Layers}}' e2eimg)" "$(FAST_DOCKER_ROOT=$FR $F inspect -f '{{.RootFS.Layers}}' e2eimg)"
rm -rf "$FR"

$F run -d --name reg -p 5000:5000 registry:2 >/dev/null 2>&1
sleep 1
$F tag e2eimg localhost:5000/e2e/img:v1
check "push" "digest: sha256:" "$($F push localhost:5000/e2e/img:v1 2>&1)"
$F rmi localhost:5000/e2e/img:v1 >/dev/null
check "pull from local registry" "Downloaded newer image" "$($F pull localhost:5000/e2e/img:v1 2>&1)"
check "pulled runs" "hello world" "$($F run --rm localhost:5000/e2e/img:v1)"
$F rm -f reg >/dev/null

N=$(mktemp -d)
mkdir -p $N/ctx $N/extra
echo cli-named > $N/extra/x.txt
printf 'ARG V=1\n# app is the final stage\nFROM alpine as App\nCOPY --from=extra x.txt /x.txt\nCMD cat /x.txt\n' > $N/ctx/Dockerfile
$F build -q -t cliname --build-context extra=$N/extra $N/ctx >/dev/null
check "cli build-context" "cli-named" "$($F run --rm cliname cat /x.txt 2>&1)"
out=$($F build --check $N/ctx 2>&1)
check "cli check exit code" "1" "$?"
check "cli check output" "WARNING: FromAsCasing - https://docs.docker.com/go/dockerfile/rule/from-as-casing/" "$out"
check "cli call targets" "App (default) is the final stage" "$($F build --call targets $N/ctx 2>&1)"
check "cli call outline" "TARGET: App" "$($F build --call outline $N/ctx 2>&1)"
$F rmi cliname >/dev/null
P=$(mktemp -d)
mkdir -p $P/a/b $P/src
echo deep > $P/a/b/f; echo keep > $P/src/keep.txt; echo drop > $P/src/drop.log
printf 'FROM alpine\nCOPY --parents a/b/f /p/\nCOPY --exclude=*.log src/ /src/\nRUN grep -c myhost /etc/hosts > /hosts\nCMD cat /p/a/b/f /hosts; ls /src\n' > $P/Dockerfile
$F build -q --add-host myhost:10.1.2.3 -t bparents $P >/dev/null
out=$($F run --rm bparents 2>&1)
check "build copy parents keeps the source path" "deep" "$out"
check "build add-host reaches RUN" "1" "$(echo "$out" | sed -n 2p)"
check "build copy exclude drops matching files" "[keep.txt ]" "[$(echo "$out" | sed -n '3,$p' | tr '\n' ' ')]"
printf 'NOTACMD x\nFROM alpine\n' > $P/Dockerfile
check "build unknown instruction error" "dockerfile parse error on line 1: unknown instruction: NOTACMD" "$($F build -q $P 2>&1)"
$F rmi bparents >/dev/null
rm -rf $P
W=$(mktemp -d)
mkdir -p $W/src/sub $W/src/empty
echo top > $W/src/a.txt; echo nested > $W/src/sub/b.txt
copied_to_workdir() {
  printf 'FROM alpine AS from\nCOPY src/ /dir/\nFROM alpine\nWORKDIR /build\n%s\n' "$1" > $W/Dockerfile
  $F build -q -t bworkdir $W 2>&1 >/dev/null && $F run --rm bworkdir sh -c "cd /build/$2 && find . | sort | tr '\n' ' ' && cat a.txt sub/b.txt | tr '\n' ' '" 2>&1
  $F rmi bworkdir >/dev/null 2>&1
}
tree="[. ./a.txt ./empty ./sub ./sub/b.txt top nested ]"
for step in 'COPY src/ ./' 'COPY src/ .' 'COPY --from=from /dir/ ./' 'COPY --from=from /dir/ .' 'ADD src/ ./' 'COPY --chown=nobody --chmod=755 src/ ./'; do
  check "build into a new workdir: $step" "$tree" "[$(copied_to_workdir "$step")]"
done
check "build into a new workdir: COPY . ." "$tree" "[$(copied_to_workdir 'COPY . .' src)]"
check "build into a new workdir: COPY --parents" "$tree" "[$(copied_to_workdir 'COPY --parents src/ ./' src)]"
printf 'FROM alpine\nWORKDIR /build\nCOPY src/a.txt out/.\nCMD cat /build/out/a.txt\n' > $W/Dockerfile
check "build copy file to dir/." "[top]" "[$($F build -q -t bworkdir $W 2>&1 >/dev/null && $F run --rm bworkdir 2>&1)]"
$F rmi bworkdir >/dev/null 2>&1
rm -rf $W
rm -rf $N $B

echo "passed=$pass failed=$fail"
[ $fail -eq 0 ] || { printf '%s\n' "${failed[@]}"; exit 1; }
