#!/bin/sh
CLI=${1:-fast-docker}
N=${N:-20}

now_ms() { echo $(( $(date +%s%N) / 1000000 )); }

rss_kb() {
  total=0
  for p in "$@"; do
    v=$(awk '/^Pss:/ {print $2}' /proc/$p/smaps_rollup 2>/dev/null)
    total=$((total + ${v:-0}))
  done
  echo $total
}

$CLI pull -q alpine >/dev/null 2>&1
$CLI rm -f $($CLI ps -aq) >/dev/null 2>&1
$CLI run --rm alpine true

t0=$(now_ms)
i=0; while [ $i -lt $N ]; do $CLI run --rm alpine true; i=$((i+1)); done
t1=$(now_ms)
echo "run_rm_true_avg_ms $(( (t1 - t0) / N ))"

t0=$(now_ms)
i=0; while [ $i -lt $N ]; do $CLI run -d --name b$i alpine sleep 600 >/dev/null; i=$((i+1)); done
t1=$(now_ms)
echo "run_detached_avg_ms $(( (t1 - t0) / N ))"

t0=$(now_ms)
i=0; while [ $i -lt $N ]; do $CLI exec b0 true; i=$((i+1)); done
t1=$(now_ms)
echo "exec_avg_ms $(( (t1 - t0) / N ))"

t0=$(now_ms)
i=0; while [ $i -lt $N ]; do $CLI ps >/dev/null; i=$((i+1)); done
t1=$(now_ms)
echo "ps_avg_ms $(( (t1 - t0) / N ))"

if [ "$CLI" = "docker" ]; then
  pids="$(pidof dockerd) $(pidof containerd) $(pidof containerd-shim-runc-v2)"
else
  pids="$(pgrep -f fast-docker-shim) $(pgrep -f 'fast-docker system service')"
fi
echo "engine_pss_kb_with_${N}_containers $(rss_kb $pids)"

t0=$(now_ms)
i=0; while [ $i -lt $N ]; do $CLI inspect b$i >/dev/null; i=$((i+1)); done
t1=$(now_ms)
echo "inspect_avg_ms $(( (t1 - t0) / N ))"

t0=$(now_ms)
i=0; while [ $i -lt $N ]; do $CLI logs b0 >/dev/null; i=$((i+1)); done
t1=$(now_ms)
echo "logs_avg_ms $(( (t1 - t0) / N ))"

t0=$(now_ms)
i=0; while [ $i -lt $N ]; do $CLI images >/dev/null; i=$((i+1)); done
t1=$(now_ms)
echo "images_avg_ms $(( (t1 - t0) / N ))"

t0=$(now_ms)
i=0; while [ $i -lt 10 ]; do $CLI stop -t 0 b$i >/dev/null; i=$((i+1)); done
t1=$(now_ms)
echo "stop_t0_avg_ms $(( (t1 - t0) / 10 ))"

t0=$(now_ms)
i=0; while [ $i -lt 10 ]; do $CLI create --name cs$i alpine true >/dev/null; $CLI start cs$i >/dev/null; i=$((i+1)); done
t1=$(now_ms)
echo "create_start_avg_ms $(( (t1 - t0) / 10 ))"

t0=$(now_ms)
$CLI rm -f $($CLI ps -aq) >/dev/null
t1=$(now_ms)
echo "rm_f_${N}_total_ms $((t1 - t0))"

if [ "$CLI" = "docker" ]; then
  pids="$(pidof dockerd) $(pidof containerd)"
  echo "engine_pss_kb_idle $(rss_kb $pids)"
else
  echo "engine_pss_kb_idle $(rss_kb $(pgrep -f 'fast-docker system service'))"
fi
