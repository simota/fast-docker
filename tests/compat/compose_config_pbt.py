#!/usr/bin/env python3
import argparse
import copy
import difflib
import glob
import hashlib
import json
import os
import posixpath
import random
import re
import shlex
import shutil
import subprocess
import sys
from collections import Counter, defaultdict

REF = os.environ.get("REF_COMPOSE", "docker-cli compose")
NEW = os.environ.get("NEW_COMPOSE", "/src/target/release/fast-docker compose")
CASES_DIR = os.path.join(os.path.dirname(os.path.abspath(__file__)), "compose_config_cases")
WORK = "/tmp/compose-config-pbt/proj"
HOME = "/tmp/compose-config-pbt/home"
FAMILIES = ["base", "override", "extends", "include", "step3", "schema"]
KINDS = ["error", "exit", "json", "yaml"]


class Tag:
    def __init__(self, tag, value):
        self.tag = tag
        self.value = value


class Yaml:
    def __init__(self, data):
        self.data = data


class Project:
    def __init__(self, files=None, args=None, env=None):
        self.files = files if files is not None else {}
        self.args = args if args is not None else []
        self.env = env if env is not None else {}
        self.dotenv = {}
        self.tags = set()
        self.nvars = 0
        self.defs = {}

    def clone(self):
        return Project(dict(self.files), list(self.args), dict(self.env))


PLAIN = re.compile(r"[A-Za-z_/][A-Za-z0-9_./-]*")
YAML_WORDS = {"y", "n", "yes", "no", "on", "off", "true", "false", "null", "~"}


def scalar(v):
    if v is None:
        return "null"
    if v is True:
        return "true"
    if v is False:
        return "false"
    if isinstance(v, (int, float)):
        return repr(v)
    if PLAIN.fullmatch(v) and v.lower() not in YAML_WORDS:
        return v
    return json.dumps(v)


def inline(v):
    if isinstance(v, Tag):
        inner = inline(v.value)
        return None if inner is None else f"{v.tag} {inner}"
    if isinstance(v, dict):
        return "{}" if not v else None
    if isinstance(v, list):
        return "[]" if not v else None
    return scalar(v)


def block(v, ind):
    pad = " " * ind
    out = []
    items = [(pad + scalar(str(k)) + ":", x) for k, x in v.items()] if isinstance(v, dict) else [(pad + "-", x) for x in v]
    for head, x in items:
        one = inline(x)
        if one is not None:
            out.append(f"{head} {one}")
            continue
        if isinstance(x, Tag):
            head += " " + x.tag
            x = x.value
        out.append(head)
        out += block(x, ind + 2)
    return out


def dump(v):
    one = inline(v)
    return (one if one is not None else "\n".join(block(v, 0))) + "\n"


def render(content):
    return dump(content.data) if isinstance(content, Yaml) else content


NAMED_TOP = {"services", "networks", "volumes", "secrets", "configs"}
USER_KEYED = {"environment", "labels", "sysctls", "extra_hosts", "annotations", "storage_opt", "driver_opts", "options", "args", "depends_on", "networks", "aux_addresses", "ulimits"}


def norm_path(parts):
    out = []
    for i, p in enumerate(parts):
        if isinstance(p, int):
            out.append("[]")
        elif (i == 1 and parts[0] in NAMED_TOP) or (i > 1 and isinstance(parts[i - 1], str) and parts[i - 1] in USER_KEYED and parts[0] in ("services", "networks", "volumes")):
            out.append(".*")
        else:
            out.append(("." if out else "") + str(p))
    return "".join(out)


def walk(v, parts, out):
    if isinstance(v, Tag):
        out.add(f"{norm_path(parts)} {v.tag}")
        walk(v.value, parts, out)
        return
    kind = {dict: "map", list: "list", str: "str", bool: "bool", int: "int", float: "float"}.get(type(v), "null")
    out.add(f"{norm_path(parts)}:{kind}")
    if isinstance(v, str) and "$" in v:
        out.add(f"{norm_path(parts)} $interp")
    if isinstance(v, dict):
        for k, x in v.items():
            walk(x, parts + [k], out)
    elif isinstance(v, list):
        for i, x in enumerate(v):
            walk(x, parts + [i], out)


def features(p):
    out = set(p.tags)
    for path, c in p.files.items():
        if isinstance(c, Yaml):
            walk(c.data, [], out)
        else:
            out.add("file:" + ("env" if path.endswith(".env") else posixpath.basename(path)))
    return out


DURATIONS = ["10s", "1m30s", "500ms", "2h", "1s"]
IMAGES = ["alpine", "alpine:3.19", "nginx:1.25", "redis:7", "busybox", "ghcr.io/acme/app:1.0"]
SVC_NAMES = ["web", "db", "cache", "worker", "api", "proxy"]
NET_NAMES = ["front", "back", "net1"]
VOL_NAMES = ["data", "logs", "vol1"]


class Ctx:
    def __init__(self, r, proj, base=""):
        self.r = r
        self.proj = proj
        self.base = base
        self.vols = set()
        self.nets = set()
        self.secrets = set()
        self.configs = set()
        self.targets = set()
        self.earlier = []
        self.cur = "svc"

    def add(self, rel, text):
        self.proj.files[posixpath.normpath(posixpath.join(self.base, rel))] = text

    def tag(self, t):
        self.proj.tags.add(t)

    def interp(self, val, literal_ok=False):
        r = self.r
        if r.random() > 0.2:
            return val
        p = self.proj
        n = f"V{p.nvars}"
        p.nvars += 1
        mode = r.randrange(7 if literal_ok else 6)
        if mode == 0:
            p.dotenv[n] = val
            self.tag("interp:dotenv")
            return "${" + n + "}"
        if mode == 1:
            p.env[n] = val
            self.tag("interp:osenv-bare")
            return "$" + n
        if mode == 2:
            self.tag("interp:unset-colon-default")
            return "${" + n + ":-" + val + "}"
        if mode == 3:
            self.tag("interp:unset-dash-default")
            return "${" + n + "-" + val + "}"
        if mode == 4:
            p.env[n] = val
            p.dotenv[n] = "shadowed"
            self.tag("interp:osenv-over-dotenv")
            return "${" + n + ":-zzz}"
        if mode == 5:
            p.dotenv[n] = ""
            self.tag("interp:empty-colon-default")
            return "${" + n + ":-" + val + "}"
        self.tag("interp:escaped")
        return "$$" + n + val

    def target(self, pool):
        free = [t for t in pool if t not in self.targets]
        t = self.r.choice(free) if free else f"/m{len(self.targets)}"
        self.targets.add(t)
        return t

    def need_vol(self):
        v = self.r.choice(VOL_NAMES)
        self.vols.add(v)
        return v

    def need_net(self):
        n = self.r.choice(NET_NAMES)
        self.nets.add(n)
        return n


def pick(r, pool, lo=1, hi=3):
    return r.sample(pool, r.randint(lo, min(hi, len(pool))))


def g_ports(r, c):
    out = []
    for _ in range(r.randint(1, 3)):
        tgt = r.choice([80, 443, 8080])
        k = r.randrange(7)
        if k == 0:
            out.append(str(tgt))
        elif k == 1:
            out.append(f"{c.interp(str(r.choice([18080, 18081])))}:{tgt}")
        elif k == 2:
            out.append(f"127.0.0.1:{r.choice([18082, 18083])}:{tgt}/{r.choice(['tcp', 'udp'])}")
        elif k == 3:
            out.append(f"{r.choice(['19000-19001', '19100-19101'])}:{r.choice(['80-81', '90-91'])}")
        elif k == 4:
            out.append(tgt)
        elif k == 5:
            out.append(f"[::1]:{r.choice([18084, 18085])}:{tgt}")
        else:
            d = {"target": tgt}
            if r.random() < 0.6:
                d["published"] = r.choice(["18090", 18091, "18092-18093"])
            if r.random() < 0.3:
                d["host_ip"] = r.choice(["0.0.0.0", "127.0.0.1"])
            if r.random() < 0.4:
                d["protocol"] = r.choice(["tcp", "udp"])
            if r.random() < 0.3:
                d["mode"] = r.choice(["host", "ingress"])
            if r.random() < 0.2:
                d["name"] = "http"
            if r.random() < 0.2:
                d["app_protocol"] = "http"
            out.append(d)
    return out


def g_volumes(r, c):
    out = []
    for _ in range(r.randint(1, 3)):
        tgt = c.target(["/data", "/cache", "/srv", "/b", "/opt/x"])
        k = r.randrange(8)
        if k == 0:
            out.append(f"{c.need_vol()}:{tgt}")
        elif k == 1:
            out.append(f"./{r.choice(['d1', 'd2'])}:{tgt}:{r.choice(['ro', 'rw', 'z'])}")
        elif k == 2:
            out.append(f"/abs/{r.choice(['p', 'q'])}:{tgt}")
        elif k == 3:
            out.append(tgt)
        elif k == 4:
            out.append(f"~/h:{tgt}")
        elif k == 5:
            d = {"type": "volume", "source": c.need_vol(), "target": tgt}
            if r.random() < 0.4:
                d["read_only"] = r.random() < 0.5
            if r.random() < 0.4:
                d["volume"] = {"nocopy": True} if r.random() < 0.5 else {"subpath": "sub"}
            out.append(d)
        elif k == 6:
            d = {"type": "bind", "source": f"./{r.choice(['d1', 'd3'])}", "target": tgt}
            if r.random() < 0.5:
                d["bind"] = {k2: v2 for k2, v2 in [("create_host_path", r.random() < 0.5), ("propagation", "rprivate")] if r.random() < 0.6}
            out.append(d)
        else:
            d = {"type": "tmpfs", "target": tgt}
            if r.random() < 0.5:
                d["tmpfs"] = {"size": r.choice([1000, "64m"])}
            out.append(d)
    return out


def g_environment(r, c):
    keys = pick(r, ["A", "B", "C", "PATHX", "EMPTY", "N"], 1, 4)
    if r.random() < 0.5:
        out = []
        for k in keys:
            m = r.randrange(4)
            out.append(k if m == 0 else f"{k}=" if m == 1 else f"{k}={c.interp('v' + k.lower(), True)}" if m == 2 else f"{k}=x y")
        return out
    out = {}
    for k in keys:
        out[k] = r.choice([c.interp("v", True), 1, True, None, "", "a=b", 1.5])
    return out


def g_env_file(r, c):
    name = r.choice(["a.env", "b.env"])
    lines = [f"{k}={v}" for k, v in [("EA", "1"), ("EB", '"quoted v"'), ("EC", "'single'"), ("ED", "${EA}-x")] if r.random() < 0.7]
    if r.random() < 0.3:
        lines.append("# comment")
    if r.random() < 0.2:
        lines.append("export EE=exp")
        c.tag("env_file:export")
    c.add(name, "\n".join(lines) + "\n")
    k = r.randrange(4)
    if k == 0:
        return f"./{name}"
    if k == 1:
        return [name]
    if k == 2:
        return [{"path": f"./{name}"}, {"path": "./missing.env", "required": False}]
    return [{"path": name, "required": True}, "./" + name]


def g_labels(r, c):
    keys = pick(r, ["com.example.a", "team", "tier", "empty"], 1, 3)
    if r.random() < 0.5:
        return [f"{k}={c.interp('l' + str(i))}" if r.random() < 0.8 else k for i, k in enumerate(keys)]
    return {k: r.choice(["x", "", c.interp("y")]) for k in keys}


def g_healthcheck(r, c):
    if r.random() < 0.15:
        return {"disable": True}
    d = {"test": r.choice([["CMD", "true"], ["CMD-SHELL", "curl -f http://localhost || exit 1"], "wget -q localhost", ["NONE"]])}
    for k in ["interval", "timeout", "start_period", "start_interval"]:
        if r.random() < 0.4:
            d[k] = r.choice(DURATIONS)
    if r.random() < 0.5:
        d["retries"] = r.choice([0, 3, 5])
    return d


def g_deploy(r, c):
    d = {}
    if r.random() < 0.8:
        res = {}
        if r.random() < 0.8:
            res["limits"] = {k: v for k, v in [("cpus", r.choice(["0.5", 0.25, "2"])), ("memory", r.choice(["64M", "1g", "512m"])), ("pids", r.choice([10, 100]))] if r.random() < 0.6}
        if r.random() < 0.5:
            res["reservations"] = {k: v for k, v in [("cpus", "0.1"), ("memory", "32M")] if r.random() < 0.7}
            if r.random() < 0.3:
                res["reservations"]["devices"] = [{"capabilities": ["gpu"], "driver": "nvidia", "count": r.choice([1, "all"])}]
        d["resources"] = res
    if r.random() < 0.3:
        d["restart_policy"] = {k: v for k, v in [("condition", r.choice(["on-failure", "any", "none"])), ("max_attempts", 3), ("delay", "5s"), ("window", "1m")] if r.random() < 0.6}
    if r.random() < 0.3:
        d["labels"] = r.choice([{"dl": "1"}, ["dl=2"]])
    if r.random() < 0.2:
        d["mode"] = "replicated"
    return d


def g_ulimits(r, c):
    out = {}
    for k in pick(r, ["nproc", "nofile", "core"], 1, 2):
        out[k] = r.choice([65535, {"soft": 1024, "hard": 2048}, -1])
    return out


def g_logging(r, c):
    d = {"driver": r.choice(["json-file", "syslog", "none", "local"])}
    if r.random() < 0.6:
        d["options"] = {k: v for k, v in [("max-size", "10m"), ("max-file", "3"), ("tag", "{{.Name}}")] if r.random() < 0.6}
    if r.random() < 0.2:
        del d["driver"]
    return d


def g_build(r, c):
    ctxdir = r.choice(["ctx", "app"])
    c.add(f"{ctxdir}/Dockerfile", "FROM alpine\n")
    if r.random() < 0.3:
        c.add(f"{ctxdir}/Dockerfile.dev", "FROM alpine\nRUN true\n")
    k = r.randrange(5)
    if k == 0:
        return f"./{ctxdir}"
    if k == 1:
        return ctxdir
    d = {"context": r.choice([f"./{ctxdir}", ctxdir, "."])}
    if d["context"] == ".":
        c.add("Dockerfile", "FROM alpine\n")
    opts = [
        ("dockerfile", lambda: r.choice(["Dockerfile", "Dockerfile.dev"])),
        ("args", lambda: r.choice([{"A": "1", "B": None, "C": c.interp("c")}, ["A=1", "B"]])),
        ("target", lambda: "prod"),
        ("labels", lambda: r.choice([{"bl": "1"}, ["bl=2"]])),
        ("cache_from", lambda: ["alpine:3"]),
        ("network", lambda: r.choice(["host", "none"])),
        ("shm_size", lambda: r.choice(["64m", 1048576])),
        ("extra_hosts", lambda: ["bh:10.0.0.1"]),
        ("no_cache", lambda: True),
        ("pull", lambda: True),
        ("tags", lambda: ["acme/x:1"]),
        ("dockerfile_inline", lambda: "FROM alpine\n"),
    ]
    for key, f in opts:
        if r.random() < 0.2:
            d[key] = f()
    if "dockerfile" in d and "dockerfile_inline" in d:
        del d["dockerfile_inline"]
    if d.get("dockerfile") == "Dockerfile.dev":
        c.add(f"{posixpath.normpath(d['context'])}/Dockerfile.dev", "FROM alpine\n")
    return d


def g_networks(r, c):
    names = pick(r, NET_NAMES + ["default"], 1, 2)
    for n in names:
        if n != "default":
            c.nets.add(n)
    if r.random() < 0.4:
        return names
    out = {}
    for n in names:
        if r.random() < 0.3:
            out[n] = None
            continue
        d = {}
        if r.random() < 0.6:
            d["aliases"] = pick(r, ["alias1", "alias2", c.interp("alias3")], 1, 2)
        if n == "front" and r.random() < 0.4:
            d["ipv4_address"] = f"172.28.0.{r.randint(2, 250)}"
        if r.random() < 0.2:
            d["priority"] = r.choice([100, 1000])
        if r.random() < 0.1:
            d["link_local_ips"] = ["169.254.1.1"]
        out[n] = d
    return out


def g_extra_hosts(r, c):
    hosts = pick(r, [("h1", "1.2.3.4"), ("h2", "10.0.0.2"), ("h6", "::1")], 1, 3)
    if r.random() < 0.6:
        return [f"{h}{r.choice([':', '='])}{ip}" for h, ip in hosts]
    return {h: (ip if r.random() < 0.8 else [ip, "5.6.7.8"]) for h, ip in hosts}


def g_sysctls(r, c):
    kv = pick(r, [("net.core.somaxconn", 1024), ("net.ipv4.tcp_syncookies", 0), ("kernel.msgmax", "65536")], 1, 2)
    if r.random() < 0.5:
        return [f"{k}={v}" for k, v in kv]
    return dict(kv)


def g_depends(r, c):
    if not c.earlier:
        return None
    deps = pick(r, c.earlier, 1, 2)
    if r.random() < 0.5:
        return deps
    out = {}
    for d in deps:
        e = {"condition": r.choice(["service_started", "service_healthy", "service_completed_successfully"])}
        if r.random() < 0.3:
            e["restart"] = r.random() < 0.5
        if r.random() < 0.3:
            e["required"] = r.random() < 0.5
        out[d] = e
    if r.random() < 0.1:
        out["ghost"] = {"condition": "service_started", "required": False}
        c.tag("depends_on:optional-missing")
    return out


def g_cmd(r, c):
    k = r.randrange(4)
    if k == 0:
        return f"sh -c 'echo {c.interp('hi', True)}; sleep 1'"
    if k == 1:
        return ["sh", "-c", "echo $$HOME"]
    if k == 2:
        return 'echo "a b" c\\ d'
    return []


def g_secret_refs(kind):
    def gen(r, c):
        pool = c.secrets if kind == "secrets" else c.configs
        out = []
        for n in pick(r, ["s1", "s2"] if kind == "secrets" else ["c1", "c2"], 1, 2):
            pool.add(n)
            if r.random() < 0.5:
                out.append(n)
            else:
                d = {"source": n}
                for k2, v2 in [("target", f"/run/{n}" if kind == "configs" else n + "_t"), ("uid", "1000"), ("gid", "1000"), ("mode", r.choice([0o440, 288, "0400"]))]:
                    if r.random() < 0.4:
                        d[k2] = v2
                out.append(d)
        return out
    return gen


def const(*vals):
    return lambda r, c: r.choice(vals)


FIELDS = {
    "command": g_cmd,
    "entrypoint": lambda r, c: r.choice([["/bin/sh", "-c"], "/entry.sh --flag", []]),
    "environment": g_environment,
    "env_file": g_env_file,
    "labels": g_labels,
    "ports": g_ports,
    "expose": lambda r, c: pick(r, ["80", 443, "8000-8001", "53/udp"]),
    "volumes": g_volumes,
    "healthcheck": g_healthcheck,
    "deploy": g_deploy,
    "ulimits": g_ulimits,
    "logging": g_logging,
    "build": g_build,
    "depends_on": g_depends,
    "networks": g_networks,
    "tmpfs": lambda r, c: r.choice(["/run", ["/run", "/var/cache:size=64m"]]),
    "devices": lambda r, c: pick(r, ["/dev/fuse", "/dev/sda:/dev/xvda:rwm", "/dev/null:/dev/n2"]),
    "extra_hosts": g_extra_hosts,
    "sysctls": g_sysctls,
    "cap_add": lambda r, c: pick(r, ["NET_ADMIN", "SYS_PTRACE", "ALL"]),
    "cap_drop": lambda r, c: pick(r, ["ALL", "MKNOD"]),
    "dns": lambda r, c: r.choice(["8.8.8.8", ["1.1.1.1", "8.8.4.4"]]),
    "dns_search": lambda r, c: r.choice(["example.com", ["a.example", "b.example"]]),
    "dns_opt": lambda r, c: ["use-vc", "no-tld-query"],
    "security_opt": lambda r, c: pick(r, ["no-new-privileges:true", "label=user:USER", "seccomp=unconfined"]),
    "group_add": lambda r, c: pick(r, ["wheel", 100, "audio"]),
    "cgroup_parent": const("m-executor-abcd"),
    "cpu_shares": const(512, 73),
    "cpus": const(0.5, "1.5", 2),
    "cpuset": const("0-1", "0"),
    "mem_limit": const("64m", 1073741824, "1g"),
    "mem_reservation": const("32m", 33554432),
    "memswap_limit": const("128m", -1),
    "shm_size": const("64m", 67108864, "1gb"),
    "pids_limit": const(100, -1),
    "oom_score_adj": const(500, -100),
    "oom_kill_disable": const(True, False),
    "privileged": const(True, False),
    "read_only": const(True, False),
    "tty": const(True, False),
    "stdin_open": const(True, False),
    "init": const(True, False),
    "hostname": const("box", "h.example.com"),
    "domainname": const("example.com"),
    "user": const("1000:1000", "root", "nobody"),
    "working_dir": const("/app", "/"),
    "stop_signal": const("SIGTERM", "SIGUSR1"),
    "stop_grace_period": lambda r, c: r.choice(DURATIONS),
    "restart": const("no", "always", "on-failure:3", "unless-stopped", "on-failure"),
    "pull_policy": const("always", "never", "missing", "build", "if_not_present"),
    "platform": const("linux/amd64", "linux/arm64/v8"),
    "runtime": const("runc"),
    "pid": const("host"),
    "ipc": const("host", "shareable", "private"),
    "uts": const("host"),
    "userns_mode": const("host"),
    "isolation": const("default"),
    "mac_address": const("02:42:ac:11:65:43"),
    "profiles": const(["debug"], ["a", "b"]),
    "scale": const(1, 2),
    "links": lambda r, c: [r.choice([e, f"{e}:alias"]) for e in pick(r, c.earlier, 1, 2)] if c.earlier else None,
    "external_links": const(["redis_1", "db_1:db"]),
    "volumes_from": lambda r, c: ([r.choice([e, f"{e}:ro"]) for e in pick(r, c.earlier, 1, 1)] if c.earlier else []) + (["container:abc"] if r.random() < 0.3 or not c.earlier else []),
    "network_mode": lambda r, c: r.choice(["host", "none", "bridge"] + ([f"service:{c.earlier[0]}"] if c.earlier else [])),
    "annotations": const({"com.example.foo": "bar"}, ["an=1"]),
    "storage_opt": const({"size": "1G"}),
    "cgroup": const("host", "private"),
    "secrets": g_secret_refs("secrets"),
    "configs": g_secret_refs("configs"),
    "container_name": lambda r, c: c.interp("cn-" + c.cur),
    "x-ext": const({"k": "v"}, "plain"),
}


CONFLICTING = [("mem_limit", ("limits", "memory")), ("mem_reservation", ("reservations", "memory")), ("cpus", ("limits", "cpus")), ("pids_limit", ("limits", "pids"))]


def gen_service(r, c, nfields, name, partial=False):
    c.targets = set()
    c.cur = name
    s = {}
    if not partial or r.random() < 0.3:
        if r.random() < 0.85:
            s["image"] = r.choice(IMAGES) if r.random() < 0.8 else f"alpine:{c.interp('3.19')}"
        else:
            s["build"] = g_build(r, c)
    for f in r.sample(sorted(FIELDS), nfields):
        if f == "build" and "build" in s:
            continue
        v = FIELDS[f](r, c)
        if v is not None:
            s[f] = v
    if "network_mode" in s and "networks" in s:
        del s[r.choice(["network_mode", "networks"])]
    if "profiles" in s and not partial:
        c.tag("profiles:inactive-service")
    if "scale" in s and "replicas" in s.get("deploy", {}):
        s["deploy"]["replicas"] = s["scale"]
    if s.get("scale", 1) > 1:
        s.pop("container_name", None)
    drop_conflicts(s, {})
    return s


def drop_conflicts(s, base):
    sections = set()
    for svc in (s, base):
        deploy = svc.get("deploy")
        if isinstance(deploy, dict):
            sections |= set(deploy.get("resources", {}))
    for top, (section, _) in CONFLICTING:
        if section in sections:
            s.pop(top, None)
            if top in base and "deploy" in s:
                del s["deploy"]


def network_def(r, n, c):
    if r.random() < 0.3:
        return None
    d = {}
    if n == "front" or r.random() < 0.2:
        d["ipam"] = {"config": [{"subnet": "172.28.0.0/16" if n == "front" else "10.9.0.0/24"}]}
        if r.random() < 0.3:
            d["ipam"]["driver"] = "default"
        if r.random() < 0.3:
            d["ipam"]["config"][0]["gateway"] = "172.28.0.1" if n == "front" else "10.9.0.1"
    for k, v in [("driver", "bridge"), ("driver_opts", {"com.docker.network.bridge.name": "br-" + n}), ("internal", True), ("attachable", True), ("labels", {"nl": "1"}), ("enable_ipv6", False), ("name", c.interp("custom-" + n))]:
        if r.random() < 0.15:
            d[k] = v
    if r.random() < 0.05:
        d = {"external": True, "name": "ext-" + n}
    return d


def volume_def(r, n, c):
    if r.random() < 0.4:
        return None
    d = {}
    for k, v in [("driver", "local"), ("driver_opts", {"type": "none", "o": "bind", "device": "/tmp"}), ("labels", ["vl=1"]), ("name", "custom-" + n)]:
        if r.random() < 0.3:
            d[k] = v
    if r.random() < 0.08:
        d = {"external": True}
    return d


def secret_def(r, n, c, kind, step3=False):
    key = (kind, n, c.base)
    if key in c.proj.defs:
        return copy.deepcopy(c.proj.defs[key])
    k = r.randrange(4 if step3 else 3)
    if k <= 1:
        c.add(f"{n}.txt", "value\n")
        d = {"file": f"./{n}.txt"}
        if k == 1:
            d["name"] = "named-" + n
    elif k == 2:
        d = {"content": "inline " + n} if kind == "configs" else {"external": True}
    else:
        var = f"SECRET_SRC_{n.upper()}"
        if r.random() < 0.5:
            c.proj.env[var] = "from-env"
        else:
            c.proj.dotenv[var] = "from-dotenv"
        c.tag(f"{kind}:environment-source")
        d = {"environment": var}
    c.proj.defs[key] = d
    return copy.deepcopy(d)


def finish_doc(r, c, doc, step3=False):
    for kind, pool in [("networks", c.nets), ("volumes", c.vols), ("secrets", c.secrets), ("configs", c.configs)]:
        for n in sorted(pool):
            section = doc.setdefault(kind, {})
            if n not in section:
                section[n] = network_def(r, n, c) if kind == "networks" else volume_def(r, n, c) if kind == "volumes" else secret_def(r, n, c, kind, step3)
    if r.random() < 0.1:
        doc["x-common"] = {"a": 1}
    return doc


def gen_services_doc(r, c, nsvc=None, fields=(2, 9), step3=False, finish=True):
    names = r.sample(SVC_NAMES, nsvc or r.randint(1, 3))
    services = {}
    c.earlier = []
    for n in names:
        services[n] = gen_service(r, c, r.randint(*fields), n)
        if "profiles" in services[n] and n != names[-1]:
            del services[n]["profiles"]
        c.earlier.append(n)
    doc = {}
    if r.random() < 0.15:
        doc["name"] = r.choice(["myproj", c.interp("named")])
    doc["services"] = services
    return finish_doc(r, c, doc, step3) if finish else doc


def write_dotenv(r, p, path=".env"):
    if not p.dotenv:
        return
    lines = []
    for k, v in p.dotenv.items():
        style = r.randrange(5)
        if style == 0 and " " not in v:
            lines.append(f"{k}={v}")
        elif style == 1:
            lines.append(f'{k}="{v}"')
            p.tags.add("dotenv:double-quoted")
        elif style == 2:
            lines.append(f"{k}='{v}'")
            p.tags.add("dotenv:single-quoted")
        elif style == 3:
            lines.append(f"# note for {k}")
            lines.append(f"{k}={v}")
        else:
            lines.append(f"export {k}={v}" if " " not in v else f'export {k}="{v}"')
            p.tags.add("dotenv:export")
    p.files[path] = "\n".join(lines) + "\n"


def fam_base(r):
    p = Project()
    c = Ctx(r, p)
    name = r.choice(["compose.yaml", "compose.yml", "docker-compose.yml", "docker-compose.yaml"])
    p.files[name] = Yaml(gen_services_doc(r, c))
    if r.random() < 0.5:
        p.args = ["-f", name]
    else:
        p.tags.add("files:discovered")
    if r.random() < 0.05:
        p.env["COMPOSE_PROJECT_NAME"] = "fromenv"
        p.tags.add("env:COMPOSE_PROJECT_NAME")
    if r.random() < 0.05:
        p.env["COMPOSE_PROFILES"] = "debug"
        p.tags.add("env:COMPOSE_PROFILES")
    write_dotenv(r, p)
    return p


MERGE_FIELDS = ["ports", "volumes", "environment", "labels", "command", "entrypoint", "extra_hosts", "dns", "devices", "secrets", "configs", "cap_add", "expose", "networks", "healthcheck", "deploy", "ulimits", "logging", "build", "sysctls", "tmpfs", "dns_search", "security_opt", "env_file", "depends_on"]


def gen_override_service(r, c, base_svc, name):
    c.targets = set()
    c.cur = name
    s = {}
    fields = r.sample(MERGE_FIELDS, r.randint(1, 5)) + r.sample(sorted(FIELDS), r.randint(0, 2))
    for f in fields:
        v = FIELDS[f](r, c)
        if v is None:
            continue
        roll = r.random()
        if roll < 0.12:
            s[f] = Tag("!reset", r.choice([None, [] if isinstance(v, list) else {}]))
            c.tag("tag:!reset")
        elif roll < 0.24:
            s[f] = Tag("!override", v)
            c.tag("tag:!override")
        else:
            s[f] = v
        if f in base_svc:
            c.tag("override:overlap:" + f)
    if "network_mode" in s and "networks" in base_svc:
        del s["network_mode"]
    if "networks" in s and "network_mode" in base_svc:
        del s["networks"]
    drop_conflicts(s, base_svc)
    return s


def fam_override(r):
    p = Project()
    c0 = Ctx(r, p)
    base = gen_services_doc(r, c0, fields=(2, 7))
    p.files["compose.yaml"] = Yaml(base)
    nover = r.randint(1, 2)
    default_override = nover == 1 and r.random() < 0.3
    names = []
    for i in range(nover):
        c = Ctx(r, p)
        order = list(base["services"])
        svcs = {}
        for n in pick(r, order, 1, 3):
            c.earlier = order[: order.index(n)]
            svcs[n] = gen_override_service(r, c, base["services"][n], n)
        c.earlier = order
        if r.random() < 0.3:
            new = r.choice([n for n in SVC_NAMES if n not in base["services"]])
            svcs[new] = gen_service(r, c, r.randint(1, 4), new)
            c.tag("override:new-service")
        doc = finish_doc(r, c, {"services": svcs})
        if r.random() < 0.1:
            doc["volumes"] = Tag("!reset", {})
            c.tag("tag:!reset-top-level")
        fname = "compose.override.yaml" if default_override else r.choice([f"override{i}.yml", f"overrides/o{i}.yaml"])
        if fname.startswith("overrides/"):
            c.tag("override:file-in-subdir")
        p.files[fname] = Yaml(doc)
        names.append(fname)
    if default_override:
        p.tags.add("files:default-override")
    else:
        p.args = ["-f", "compose.yaml"] + [x for n in names for x in ("-f", n)]
    write_dotenv(r, p)
    return p


def path_fields(r, c):
    s = {}
    if r.random() < 0.6:
        s["build"] = {"context": "./ctx"} if r.random() < 0.5 else "./ctx"
        c.add("ctx/Dockerfile", "FROM alpine\n")
    if r.random() < 0.5:
        c.add("common.env", "COMMON=1\n")
        s["env_file"] = "./common.env"
    if r.random() < 0.6:
        s["volumes"] = ["./data:/data", r.choice(["../up:/up", "./logs:/logs:ro"])]
    if "build" not in s or r.random() < 0.5:
        s["image"] = r.choice(IMAGES)
    return s


def fam_extends(r):
    p = Project()
    c = Ctx(r, p)
    main = gen_services_doc(r, c, nsvc=r.randint(1, 2), fields=(1, 4), finish=False)
    svcs = main["services"]
    chain_dirs = ["sub", "sub/deeper", "lib"]
    invalid = r.random() < 0.15
    docs = {}
    for i, n in enumerate([x for x in SVC_NAMES if x not in svcs][: r.randint(1, 3)]):
        depth = r.randint(0, 3)
        c.targets = set()
        c.earlier = list(svcs)
        s = gen_service(r, c, r.randint(0, 3), n, partial=True)
        s.pop("image", None)
        s.pop("build", None)
        s.pop("depends_on", None)
        s.pop("links", None)
        s.pop("volumes_from", None)
        s.pop("network_mode", None)
        if depth == 0:
            other = r.choice(list(svcs))
            s["extends"] = {"service": other} if r.random() < 0.7 else other
            p.tags.add("extends:same-file" if isinstance(s["extends"], dict) else "extends:string-form")
        else:
            p.tags.add(f"extends:chain-depth-{depth}")
            prev_dir = ""
            prev_ref = s
            for d in range(depth):
                ddir = chain_dirs[d]
                fname = f"{ddir}/common.yml" if d != 2 else "lib/base.yml"
                cc = Ctx(r, p, ddir)
                base_name = f"base{i}_{d}"
                bs = path_fields(r, cc)
                if r.random() < 0.4:
                    bs.update({k: v for k, v in gen_service(r, cc, 2, base_name, partial=True).items() if k not in ("depends_on", "links", "volumes_from", "network_mode", "image", "build", "secrets", "configs", "networks", "volumes")})
                prev_ref["extends"] = {"file": posixpath.relpath(fname, prev_dir or "."), "service": base_name}
                doc = docs.setdefault(fname, {"services": {}})
                doc["services"][base_name] = bs
                finish_doc(r, cc, doc)
                if r.random() < 0.3 and d == depth - 1:
                    doc["services"][base_name + "_sib"] = {"image": "alpine", "environment": {"SIB": "1"}}
                    doc["services"][base_name]["extends"] = base_name + "_sib"
                    p.tags.add("extends:same-file-inside-extended-file")
                prev_dir = ddir
                prev_ref = bs
        svcs[n] = s
    if invalid:
        kind = r.randrange(3)
        victim = r.choice(list(svcs))
        if kind == 0:
            a, b = victim, "loopb"
            svcs[a]["extends"] = {"service": b}
            svcs[b] = {"extends": {"service": a}, "image": "alpine"}
            p.tags.add("extends:invalid-cycle")
        elif kind == 1:
            svcs[victim]["extends"] = {"service": "nosuch"}
            p.tags.add("extends:invalid-missing-service")
        else:
            svcs[victim]["extends"] = {"file": "nope/missing.yml", "service": "x"}
            p.tags.add("extends:invalid-missing-file")
    for fname, doc in docs.items():
        p.files[fname] = Yaml(doc)
    p.files["compose.yaml"] = Yaml(finish_doc(r, c, main))
    if r.random() < 0.5:
        p.args = ["-f", "compose.yaml"]
    write_dotenv(r, p)
    return p


def gen_included(r, p, d, prefix, depth):
    c = Ctx(r, p, d)
    names = [f"{prefix}{k}" for k in range(r.randint(1, 2))]
    svcs = {}
    c.earlier = []
    for n in names:
        s = path_fields(r, c)
        s.update(gen_service(r, c, r.randint(0, 4), n, partial=True))
        for k in ("secrets", "configs", "profiles"):
            s.pop(k, None)
        if "image" not in s and "build" not in s:
            s["image"] = "alpine"
        if r.random() < 0.4:
            var = f"INC_{prefix.upper()}"
            s["labels"] = {"inc": "${" + var + ":-unset}"}
            c.add(".env", f"{var}=from-included-dotenv\n")
            p.tags.add("include:dotenv-of-included-project")
        svcs[n] = s
        c.earlier.append(n)
    doc = {"services": svcs}
    if depth < 2 and r.random() < 0.3:
        doc["include"] = ["nested/compose.yaml"]
        gen_included(r, p, posixpath.join(d, "nested"), prefix + "n", depth + 1)
        p.tags.add("include:nested")
    finish_doc(r, c, doc)
    p.files[posixpath.join(d, "compose.yaml")] = Yaml(doc)
    return names


def fam_include(r):
    p = Project()
    c = Ctx(r, p)
    main = gen_services_doc(r, c, nsvc=r.randint(1, 2), fields=(1, 4))
    entries = []
    included = []
    for k in range(r.randint(1, 2)):
        d = f"inc/p{k}"
        included += gen_included(r, p, d, f"i{k}", 0)
        form = r.randrange(4)
        if form == 0:
            entries.append(f"{d}/compose.yaml")
            p.tags.add("include:short")
        elif form == 1:
            entries.append({"path": f"./{d}/compose.yaml"})
            p.tags.add("include:long-path-string")
        elif form == 2:
            e = {"path": [f"{d}/compose.yaml"]}
            if r.random() < 0.5:
                p.files[f"{d}/extra.yaml"] = Yaml({"services": {f"i{k}x": {"image": "busybox"}}})
                e["path"].append(f"{d}/extra.yaml")
                included.append(f"i{k}x")
                p.tags.add("include:long-path-list-merge")
            if r.random() < 0.5:
                e["project_directory"] = d
                p.tags.add("include:project_directory")
            entries.append(e)
        else:
            p.files[f"{d}/vars.env"] = f"INC_I{k}=from-env-file\n"
            entries.append({"path": f"{d}/compose.yaml", "env_file": r.choice([f"{d}/vars.env", [f"{d}/vars.env"]])})
            p.tags.add("include:env_file")
    if r.random() < 0.15:
        clash = r.choice(included)
        main["services"][clash] = {"image": "alpine"}
        p.tags.add("include:invalid-conflict")
    elif r.random() < 0.3:
        first = next(iter(main["services"]))
        main["services"][first]["depends_on"] = [included[0]]
        p.tags.add("include:depends-on-included")
    main = {"include": entries, **main}
    p.files["compose.yaml"] = Yaml(main)
    if r.random() < 0.5:
        p.args = ["-f", "compose.yaml"]
    write_dotenv(r, p)
    return p


def g_hooks(r, c):
    out = []
    for _ in range(r.randint(1, 2)):
        h = {"command": r.choice([["echo", "hook"], "echo hook", ["sh", "-c", "echo $$HOME"]])}
        for k, v in [("user", "root"), ("privileged", True), ("working_dir", "/tmp"), ("environment", r.choice([{"HK": "1"}, ["HK=2"]]))]:
            if r.random() < 0.3:
                h[k] = v
        out.append(h)
    return out


def g_gpus(r, c):
    if r.random() < 0.05:
        c.tag("gpus:invalid-scalar-all")
        return "all"
    out = []
    for _ in range(r.randint(1, 2)):
        g = {}
        k = r.randrange(4)
        if k == 0:
            g["count"] = r.choice([1, 2, "all"])
        elif k == 1:
            g["device_ids"] = r.choice([["0"], ["0", "1"]])
        elif k == 2:
            g["count"] = 1
            g["capabilities"] = ["gpu"]
        for kk, v in [("driver", "nvidia"), ("capabilities", ["gpu", "utility"]), ("options", {"o": "1"})]:
            if r.random() < 0.3:
                g[kk] = v
        out.append(g)
    return out


def fam_step3(r):
    p = Project()
    c = Ctx(r, p)
    doc = gen_services_doc(r, c, nsvc=r.randint(1, 2), fields=(0, 3))
    for n, s in doc["services"].items():
        if r.random() < 0.6:
            s["post_start"] = g_hooks(r, c)
        if r.random() < 0.5:
            s["pre_stop"] = g_hooks(r, c)
        if r.random() < 0.6:
            s["gpus"] = g_gpus(r, c)
        if r.random() < 0.7:
            c.secrets.add("es")
            s["secrets"] = ["es"] if r.random() < 0.5 else [{"source": "es", "target": "es_t"}]
    finish_doc(r, c, doc, step3=True)
    if "secrets" in doc and r.random() < 0.7:
        var = "SECRET_SRC_ES"
        doc["secrets"]["es"] = {"environment": var}
        (p.env if r.random() < 0.5 else p.dotenv)[var] = "s3cr3t"
        p.tags.add("secrets:environment-source")
    p.files["compose.yaml"] = Yaml(doc)
    if r.random() < 0.5:
        p.args = ["-f", "compose.yaml"]
    write_dotenv(r, p)
    return p

FAST_DOCKER_WATCH_EXTENSIONS = {"initial_sync", "include"}


def schema_service_faults(r, c, doc, name):
    s = doc["services"][name]
    watch_prop = r.choice(sorted({"bogus", "sync_mode", "initial_sync", "include"} - FAST_DOCKER_WATCH_EXTENSIONS))

    def dep(v):
        doc["services"]["dep"] = {"image": "alpine"}
        s.update({"depends_on": {"dep": v}})

    net = c.need_net()
    vol = c.need_vol()
    return [
        ("service:additional-property", lambda: s.update({"bogus_field": 1}), lambda: s.update({"x-bogus": 1})),
        ("user:int", lambda: s.update({"user": 1000}), lambda: s.update({"user": "1000"})),
        ("image:int", lambda: s.update({"image": 5}), lambda: s.update({"image": "5"})),
        ("ports:scalar", lambda: s.update({"ports": 80}), lambda: s.update({"ports": [80]})),
        ("ports:long-additional", lambda: s.update({"ports": [{"target": 80, "bogus": 1}]}), lambda: s.update({"ports": [{"target": 80, "x-p": 1}]})),
        ("environment:int", lambda: s.update({"environment": 5}), lambda: s.update({"environment": {"A": 5}})),
        ("environment:nested-map", lambda: s.update({"environment": {"A": {"b": 1}}}), lambda: s.update({"environment": {"A": None}})),
        ("labels:list-of-int", lambda: s.update({"labels": [1, 2]}), lambda: s.update({"labels": ["a=1", "b=2"]})),
        ("command:int", lambda: s.update({"command": 5}), lambda: s.update({"command": "5"})),
        ("cap_add:string", lambda: s.update({"cap_add": "NET_ADMIN"}), lambda: s.update({"cap_add": ["NET_ADMIN"]})),
        ("privileged:list", lambda: s.update({"privileged": []}), lambda: s.update({"privileged": "true"})),
        ("stop_grace_period:int", lambda: s.update({"stop_grace_period": 10}), lambda: s.update({"stop_grace_period": "10s"})),
        ("expose:bool", lambda: s.update({"expose": [True]}), lambda: s.update({"expose": ["80"]})),
        ("cgroup:enum", lambda: s.update({"cgroup": "shared"}), lambda: s.update({"cgroup": "private"})),
        ("pull_policy:enum", lambda: s.update({"pull_policy": "sometimes"}), lambda: s.update({"pull_policy": "missing"})),
        ("oom_score_adj:range", lambda: s.update({"oom_score_adj": 5000}), lambda: s.update({"oom_score_adj": 500})),
        ("cpu_percent:range", lambda: s.update({"cpu_percent": 150}), lambda: s.update({"cpu_percent": 50})),
        ("healthcheck:additional-property", lambda: s.update({"healthcheck": {"test": ["CMD", "true"], "bogus": 1}}), lambda: s.update({"healthcheck": {"test": ["CMD", "true"], "retries": 3}})),
        ("healthcheck.retries:string", lambda: s.update({"healthcheck": {"test": ["CMD", "true"], "retries": [3]}}), lambda: s.update({"healthcheck": {"test": ["CMD", "true"], "retries": "3"}})),
        ("deploy:additional-property", lambda: s.update({"deploy": {"bogus": 1}}), lambda: s.update({"deploy": {"labels": {"a": "b"}}})),
        ("deploy.resources.limits:additional-property", lambda: s.update({"deploy": {"resources": {"limits": {"cpu": "1"}}}}), lambda: s.update({"deploy": {"resources": {"limits": {"x-cpu": "1"}}}})),
        ("deploy.update_config.order:enum", lambda: s.update({"deploy": {"update_config": {"order": "random"}}}), lambda: s.update({"deploy": {"update_config": {"order": "stop-first"}}})),
        ("build:additional-property", lambda: s.update({"build": {"context": ".", "bogus": 1}}), lambda: s.update({"build": {"context": ".", "target": "dev"}})),
        ("build.args:nested", lambda: s.update({"build": {"context": ".", "args": {"A": [1]}}}), lambda: s.update({"build": {"context": ".", "args": {"A": 1}}})),
        ("networks-entry:additional-property", lambda: s.update({"networks": {net: {"bogus": 1}}}), lambda: s.update({"networks": {net: {"aliases": ["a1"]}}})),
        ("networks-entry:bad-name", lambda: s.update({"networks": {net + " x": None}}), lambda: s.update({"networks": {net: None}})),
        ("volumes-long:additional-property", lambda: s.update({"volumes": [{"type": "volume", "source": vol, "target": "/v", "bogus": 1}]}), lambda: s.update({"volumes": [{"type": "volume", "source": vol, "target": "/v", "x-v": 1}]})),
        ("volumes-long:missing-type", lambda: s.update({"volumes": [{"source": vol, "target": "/v"}]}), lambda: s.update({"volumes": [{"type": "volume", "source": vol, "target": "/v"}]})),
        ("volumes-long.bind.selinux:enum", lambda: s.update({"volumes": [{"type": "bind", "source": "./d", "target": "/d", "bind": {"selinux": "q"}}]}), lambda: s.update({"volumes": [{"type": "bind", "source": "./d", "target": "/d", "bind": {"selinux": "z"}}]})),
        ("depends_on:missing-condition", lambda: dep({"restart": True}), lambda: dep({"condition": "service_started"})),
        ("depends_on.condition:enum", lambda: dep({"condition": "service_ready"}), lambda: dep({"condition": "service_healthy"})),
        ("ulimits:missing-hard", lambda: s.update({"ulimits": {"nofile": {"soft": 1}}}), lambda: s.update({"ulimits": {"nofile": {"soft": 1, "hard": 2}}})),
        ("ulimits:bad-name", lambda: s.update({"ulimits": {"NOFILE": 1}}), lambda: s.update({"ulimits": {"nofile": 1}})),
        ("logging:additional-property", lambda: s.update({"logging": {"driver": "json-file", "bogus": 1}}), lambda: s.update({"logging": {"driver": "json-file", "x-l": 1}})),
        ("develop.watch:additional-property", lambda: s.update({"develop": {"watch": [{"path": "./src", "action": "rebuild", watch_prop: True}]}}), lambda: s.update({"develop": {"watch": [{"path": "./src", "action": "rebuild"}]}})),
        ("develop.watch:missing-action", lambda: s.update({"develop": {"watch": [{"path": "./src"}]}}), lambda: s.update({"develop": {"watch": [{"path": "./src", "action": "restart"}]}})),
        ("develop.watch.action:enum", lambda: s.update({"develop": {"watch": [{"path": "./src", "action": "copy"}]}}), lambda: s.update({"develop": {"watch": [{"path": "./src", "action": "rebuild"}]}})),
        ("devices-long:missing-source", lambda: s.update({"devices": [{"target": "/dev/x"}]}), lambda: s.update({"devices": [{"source": "/dev/x", "target": "/dev/x"}]})),
        ("secrets-long:additional-property", lambda: (c.secrets.add("s1"), s.update({"secrets": [{"source": "s1", "bogus": 1}]})), lambda: (c.secrets.add("s1"), s.update({"secrets": [{"source": "s1", "mode": 256}]}))),
        ("env_file-long:missing-path", lambda: s.update({"env_file": [{"required": False}]}), lambda: s.update({"env_file": [{"path": "./none.env", "required": False}]})),
        ("extra_hosts:int", lambda: s.update({"extra_hosts": 5}), lambda: s.update({"extra_hosts": ["h=1.2.3.4"]})),
        ("gpus:additional-property", lambda: s.update({"gpus": [{"driver": "nvidia", "bogus": 1}]}), lambda: s.update({"gpus": [{"driver": "nvidia"}]})),
    ]


def schema_top_faults(r, c, doc, name):
    net = c.need_net()
    vol = c.need_vol()
    return [
        ("top:additional-property", lambda: doc.update({"bogus": 1}), lambda: doc.update({"x-bogus": 1})),
        ("name:int", lambda: doc.update({"name": 5}), lambda: doc.update({"name": "five"})),
        ("services:bad-name", lambda: doc["services"].update({"bad name": {"image": "alpine"}}), lambda: doc["services"].update({"good.name": {"image": "alpine"}})),
        ("services:list", lambda: doc.update({"services": [name]}), lambda: None),
        ("network:additional-property", lambda: doc.setdefault("networks", {}).update({net: {"bogus": 1}}), lambda: doc.setdefault("networks", {}).update({net: {"driver": "bridge"}})),
        ("network.ipam.config:additional-property", lambda: doc.setdefault("networks", {}).update({net: {"ipam": {"config": [{"subnet": "10.5.0.0/24", "bogus": 1}]}}}), lambda: doc.setdefault("networks", {}).update({net: {"ipam": {"config": [{"subnet": "10.5.0.0/24", "x-n": 1}]}}})),
        ("network.external:additional-property", lambda: doc.setdefault("networks", {}).update({net: {"external": {"bogus": 1}}}), lambda: doc.setdefault("networks", {}).update({net: {"external": True}})),
        ("volume:additional-property", lambda: doc.setdefault("volumes", {}).update({vol: {"bogus": 1}}), lambda: doc.setdefault("volumes", {}).update({vol: {"driver": "local"}})),
        ("volume:bad-name", lambda: doc.setdefault("volumes", {}).update({vol + "/x": {}}), lambda: doc.setdefault("volumes", {}).update({vol + ".x": {}})),
        ("volume.labels:nested", lambda: doc.setdefault("volumes", {}).update({vol: {"labels": {"a": {"b": 1}}}}), lambda: doc.setdefault("volumes", {}).update({vol: {"labels": {"a": "b"}}})),
        ("config:additional-property", lambda: doc.setdefault("configs", {}).update({"c1": {"content": "x", "bogus": 1}}), lambda: doc.setdefault("configs", {}).update({"c1": {"content": "x", "x-c": 1}})),
        ("include:item-additional-property", lambda: doc.update({"include": [{"path": "missing.yaml", "bogus": 1}]}), lambda: doc.update({"include": []})),
        ("include:string", lambda: doc.update({"include": "inc.yaml"}), lambda: doc.update({"include": []})),
    ]


def fam_schema(r):
    p = Project()
    c = Ctx(r, p)
    doc = gen_services_doc(r, c, nsvc=r.randint(1, 2), fields=(0, 4), finish=False)
    name = r.choice(sorted(doc["services"]))
    pool = schema_service_faults(r, c, doc, name) + schema_top_faults(r, c, doc, name)
    picks = [(r.choice(pool), r.random() < 0.4) for _ in range(r.randint(1, 2))]
    picks.sort(key=lambda x: x[0][0] == "services:list")
    for (label, fault, valid), faulty in picks:
        if faulty:
            fault()
            p.tags.add("schema-fault:" + label)
        else:
            valid()
            p.tags.add("schema-valid:" + label)
    if isinstance(doc.get("services"), dict):
        finish_doc(r, c, doc)
    p.files["compose.yaml"] = Yaml(doc)
    if r.random() < 0.5:
        p.args = ["-f", "compose.yaml"]
    write_dotenv(r, p)
    return p


GENERATORS = {"base": fam_base, "override": fam_override, "extends": fam_extends, "include": fam_include, "step3": fam_step3, "schema": fam_schema}


def materialize(files, root=WORK):
    shutil.rmtree(root, ignore_errors=True)
    os.makedirs(root)
    for path, content in files.items():
        full = os.path.join(root, path)
        os.makedirs(os.path.dirname(full), exist_ok=True)
        with open(full, "w") as f:
            f.write(render(content))


def run_env(env):
    os.makedirs(HOME, exist_ok=True)
    return {"PATH": os.environ.get("PATH", "/usr/bin:/bin"), "HOME": HOME, **env}


def run(compose, args, env, fmt):
    argv = shlex.split(compose) + args + ["config"] + (["--format", "json"] if fmt == "json" else [])
    p = subprocess.run(argv, cwd=WORK, env=run_env(env), capture_output=True, text=True, timeout=120)
    return p.returncode, p.stdout, p.stderr


def strict_diff(a, b, parts, out):
    if len(out) >= 50:
        return
    if type(a) is not type(b):
        out.append(("value", parts, a, b))
    elif isinstance(a, dict):
        for k in a:
            if k not in b:
                out.append(("missing", parts + [k], a[k], None))
            else:
                strict_diff(a[k], b[k], parts + [k], out)
        for k in b:
            if k not in a:
                out.append(("extra", parts + [k], None, b[k]))
    elif isinstance(a, list):
        if len(a) != len(b):
            out.append(("length", parts, a, b))
        else:
            for i, (x, y) in enumerate(zip(a, b)):
                strict_diff(x, y, parts + [i], out)
    elif a != b:
        out.append(("value", parts, a, b))


def shown(v, absent):
    return "<absent>" if absent else json.dumps(v)[:150]


def normalize_message(text):
    line = next((l for l in text.splitlines() if l.strip()), "")
    line = re.sub(r"/tmp/compose-config-pbt/proj\S*", "<path>", line)
    line = re.sub(r'"[^"]*"', '"<q>"', line)
    line = re.sub(r"\b(" + "|".join(SVC_NAMES + NET_NAMES + VOL_NAMES) + r"|i\d\w*|base\d_\d\w*|loopb|s\d|c\d|es|V\d+)\b", "<name>", line)
    line = re.sub(r"[\w<>-]+(?:\.[\w<>*-]+)+", "<key>", line)
    line = re.sub(r"\d+", "N", line)
    return line[:160]


def check(args, env, want=None):
    res = {"kinds": [], "sigs": {}, "detail": {}, "ref": {}}
    rrc, rout, rerr = run(REF, args, env, "json")
    res["ref"]["json"] = (rrc, rout, rerr)
    if rrc != 0:
        nrc, nout, nerr = run(NEW, args, env, "json")
        if nrc == 0:
            res["kinds"].append("error")
            res["sigs"]["error"] = ["error: " + normalize_message(rerr)]
            res["detail"]["error"] = f"reference rc={rrc}: {rerr.strip()[:400]}\nfast-docker rc=0"
        return res
    nrc, nout, nerr = run(NEW, args, env, "json")
    if nrc != 0:
        res["kinds"].append("exit")
        res["sigs"]["exit"] = ["exit: " + normalize_message(nerr)]
        res["detail"]["exit"] = f"fast-docker rc={nrc}: {nerr.strip()[:400]}"
        return res
    if want in (None, "json"):
        try:
            got = json.loads(nout)
        except ValueError as e:
            got = e
        diffs = []
        if isinstance(got, Exception):
            diffs.append(("unparsable", [], None, str(got)))
        else:
            strict_diff(json.loads(rout), got, [], diffs)
        if diffs:
            res["kinds"].append("json")
            res["sigs"]["json"] = sorted({f"json {d[0]}: {norm_path(d[1])}" for d in diffs})
            res["detail"]["json"] = "\n".join(f"  {d[0]} at {'.'.join(map(str, d[1])) or '<root>'}: reference={shown(d[2], d[0] == 'extra')} fast-docker={shown(d[3], d[0] == 'missing')}" for d in diffs[:12])
    if want in (None, "yaml"):
        rrc2, rout2, rerr2 = run(REF, args, env, "yaml")
        res["ref"]["yaml"] = (rrc2, rout2, rerr2)
        nrc2, nout2, _ = run(NEW, args, env, "yaml")
        if rrc2 == 0 and nrc2 != 0:
            res["kinds"].append("exit")
            res["sigs"]["exit"] = ["exit (yaml): rc"]
            res["detail"]["exit"] = f"fast-docker yaml rc={nrc2}"
        elif rout2 != nout2:
            res["kinds"].append("yaml")
            ra, na = rout2.splitlines(), nout2.splitlines()
            first = next((i for i in range(max(len(ra), len(na))) if i >= len(ra) or i >= len(na) or ra[i] != na[i]), 0)
            key = (ra[first] if first < len(ra) else "<eof>").split(":")[0].strip()
            res["sigs"]["yaml"] = [f"yaml line {first + 1}: {key}"]
            res["detail"]["yaml"] = "\n".join("  " + l for l in list(difflib.unified_diff(ra, na, "reference", "fast-docker", lineterm="", n=1))[:14])
    return res


def node_paths(v, parts=()):
    yield parts, v
    inner = v.value if isinstance(v, Tag) else v
    if isinstance(inner, dict):
        for k, x in inner.items():
            yield from node_paths(x, parts + (k,))
    elif isinstance(inner, list):
        for i, x in enumerate(inner):
            yield from node_paths(x, parts + (i,))


def get_container(data, parts):
    cur = data
    for p in parts:
        cur = cur.value if isinstance(cur, Tag) else cur
        cur = cur[p]
    return cur.value if isinstance(cur, Tag) else cur


def set_at(data, parts, value):
    data = copy.deepcopy(data)
    if not parts:
        return value
    parent = get_container(data, parts[:-1])
    if value is DROP:
        del parent[parts[-1]]
    else:
        parent[parts[-1]] = value
    return data


DROP = object()


def arg_units(args):
    units, i = [], 0
    while i < len(args):
        if args[i] in ("-f", "--file", "--env-file", "--project-directory", "-p"):
            units.append(args[i:i + 2])
            i += 2
        else:
            units.append(args[i:i + 1])
            i += 1
    return units


def simpler(v):
    if isinstance(v, Tag):
        return [v.value]
    if isinstance(v, bool) or v is None:
        return []
    if isinstance(v, (int, float)):
        return [1] if v not in (0, 1) else []
    if isinstance(v, str):
        return ["a"] if len(v) > 1 else []
    if isinstance(v, list):
        return [v[: len(v) // 2], v[len(v) // 2:]] if len(v) >= 2 else []
    if isinstance(v, dict) and len(v) >= 2:
        keys = list(v)
        return [{k: v[k] for k in keys[: len(keys) // 2]}, {k: v[k] for k in keys[len(keys) // 2:]}]
    return []


def candidates(p):
    for f in list(p.files):
        q = p.clone()
        del q.files[f]
        yield q
    units = arg_units(p.args)
    for i in range(len(units)):
        q = p.clone()
        q.args = [x for j, u in enumerate(units) if j != i for x in u]
        yield q
    for k in list(p.env):
        q = p.clone()
        del q.env[k]
        yield q
    for f, content in list(p.files.items()):
        if isinstance(content, Yaml):
            for parts, v in list(node_paths(content.data)):
                options = [DROP] if parts else []
                options += simpler(v)
                for o in options:
                    q = p.clone()
                    q.files[f] = Yaml(set_at(content.data, parts, o))
                    yield q
        else:
            lines = content.splitlines()
            for i in range(len(lines)):
                q = p.clone()
                q.files[f] = "".join(l + "\n" for j, l in enumerate(lines) if j != i)
                yield q


def size(p):
    return len(listing(p))


def shrink(p, kind, sig, budget):
    def fails(q):
        materialize(q.files)
        res = check(q.args, q.env, want=kind if kind in ("json", "yaml") else None)
        return kind in res["kinds"] and sig in res["sigs"][kind]

    evals = 0
    start = 0
    current = size(p)
    while evals < budget:
        accepted = False
        for idx, q in enumerate(candidates(p)):
            if idx < start or size(q) >= current:
                continue
            evals += 1
            if fails(q):
                p, current, start, accepted = q, size(q), idx, True
                break
            if evals >= budget:
                break
        if not accepted:
            if start == 0:
                break
            start = 0
    return p, evals


def command_line(p, compose, fmt):
    env = " ".join(f"{k}={shlex.quote(v)}" for k, v in sorted(p.env.items()))
    argv = shlex.split(compose) + p.args + ["config"] + (["--format", "json"] if fmt == "json" else [])
    return (f"env {env} " if env else "") + " ".join(shlex.quote(a) for a in argv)


def listing(p):
    out = [f"$ {command_line(p, REF, 'json')}"]
    for path in sorted(p.files):
        out.append(f"--- {path}")
        out.append(render(p.files[path]).rstrip("\n"))
    return "\n".join(out)


def save_case(family, kind, sig, p, res):
    h = hashlib.sha256(listing(p).encode()).hexdigest()[:10]
    d = os.path.join(CASES_DIR, f"{family}-{h}")
    if os.path.exists(d):
        return d
    proj = os.path.join(d, "project")
    os.makedirs(proj)
    for path, content in p.files.items():
        full = os.path.join(proj, path)
        os.makedirs(os.path.dirname(full), exist_ok=True)
        with open(full, "w") as f:
            f.write(render(content))
    with open(os.path.join(d, "case.json"), "w") as f:
        json.dump({"family": family, "kind": kind, "signature": sig, "args": p.args, "env": p.env}, f, indent=2, sort_keys=True)
        f.write("\n")
    with open(os.path.join(d, "cmd"), "w") as f:
        f.write(f"cd project && {command_line(p, REF, 'json')}\ncd project && {command_line(p, REF, 'yaml')}\n")
    rrc, rout, rerr = res["ref"]["json"]
    if rrc != 0:
        with open(os.path.join(d, "reference.stderr"), "w") as f:
            f.write(f"exit {rrc}\n{rerr}")
    else:
        with open(os.path.join(d, "reference.json"), "w") as f:
            f.write(rout)
        with open(os.path.join(d, "reference.yaml"), "w") as f:
            f.write((res["ref"].get("yaml") or run(REF, p.args, p.env, "yaml"))[1])
    return d


def replay():
    failed = 0
    names = sorted(os.path.basename(os.path.dirname(m)) for m in glob.glob(os.path.join(CASES_DIR, "*", "case.json")))
    for name in names:
        d = os.path.join(CASES_DIR, name)
        meta = json.load(open(os.path.join(d, "case.json")))
        shutil.rmtree(WORK, ignore_errors=True)
        shutil.copytree(os.path.join(d, "project"), WORK)
        res = check(meta["args"], meta["env"])
        if res["kinds"]:
            failed += 1
            print(f"REPLAY FAIL {name} kinds={','.join(res['kinds'])} (recorded {meta['kind']}: {meta['signature']})")
        else:
            print(f"REPLAY PASS {name}")
    return len(names), failed


def main():
    ap = argparse.ArgumentParser(description="Differential PBT: fast-docker compose config against the reference docker compose config.")
    ap.add_argument("--seed", type=int, default=1)
    ap.add_argument("--cases", type=int, default=256)
    ap.add_argument("--family", action="append", choices=FAMILIES)
    ap.add_argument("--max-failures", type=int, default=0)
    ap.add_argument("--shrink-budget", type=int, default=400)
    args = ap.parse_args()
    families = args.family or FAMILIES

    nreplay, replay_failed = replay()
    print(f"replayed {nreplay} saved case(s), {replay_failed} failing")

    stats = {f: Counter() for f in families}
    feat_ok = {f: Counter() for f in families}
    feat_err = {f: Counter() for f in families}
    seen_sigs = set()
    shrunk = []
    failures = 0
    stop = False
    for fam in families:
        if stop:
            break
        for i in range(args.cases):
            r = random.Random(f"{args.seed}:{fam}:{i}")
            p = GENERATORS[fam](r)
            materialize(p.files)
            res = check(p.args, p.env)
            ok = res["ref"]["json"][0] == 0
            stats[fam]["cases"] += 1
            stats[fam]["ref_ok" if ok else "ref_err"] += 1
            for ft in features(p):
                (feat_ok if ok else feat_err)[fam][ft] += 1
            if not res["kinds"]:
                continue
            failures += 1
            stats[fam]["failing"] += 1
            for k in res["kinds"]:
                stats[fam][k] += 1
            print(f"FAIL {fam}#{i} seed={args.seed} kinds={','.join(res['kinds'])}")
            for kind in res["kinds"]:
                for sig in res["sigs"][kind]:
                    if (fam, sig) in seen_sigs:
                        continue
                    seen_sigs.add((fam, sig))
                    m, evals = shrink(p, kind, sig, args.shrink_budget)
                    materialize(m.files)
                    mres = check(m.args, m.env)
                    d = save_case(fam, kind, sig, m, mres)
                    seen_sigs.update((fam, x) for xs in mres["sigs"].values() for x in xs)
                    shrunk.append((fam, kind, sig, d))
                    print(f"=== SHRUNK {fam} {kind} [{sig}] after {evals} evals -> {os.path.relpath(d)}")
                    print(listing(m))
                    print(mres["detail"].get(kind, "  (no longer failing on full check)"))
            if args.max_failures and failures >= args.max_failures:
                stop = True
                break

    print("\n=== summary (ref_ok/cases = generator validity)")
    print(f"{'family':10} {'cases':>6} {'ref_ok':>7} {'ref_err':>7} {'valid%':>7} {'failing':>8} " + " ".join(f"{k:>6}" for k in KINDS))
    for fam in families:
        s = stats[fam]
        if not s["cases"]:
            continue
        print(f"{fam:10} {s['cases']:6} {s['ref_ok']:7} {s['ref_err']:7} {100 * s['ref_ok'] / s['cases']:6.1f}% {s['failing']:8} " + " ".join(f"{s[k]:6}" for k in KINDS))
    print(f"distinct failure signatures shrunk: {len(shrunk)}")
    print("\n=== coverage: cases containing each feature, reference ok / reference error ('!' = never in a reference-valid case)")
    for fam in families:
        if not stats[fam]["cases"]:
            continue
        print(f"--- {fam}")
        for ft in sorted(set(feat_ok[fam]) | set(feat_err[fam])):
            mark = "!" if not feat_ok[fam][ft] else " "
            print(f"{mark} {feat_ok[fam][ft]:5} {feat_err[fam][ft]:5}  {ft}")
    sys.exit(1 if failures or replay_failed else 0)


if __name__ == "__main__":
    main()
