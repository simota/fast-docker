#!/bin/sh
CLI=${1:-fast-docker}
IMAGE=${IMAGE:-python:3.12-slim}

now_ms() { echo $(( $(date +%s%N) / 1000000 )); }
W=$(mktemp -d)

$CLI rmi -f $IMAGE >/dev/null 2>&1
t0=$(now_ms)
$CLI pull -q $IMAGE >/dev/null
t1=$(now_ms)
echo "pull_${IMAGE}_ms $((t1 - t0))"

t0=$(now_ms)
$CLI run --rm $IMAGE python3 -c 'print(1)' >/dev/null
t1=$(now_ms)
echo "first_run_after_pull_ms $((t1 - t0))"

printf 'FROM alpine\nRUN echo a > /a\nRUN echo b > /b\nRUN echo c > /c\nCOPY f /f\nRUN cat /f > /g\nCMD cat /g\n' > $W/Dockerfile
head -c 1048576 /dev/zero > $W/f
t0=$(now_ms)
$CLI build -q --no-cache -t benchbuild $W >/dev/null
t1=$(now_ms)
echo "build_5_steps_no_cache_ms $((t1 - t0))"

t0=$(now_ms)
$CLI build -q -t benchbuild $W >/dev/null
t1=$(now_ms)
echo "build_5_steps_cached_ms $((t1 - t0))"

t0=$(now_ms)
$CLI run --rm alpine sh -c 'yes 0123456789abcdef0123456789abcdef | head -n 2000000' | wc -c >/dev/null
t1=$(now_ms)
echo "stream_66MB_stdout_ms $((t1 - t0))"

$CLI run --name benchlog alpine sh -c 'yes 0123456789abcdef0123456789abcdef | head -n 500000' >/dev/null
t0=$(now_ms)
$CLI logs benchlog | wc -l >/dev/null
t1=$(now_ms)
echo "logs_500k_lines_ms $((t1 - t0))"
$CLI rm benchlog >/dev/null

$CLI run -d --name benchcp alpine sh -c 'head -c 209715200 /dev/urandom > /big && sleep 300' >/dev/null
while ! $CLI exec benchcp test -s /big 2>/dev/null || [ "$($CLI exec benchcp stat -c %s /big)" != 209715200 ]; do sleep 0.2; done
t0=$(now_ms)
$CLI cp benchcp:/big $W/big
t1=$(now_ms)
echo "cp_out_200MB_ms $((t1 - t0))"
t0=$(now_ms)
$CLI cp $W/big benchcp:/big2
t1=$(now_ms)
echo "cp_in_200MB_ms $((t1 - t0))"
$CLI rm -f benchcp >/dev/null

t0=$(now_ms)
$CLI save benchbuild > $W/img.tar
t1=$(now_ms)
echo "save_ms $((t1 - t0))"
$CLI rmi benchbuild >/dev/null
t0=$(now_ms)
$CLI load -q < $W/img.tar >/dev/null
t1=$(now_ms)
echo "load_ms $((t1 - t0))"
$CLI rmi benchbuild >/dev/null 2>&1

rm -rf $W
