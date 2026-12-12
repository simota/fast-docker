#!/usr/bin/env python3
import json
import os
import re
import subprocess
import sys
import tempfile

REF = os.environ.get("REF_COMPOSE", "docker-cli compose")
NEW = os.environ.get("NEW_COMPOSE", os.path.abspath("target/release/fast-docker") + " compose")
DOCKER = os.environ.get("DOCKER", "docker-cli")

FILES = {
    "basic": """services:
  web:
    image: alpine
    command: sh -c "echo hello-web; sleep 60"
    ports: ["18080:80"]
    environment:
      A: b
      C: ${GREETING:-dflt}
    labels: [team=x]
  db:
    image: alpine
    command: sh -c "echo hello-db; sleep 60"
    expose: ["5432"]
""",
    "deps": """services:
  db:
    image: alpine
    command: sh -c "sleep 1; touch /ready; sleep 60"
    healthcheck:
      test: ["CMD", "test", "-f", "/ready"]
      interval: 1s
      retries: 20
  init:
    image: alpine
    command: echo init-done
  web:
    image: alpine
    command: sleep 60
    depends_on:
      db:
        condition: service_healthy
      init:
        condition: service_completed_successfully
""",
    "storage": """services:
  w:
    image: alpine
    command: sh -c "echo data > /v/f; cat /b/x; sleep 60"
    volumes:
      - vol:/v
      - ./bdir:/b:ro
      - type: tmpfs
        target: /t
    networks:
      front:
        aliases: [w-alias]
      back: {}
volumes:
  vol:
    labels: {k: v}
networks:
  front: {}
  back:
    internal: true
""",
    "oneshot": """services:
  a:
    image: alpine
    command: sh -c "echo from-a; exit 3"
  b:
    image: alpine
    command: sh -c "sleep 0.5; echo from-b"
""",
    "build": """services:
  app:
    build:
      context: ./ctx
      args: [MSG=built]
    command: cat /msg
""",
    "profiles": """services:
  a:
    image: alpine
    command: sleep 60
  b:
    image: alpine
    command: sleep 60
    profiles: [extra]
""",
    "secrets": """services:
  a:
    image: alpine
    command: sleep 60
    secrets: [s]
  b:
    image: alpine
    command: sleep 60
    secrets:
      - source: s
        target: rel
        uid: "12"
        gid: "34"
        mode: 0440
      - source: s
        target: /etc/abs/x
        mode: 0400
secrets:
  s:
    environment: SECRET_VALUE
""",
    "secret_owner": """services:
  plain:
    image: alpine
    command: sleep 60
    user: "1000:1000"
    secrets: [s]
  unresolved:
    image: alpine
    command: sleep 60
    user: "1000:1000"
    secrets:
      - source: s
        uid: "12"
  named:
    image: alpine
    command: sleep 60
    user: guest
    secrets:
      - source: s
        uid: "12"
        gid: "34"
  locked:
    image: alpine
    command: sleep 60
    read_only: true
    secrets: [s]
secrets:
  s:
    environment: SECRET_VALUE
""",
    "hooks": """services:
  a:
    image: alpine
    command: sleep 60
    volumes:
      - data:/v
    post_start:
      - command: sh -c 'echo "$$X $$(id -u) $$(pwd)" > /tmp/who'
        user: "7"
        working_dir: /etc
        environment:
          X: y
      - command: ["sh", "-c", "echo post >> /v/post"]
    pre_stop:
      - command: sh -c 'echo discarded; echo pre >> /v/pre'
volumes:
  data: {}
""",
    "hook_output": """services:
  a:
    image: alpine
    command: sh -c "sleep 2; echo main"
    post_start:
      - command: sh -c "echo post-err >&2; sleep 0.5; echo post-out; printf tail"
    pre_stop:
      - command: echo pre-out
  b:
    image: alpine
    command: sh -c "sleep 3; echo bee"
""",
    "hook_fail": """services:
  a:
    image: alpine
    command: sleep 60
    post_start:
      - command: sh -c "exit 3"
  b:
    image: alpine
    command: sleep 60
    depends_on: [a]
""",
    "stop_fail": """services:
  a:
    image: alpine
    command: sleep 60
    pre_stop:
      - command: sh -c "exit 4"
""",
    "gpus": """services:
  a:
    image: alpine
    command: sleep 60
    gpus:
      - driver: nvidia
        count: 2
  b:
    image: alpine
    command: sleep 60
    gpus:
      - {}
  c:
    image: alpine
    command: sleep 60
    gpus:
      - device_ids: ["0", "1"]
        capabilities: [compute, utility]
        options:
          k: v
          n: 1
      - count: all
        options: ["a=b", "c"]
  d:
    image: alpine
    command: sleep 60
    deploy:
      resources:
        reservations:
          devices:
            - capabilities: [gpu]
            - driver: nvidia
              count: "3"
              capabilities: [tpu, x]
            - device_ids: [z]
              capabilities: [gpu]
              options:
                o: p
    gpus:
      - driver: cdi
        device_ids: [vendor/class=1]
""",
}

CASES = [
    ("up -d", "basic", "$C up -d; $C ps -a --format '{{.Name}} {{.Service}} {{.State}} {{.Image}} {{.Ports}}'"),
    ("ps table", "basic", "$C up -d >/dev/null 2>&1; $C ps"),
    ("ps json", "basic", "$C up -d >/dev/null 2>&1; $C ps --format json"),
    ("ps services and quiet", "basic", "$C up -d >/dev/null 2>&1; $C ps --services; $C ps -q | wc -l"),
    ("logs", "basic", "$C up -d >/dev/null 2>&1; sleep 1; $C logs | sort; $C logs web; $C logs --no-log-prefix db; $C logs --tail 1 web"),
    ("inspect", "basic", "GREETING=hi $C up -d >/dev/null 2>&1; INSPECT"),
    ("up again is idempotent", "basic", "$C up -d >/dev/null 2>&1; $C up -d"),
    ("recreate on change", "basic", "$C up -d >/dev/null 2>&1; GREETING=changed $C up -d"),
    ("force recreate", "basic", "$C up -d >/dev/null 2>&1; $C up -d --force-recreate db"),
    ("stop start restart", "basic", "$C up -d >/dev/null 2>&1; $C stop -t 0; $C ps -a --format '{{.Name}} {{.State}}'; $C start; $C restart -t 0; $C ps --format '{{.Name}} {{.State}}'"),
    ("kill pause unpause", "basic", "$C up -d >/dev/null 2>&1; $C pause web; $C ps --format '{{.Name}} {{.State}}'; $C unpause web; $C kill db; $C ps -a --format '{{.Name}} {{.State}}'"),
    ("rm", "basic", "$C up -d >/dev/null 2>&1; $C stop -t 0 db >/dev/null 2>&1; $C rm -f; $C ps -a --format '{{.Name}}'"),
    ("down", "basic", "$C up -d >/dev/null 2>&1; $C down -t 0; $C ps -a -q | wc -l"),
    ("scale", "basic", "$C up -d --scale web=1 --scale db=3 >/dev/null 2>&1; $C ps --format '{{.Name}}'; $C up -d --scale db=1; $C ps --format '{{.Name}}'"),
    ("exec", "basic", "$C up -d >/dev/null 2>&1; $C exec -T web sh -c 'echo $A; hostname | wc -c'; $C exec -T web sh -c 'exit 4'; echo rc=$?"),
    ("run", "basic", "$C up -d >/dev/null 2>&1; $C run --rm -T db echo one-off; echo rc=$?; $C run --rm -T -e A=z web sh -c 'echo $A'; $C ps -a --format '{{.Name}}' | grep -c run"),
    ("port top images", "basic", "$C up -d >/dev/null 2>&1; $C port web 80; $C top web | head -2 | cut -c1-20; $C images"),
    ("ls", "basic", "$C up -d >/dev/null 2>&1; $C ls; $C ls --format json"),
    ("config", "basic", "$C config --services | sort; $C config --images; $C config --volumes; GREETING=hi $C config --format json | python3 -c 'import json,sys; d=json.load(sys.stdin); print(d[\"name\"], sorted(d[\"services\"]), json.dumps(d[\"services\"][\"web\"][\"environment\"], sort_keys=True), json.dumps(d[\"services\"][\"web\"][\"ports\"], sort_keys=True))'"),
    ("depends conditions", "deps", "$C up -d; $C ps -a --format '{{.Service}} {{.State}}'"),
    ("wait", "deps", "$C up -d --wait; echo rc=$?"),
    ("storage", "storage", "mkdir -p bdir && echo bound > bdir/x; $C up -d >/dev/null 2>&1; sleep 1; $C logs --no-log-prefix; INSPECT; $C down -v -t 0; " + "$D volume ls -q | grep -c storage_vol"),
    ("attached up", "oneshot", "$C up 2>/dev/null | sort; echo rc=$?"),
    ("abort on exit", "oneshot", "$C up --abort-on-container-exit >/dev/null 2>&1; echo rc=$?"),
    ("exit code from", "oneshot", "$C up --exit-code-from a >/dev/null 2>&1; echo rc=$?"),
    ("build", "build", "mkdir -p ctx && printf 'FROM alpine\\nARG MSG\\nRUN echo $MSG > /msg\\n' > ctx/Dockerfile; $C build -q; $C up 2>/dev/null | grep -o built; $C down --rmi local -t 0 >/dev/null 2>&1; $D image ls -q build-app | wc -l"),
    ("profiles", "profiles", "$C up -d >/dev/null 2>&1; $C ps --format '{{.Service}}'; $C --profile extra up -d >/dev/null 2>&1; $C ps --format '{{.Service}}'; $C --profile extra down -t 0 >/dev/null 2>&1"),
    ("cp", "basic", "$C up -d >/dev/null 2>&1; echo hi > f.txt; $C cp f.txt web:/tmp/ 2>/dev/null; $C exec -T web cat /tmp/f.txt; $C cp web:/tmp/f.txt back.txt 2>/dev/null; cat back.txt; $C cp web:/a db:/b; echo rc=$?; $C cp a b; echo rc=$?"),
    ("cp to replicas", "basic", "$C up -d --scale db=2 >/dev/null 2>&1; echo r > r.txt; $C cp r.txt db:/tmp/ 2>/dev/null; $C exec -T --index 2 db cat /tmp/r.txt; $C exec -T --index 2 db sh -c 'echo two > /tmp/w'; $C cp --index 2 db:/tmp/w w 2>/dev/null; cat w"),
    ("scale command", "basic", "$C up -d >/dev/null 2>&1; $C scale db=3 >/dev/null 2>&1; $C ps --format '{{.Name}}'; $C scale db=1 >/dev/null 2>&1; $C ps --format '{{.Name}}'; $C scale db; echo rc=$?"),
    ("events", "basic", "$C up -d >/dev/null 2>&1; $C stop -t 0 db >/dev/null 2>&1; sleep 1; $C events --json --since 1m --until 0s db | python3 -c 'import json,sys; print(sorted({(e[\"service\"], e[\"action\"]) for e in map(json.loads, sys.stdin)}))'"),
    ("stats", "basic", "$C up -d >/dev/null 2>&1; $C stats --no-stream --format '{{.Name}}' | sort; $C stats --no-stream --format '{{.Name}}' web"),
    ("export", "basic", "$C up -d >/dev/null 2>&1; $C export -o w.tar web; tar -tf w.tar | grep -c '^etc/hosts$'; $C export --index 3 web; echo rc=$?"),
    ("volumes", "storage", "mkdir -p bdir && echo bound > bdir/x; $C up -d >/dev/null 2>&1; $C volumes | tr -s ' '; $C volumes -q w; $C volumes --format '{{.Name}} {{.Driver}} {{.Scope}} {{.Mountpoint}} {{.Size}} {{.Links}}'; $C volumes --format json | python3 -c 'import json,sys; print([sorted(json.loads(l)) for l in sys.stdin])'; $C volumes nosuch; echo rc=$?"),
    ("commit", "basic", "$C up -d >/dev/null 2>&1; $C exec -T web sh -c 'echo changed > /c'; $C commit -a me -m msg -c 'ENV X=1' -c 'LABEL l=v' web cdiff-snap:1 >/dev/null 2>&1; echo rc=$?; $D run --rm cdiff-snap:1 sh -c 'cat /c; echo $X $A'; $D image inspect -f '{{.Author}} {{.Comment}} {{index .Config.Labels \"l\"}} {{index .Config.Labels \"com.docker.compose.service\"}}' cdiff-snap:1; $D inspect -f '{{.State.Paused}}' basic-web-1; $C commit --index 3 web cdiff-x; echo rc=$?; $C commit -c 'BOGUS x' web cdiff-x; echo rc=$?; $D rmi cdiff-snap:1 >/dev/null"),
    ("environment secrets", "secrets", "export SECRET_VALUE=hunter2; $C up -d >/dev/null 2>&1; $C exec -T a sh -c 'stat -c \"%a %u:%g %s %n\" /run/secrets/s; cat /run/secrets/s; echo'; $C exec -T -u 0 b sh -c 'stat -c \"%a %u:%g %n\" /run/secrets/rel /etc/abs/x; cat /run/secrets/rel /etc/abs/x; echo'; $C run --rm -T a cat /run/secrets/s; echo; INSPECT; SECRET_VALUE=next $C up -d --force-recreate a >/dev/null 2>&1; $C exec -T a cat /run/secrets/s; echo"),
    ("secret owner for the container user", "secret_owner", "export SECRET_VALUE=hunter2; for s in plain named; do $C up -d $s >/dev/null 2>&1; echo $s rc=$?; $C exec -T -u 0 $s stat -c '%a %u:%g' /run/secrets/s; done; $C up -d unresolved 2>&1; echo rc=$?"),
    ("secret into a read-only rootfs", "secret_owner", "export SECRET_VALUE=hunter2; $C up -d locked 2>&1; echo rc=$?; $C ps -a --format '{{.Service}} {{.State}}'"),
    ("environment secret unset", "secrets", "unset SECRET_VALUE; $C up -d a 2>&1; echo rc=$?; $C ps -a --format '{{.Name}} {{.State}}'"),
    ("hooks", "hooks", "count() { $D run --rm -v hooks_data:/v alpine sh -c 'wc -l < /v/post; cat /v/pre 2>/dev/null | wc -l'; }; $C up -d >/dev/null 2>&1; $C exec -T a cat /tmp/who; count; $C restart -t 0 >/dev/null 2>&1; count; $C stop -t 0; count; $C start; count; $C up -d --force-recreate >/dev/null 2>&1; count; $C up -d --scale a=2 >/dev/null 2>&1; $C up -d --scale a=1 >/dev/null 2>&1; count; $C rm -s -f >/dev/null 2>&1; count; $C up -d >/dev/null 2>&1; $C down -t 0; count"),
    ("hook output", "hook_output", "$C up 2>/dev/null | sort; echo rc=$?"),
    ("post_start failure", "hook_fail", "$C up -d 2>&1; echo rc=$?; $C ps -a --format '{{.Service}} {{.State}}'"),
    ("pre_stop failure", "stop_fail", "$C up -d >/dev/null 2>&1; $C stop -t 0; echo rc=$?; $C down -t 0; echo rc=$?; $C ps -a --format '{{.Service}} {{.State}}'; printf 'services:\\n  a: {image: alpine, command: sleep 60}\\n' > compose.yml"),
    ("pre_stop on a stopped container", "stop_fail", "$C up -d >/dev/null 2>&1; $C kill >/dev/null 2>&1; $C stop -t 0; echo rc=$?; $C down -t 0; echo rc=$?; printf 'services:\\n  a: {image: alpine, command: sleep 60}\\n' > compose.yml"),
    ("gpus", "gpus", "$C create >/dev/null 2>&1; for s in a b c d; do $D inspect -f '{{json .HostConfig.DeviceRequests}}' gpus-$s-1; done; $C start a; echo rc=$?"),
    ("no such service", "basic", "$C logs nosuch; echo rc=$?"),
    ("no config file", None, "$C ps; echo rc=$?"),
    ("version", None, "$C version; $C version --short"),
]

INSPECT_FMT = (
    "{{.Name}}|{{json .Config.Labels}}|{{json .Config.Env}}|{{json .Config.Cmd}}|{{.Config.Image}}|{{json .Config.ExposedPorts}}"
    "|{{.HostConfig.NetworkMode}}|{{json .HostConfig.PortBindings}}|{{json .HostConfig.RestartPolicy}}"
    "|{{range $k, $v := .NetworkSettings.Networks}}{{$k}}={{json $v.Aliases}};{{end}}"
    "|{{range .Mounts}}{{.Type}}:{{.Name}}:{{.Destination}}:{{.RW}};{{end}}"
)


def normalize(text, project):
    text = re.sub(r"/tmp/cdiff-[A-Za-z0-9_]+", "<tmp>", text)
    text = re.sub(r'"Labels":"([^"]*)"', lambda m: '"Labels":"' + ",".join(sorted(m.group(1).split(","))) + '"', text)
    text = re.sub(r'\|(\[[^\]|]*\])\|', lambda m: "|" + json.dumps(sorted(json.loads(m.group(1))), separators=(",", ":")) + "|" if m.group(1).startswith('["') and "=" in m.group(1) else m.group(0), text)
    text = re.sub(r"\b[0-9a-f]{64}\b", "<id>", text)
    text = re.sub(r"\b[0-9a-f]{12}\b", "<sid>", text)
    text = re.sub(r"sha256:<id>", "<digest>", text)
    text = re.sub(r"\d{4}-\d\d-\d\d \d\d:\d\d:\d\d [+-]\d{4} \w+", "<time>", text)
    text = re.sub(r"(Less than a second|About a minute|\d+ seconds?|About an hour|\d+ minutes?) ago", "<ago>", text)
    text = re.sub(r"Up (Less than a second|\d+ seconds?|About a minute)", "Up <dur>", text)
    text = re.sub(r"\d+(\.\d+)?(B|kB|MB|GB)\b", "<size>", text)
    text = re.sub(r"run-[0-9a-f]+", "run-<slug>", text)
    text = re.sub(r'"com.docker.compose.config-hash":"[^"]*",?', "", text)
    text = re.sub(r"com.docker.compose.config-hash=[0-9a-f]+,?", "", text)
    text = re.sub(r'"com.docker.compose.slug":"[^"]*",?', "", text)
    lines = [re.sub(r"^(\S+) +\| ", r"\1 | ", l) for l in text.splitlines()]
    lines = [re.sub(r"\|((?:[a-z]+:[^;|]*:[^;|]*:(?:true|false);)+)$", lambda m: "|" + "".join(sorted(x + ";" for x in m.group(1).split(";") if x)), l) for l in lines]
    progress = sorted(l for l in lines if re.match(r"^ (Container|Network|Volume|Image|Service) |^ \S+ (Pulling|Pulled)", l))
    rest = [l for l in lines if l not in progress]
    return "\n".join(rest + ["--- progress"] + progress)


def run_case(cmd, filekey, compose):
    with tempfile.TemporaryDirectory(prefix="cdiff-") as base:
        project = filekey or "none"
        d = os.path.join(base, project)
        os.makedirs(d)
        if filekey:
            with open(os.path.join(d, "compose.yml"), "w") as f:
                f.write(FILES[filekey])
        inspect = f"for i in $($C ps -a -q); do {DOCKER} inspect -f '{INSPECT_FMT}' $i; done | sort"
        script = cmd.replace("INSPECT", inspect).replace("$C", compose).replace("$D", DOCKER)
        out = subprocess.run(["bash", "-c", script], cwd=d, capture_output=True, text=True, timeout=300)
        if filekey:
            subprocess.run(["bash", "-c", f"{compose} down -v -t 0 --remove-orphans --rmi local"], cwd=d, capture_output=True, timeout=300)
        return normalize(out.stdout + out.stderr, project)


def main():
    only = sys.argv[1:]
    bad = 0
    total = 0
    for name, filekey, cmd in CASES:
        if only and name not in only:
            continue
        total += 1
        a = run_case(cmd, filekey, REF)
        b = run_case(cmd, filekey, NEW)
        if a != b:
            bad += 1
            print(f"=== MISMATCH: {name}")
            import difflib
            for l in difflib.unified_diff(a.splitlines(), b.splitlines(), "docker compose", "fast-docker compose", lineterm=""):
                print(l)
    print(f"cases={total} mismatched={bad}")
    sys.exit(1 if bad else 0)


if __name__ == "__main__":
    main()
