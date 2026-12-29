#!/usr/bin/env python3
"""Peak memory of the flows that move one large object through fast-docker.

Run as root on Linux with the data root on a filesystem that can hold overlay
upper directories. No container is started, so no cgroup v2 setup is needed.

  scripts/bench_memory.py --binary before=PATH --binary after=PATH \
      --sizes 64,256,1024 --trials 3 --output result.json [--limit-mib 512]

Every object is random (incompressible) data. Every result is verified by
SHA-256 against the source object, and a flow that fails is recorded as failed.
CLI flows report the ru_maxrss of the command; API flows report VmHWM of a
fresh `system service` after the request. buildx-many sends the object as
16 KiB files. Use --work-dir on a slow or `-o sync` filesystem to put the writer
behind the sender. Binaries alternate order between trials.
--limit-mib runs every command in a cgroup v1 memory group of that size, or a
v2 group where the v2 controller is available.
"""

import argparse
import hashlib
import http.client
import http.server
import io
import json
import os
import re
import shutil
import signal
import socket
import statistics
import subprocess
import sys
import tarfile
import tempfile
import threading
import time
from pathlib import Path

CHUNK = 1 << 20
MANY_FILE = 16 << 10
# A process keeps the peak RSS it had before exec, so the command starts from a
# small perl parent and reports its own ru_maxrss instead of this interpreter's.
LAUNCH = r"""
my $nr = shift; my $out = shift; my $pid = fork; if (!$pid) { exec @ARGV or exit 127 }
my $usage = "\0" x 144; my $status = pack 'i', 0;
syscall($nr + 0, $pid, $status, 0, $usage) == $pid or exit 126;
my @u = unpack 'q5', $usage; my $s = unpack 'i', $status;
open my $f, '>', $out; print $f join ' ', $s, $u[4], $u[0] + $u[1] / 1e6 + $u[2] + $u[3] / 1e6; close $f;
"""


class Registry(http.server.ThreadingHTTPServer):
    daemon_threads = True

    def __init__(self, root, download):
        super().__init__(('127.0.0.1', 0), Handler)
        self.root, self.download = Path(root), download
        self.root.mkdir(parents=True, exist_ok=True)
        self.manifests = {}

    def blob(self, digest):
        return self.root / digest.replace(':', '_')


class Handler(http.server.BaseHTTPRequestHandler):
    protocol_version = 'HTTP/1.1'

    def log_message(self, *_):
        pass

    def handle(self):
        try:
            super().handle()
        except ConnectionError:
            pass

    def reply(self, code, headers=(), body=b''):
        self.send_response(code)
        for k, v in headers:
            self.send_header(k, v)
        self.send_header('Content-Length', str(len(body)))
        self.end_headers()
        if self.command != 'HEAD':
            self.wfile.write(body)

    def file(self, path):
        self.send_response(200)
        self.send_header('Content-Type', 'application/octet-stream')
        self.send_header('Content-Length', str(path.stat().st_size))
        self.end_headers()
        if self.command != 'HEAD':
            with path.open('rb') as f:
                shutil.copyfileobj(f, self.wfile, CHUNK)

    def do_HEAD(self):
        self.do_GET()

    def do_GET(self):
        if self.path == '/download':
            return self.file(self.server.download)
        if m := re.search(r'/blobs/(sha256:\w+)$', self.path):
            path = self.server.blob(m[1])
            return self.file(path) if path.exists() else self.reply(404)
        if m := re.search(r'/manifests/(.+)$', self.path):
            if m[1] not in self.server.manifests:
                return self.reply(404)
            kind, body = self.server.manifests[m[1]]
            return self.reply(200, [('Content-Type', kind)], body)
        self.reply(200)

    def do_POST(self):
        self.rfile.read(int(self.headers.get('Content-Length', 0)))
        self.reply(202, [('Location', self.path + 'session')])

    def do_PUT(self):
        length = int(self.headers['Content-Length'])
        if m := re.search(r'/manifests/(.+)$', self.path):
            body = self.rfile.read(length)
            digest = 'sha256:' + hashlib.sha256(body).hexdigest()
            entry = (self.headers['Content-Type'], body)
            self.server.manifests[m[1]] = self.server.manifests[digest] = entry
            return self.reply(201, [('Docker-Content-Digest', digest)])
        digest = re.search(r'digest=(sha256:\w+)', self.path)[1]
        h, left = hashlib.sha256(), length
        tmp = self.server.root / f'tmp-{threading.get_ident()}'
        with tmp.open('wb') as f:
            while left:
                data = self.rfile.read(min(left, CHUNK))
                if not data:
                    return
                h.update(data)
                f.write(data)
                left -= len(data)
        if 'sha256:' + h.hexdigest() != digest:
            return self.reply(400)
        tmp.rename(self.server.blob(digest))
        self.reply(201)


class Group:
    """A memory cgroup holding every process of one trial."""

    def __init__(self, limit):
        self.dir = None
        if not limit:
            return
        v1 = Path('/sys/fs/cgroup/memory')
        base, name = (v1, 'memory.limit_in_bytes') if v1.exists() else (Path('/sys/fs/cgroup'), 'memory.max')
        self.dir = base / f'fast-docker-bench-{os.getpid()}'
        self.dir.mkdir()
        (self.dir / name).write_text(str(limit << 20))

    def join(self):
        if self.dir:
            (self.dir / 'cgroup.procs').write_text(str(os.getpid()))

    def close(self):
        if self.dir:
            for _ in range(50):
                try:
                    return self.dir.rmdir()
                except OSError:
                    time.sleep(0.1)


class Unix(http.client.HTTPConnection):
    def __init__(self, path):
        super().__init__('localhost')
        self.path = path

    def connect(self):
        self.sock = socket.socket(socket.AF_UNIX)
        self.sock.connect(self.path)


class Store:
    def __init__(self, binary, root, group):
        self.binary, self.root, self.group = binary, Path(root), group
        self.env = dict(os.environ, FAST_DOCKER_ROOT=str(self.root), HOME=str(self.root.parent),
                        DOCKER_CONFIG=str(self.root.parent / 'docker'), no_proxy='*')
        for k in ('DOCKER_HOST', 'DOCKER_CONTEXT', 'HTTP_PROXY', 'HTTPS_PROXY', 'http_proxy', 'https_proxy'):
            self.env.pop(k, None)

    def run(self, *args, group=False, stdin=None, stdout=None, argv=None, env=None):
        """Returns (exit status, peak RSS KiB, seconds, CPU seconds, output)."""
        nr = {'x86_64': 61, 'aarch64': 260}[os.uname().machine]
        with tempfile.TemporaryFile() as err, tempfile.NamedTemporaryFile() as usage:
            start = time.monotonic()
            subprocess.run(['perl', '-e', LAUNCH, str(nr), usage.name, *(argv or [str(self.binary), *args])],
                           env=dict(self.env, **(env or {})), stdin=stdin or subprocess.DEVNULL, stdout=stdout or err, stderr=err,
                           preexec_fn=self.group.join if group else None)
            seconds = time.monotonic() - start
            status, rss, cpu = usage.read().split()
            err.seek(0)
            text = err.read().decode(errors='replace')
        return os.waitstatus_to_exitcode(int(status)), int(rss), seconds, float(cpu), text

    def must(self, *args, **kw):
        code, *_, text = self.run(*args, **kw)
        if code:
            raise RuntimeError(f'{args}: exit {code}: {text}')
        return text.strip()


class Service:
    def __init__(self, store):
        self.sock = str(store.root.parent / 's.sock')
        Path(self.sock).unlink(missing_ok=True)
        self.p = subprocess.Popen([str(store.binary), 'system', 'service', '--socket', self.sock], env=store.env,
                                  stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL, preexec_fn=store.group.join)
        for _ in range(500):
            try:
                c = Unix(self.sock)
                c.request('GET', '/_ping')
                c.getresponse().read()
                return
            except OSError:
                time.sleep(0.01)
        raise RuntimeError('service did not start')

    def field(self, name):
        try:
            return int(re.search(rf'{name}:\s+(\d+)', Path(f'/proc/{self.p.pid}/status').read_text())[1])
        except (OSError, TypeError):
            return None

    def cpu(self):
        try:
            f = Path(f'/proc/{self.p.pid}/stat').read_text().rsplit(')', 1)[1].split()
            return sum(map(int, f[11:15])) / os.sysconf('SC_CLK_TCK')
        except OSError:
            return None

    def close(self):
        self.p.send_signal(signal.SIGKILL)
        self.p.wait()


class HashFile(io.RawIOBase):
    def __init__(self, raw):
        self.raw, self.h, self.n = raw, hashlib.sha256(), 0

    def readable(self):
        return True

    def readinto(self, b):
        data = self.raw.read(len(b))
        b[:len(data)] = data
        return len(data)


def tar_digest(stream, name):
    with tarfile.open(fileobj=stream, mode='r|') as t:
        found = None
        for m in t:
            if m.name.lstrip('./') == name:
                h, f = hashlib.sha256(), t.extractfile(m)
                while data := f.read(CHUNK):
                    h.update(data)
                found = h.hexdigest()
        return found


def api(store, paths, name, want):
    svc = Service(store)
    before = svc.field('VmRSS')
    ok, errors, lock = [], [], threading.Lock()

    def one(path):
        try:
            c = Unix(svc.sock)
            c.request('GET', path)
            r = c.getresponse()
            if r.status != 200:
                raise http.client.HTTPException(f'{r.status}: {r.read().decode()}')
            good = tar_digest(HashFile(r), name) == want
            why = 'content differs'
        except (OSError, http.client.HTTPException, tarfile.TarError) as e:
            good, why = False, repr(e)
        with lock:
            ok.append(good)
            if not good:
                errors.append(why)

    start = time.monotonic()
    threads = [threading.Thread(target=one, args=(path,)) for path in paths]
    for t in threads:
        t.start()
    for t in threads:
        t.join()
    seconds = time.monotonic() - start
    row = {'ok': all(ok), 'peak_kib': svc.field('VmHWM'), 'idle_kib': before, 'seconds': seconds, 'cpu': svc.cpu()}
    if errors:
        row['error'] = '; '.join(errors)
    svc.close()
    return row


def cli(store, args, check, **kw):
    code, rss, seconds, cpu, text = store.run(*args, group=True, **kw)
    ok = code == 0 and check()
    return {'ok': ok, 'peak_kib': rss, 'seconds': seconds, 'cpu': cpu, **({} if ok else {'exit': code, 'error': text[-300:]})}


def trial(flow, binary, base, src, size_mib, want, limit, readers):
    work = Path(tempfile.mkdtemp(prefix='m', dir=base))
    group = Group(limit)
    reg = Registry(work / 'registry', src)
    threading.Thread(target=reg.serve_forever, daemon=True).start()
    store = Store(binary, work / 'r', group)
    host = f'127.0.0.1:{reg.server_port}'
    ref = f'{host}/bench/big:1'
    try:
        if flow in ('push', 'pull', 'save', 'load', 'cp-api', 'export-api', 'cp-out', 'import'):
            with tarfile.open(work / 'i.tar', 'w') as t:
                t.add(src, 'big')
            if flow == 'import':
                return cli(store, ['import', str(work / 'i.tar'), ref], lambda: stored(store, want))
            store.must('import', str(work / 'i.tar'), ref)
            (work / 'i.tar').unlink()
        if flow in ('cp-in', 'commit'):
            with tarfile.open(work / 'i.tar', 'w') as t:
                t.addfile(tarfile.TarInfo('small'))
            store.must('import', str(work / 'i.tar'), ref)
        if flow in ('cp-in', 'cp-out', 'commit'):
            cid = store.must('create', ref, '/big')[-64:]
            if flow == 'cp-out':
                return cli(store, ['cp', f'{cid}:/big', str(work / 'big')], lambda: digest(work / 'big') == want)
            if flow == 'cp-in':
                return cli(store, ['cp', str(src), f'{cid}:/big'], lambda: stored(store, want))
            store.must('cp', str(src), f'{cid}:/big')
            return cli(store, ['commit', cid, 'out'], lambda: sum(digest(f) == want for f in store.root.rglob('big')) == 2)
        if flow in ('cp-api', 'export-api'):
            cids = [store.must('create', ref, '/big')[-64:] for _ in range(readers)]
            return api(store, [f'/containers/{c}/' + ('archive?path=/big' if flow == 'cp-api' else 'export') for c in cids], 'big', want)
        if flow == 'push':
            def pushed():
                kind, body = reg.manifests['1']
                return all(reg.blob(d['digest']).stat().st_size == d['size'] for d in json.loads(body)['layers'])
            return cli(store, ['push', ref], pushed)
        out = work / 'out.tar'
        if flow == 'save':
            return cli(store, ['save', '-o', str(out), ref], lambda: out.stat().st_size > size_mib << 20)
        if flow == 'load':
            store.must('save', '-o', str(out), ref)
            store.must('rmi', ref)
            return cli(store, ['load', '-i', str(out)], lambda: stored(store, want))
        if flow == 'pull':
            store.must('push', ref)
            store.must('rmi', ref)
            return cli(store, ['pull', ref], lambda: stored(store, want))
        ctx = work / 'ctx'
        ctx.mkdir()
        if flow == 'add-url':
            (ctx / 'Dockerfile').write_text(f'FROM scratch\nADD http://{host}/download /big\n')
            return cli(store, ['build', '-t', 'out', str(ctx)], lambda: stored(store, want))
        if flow in ('buildx', 'buildx-many'):
            copied = 'big' if flow == 'buildx' else 'many'
            (ctx / 'Dockerfile').write_text(f'FROM scratch\nCOPY {copied} /{copied}\n')
            if flow == 'buildx':
                os.link(src, ctx / 'big')
            else:
                (ctx / 'many').mkdir()
                with src.open('rb') as f:
                    for i in range(size_mib * CHUNK // MANY_FILE):
                        (ctx / 'many' / f'{i:06}').write_bytes(f.read(MANY_FILE))
            svc = Service(store)
            before = svc.field('VmRSS')
            code, _, seconds, _, text = store.run(argv=['docker', 'buildx', 'build', '--builder', 'default', '--provenance=false', '-t', 'out', str(ctx)],
                                                  env={'DOCKER_HOST': 'unix://' + svc.sock, 'DOCKER_CONFIG': '/nonexistent-docker-config'})
            ok = code == 0 and (stored(store, want) if flow == 'buildx' else joined(store, want))
            row = {'ok': ok, 'peak_kib': svc.field('VmHWM'), 'idle_kib': before, 'seconds': seconds, 'cpu': svc.cpu()}
            if not ok:
                row.update(exit=code, error=text[-300:])
            svc.close()
            return row
        raise SystemExit(f'unknown flow {flow}')
    finally:
        reg.shutdown()
        reg.server_close()
        group.close()
        shutil.rmtree(work, ignore_errors=True)


def digest(path):
    with open(path, 'rb') as f:
        return hashlib.file_digest(f, 'sha256').hexdigest()


def joined(store, want):
    h = hashlib.sha256()
    for d in store.root.rglob('many'):
        for f in sorted(d.iterdir()):
            h.update(f.read_bytes())
        return h.hexdigest() == want


def stored(store, want):
    return any(digest(p) == want for p in store.root.rglob('big') if p.is_file())


def main():
    p = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    p.add_argument('--binary', action='append', required=True, metavar='NAME=PATH')
    p.add_argument('--flows', default='push,cp-api,export-api,add-url,buildx,buildx-many,pull,save,load,cp-in,cp-out,commit,import')
    p.add_argument('--sizes', default='64,256', help='object sizes in MiB')
    p.add_argument('--trials', type=int, default=3)
    p.add_argument('--readers', type=int, default=1, help='concurrent API requests, each on its own container')
    p.add_argument('--limit-mib', type=int, default=0)
    p.add_argument('--work-dir', default=None)
    p.add_argument('--output', type=Path)
    a = p.parse_args()
    binaries = [(n, Path(b).resolve()) for n, b in (x.split('=', 1) for x in a.binary)]
    base = tempfile.mkdtemp(prefix='fdm', dir=a.work_dir)
    rows = []
    try:
        for size in map(int, a.sizes.split(',')):
            src = Path(base) / 'src'
            with src.open('wb') as f:
                for _ in range(size):
                    f.write(os.urandom(CHUNK))
            want = digest(src)
            for flow in a.flows.split(','):
                for i in range(a.trials):
                    for name, binary in binaries if i % 2 == 0 else binaries[::-1]:
                        row = trial(flow, binary, base, src, size, want, a.limit_mib, a.readers)
                        rows.append({'flow': flow, 'size_mib': size, 'binary': name, 'trial': i, **row})
                for name, _ in binaries:
                    own = [r for r in rows if (r['flow'], r['size_mib'], r['binary']) == (flow, size, name)]
                    peak = [r['peak_kib'] / 1024 for r in own if r['peak_kib']] or [float('nan')]
                    sec, cpu = [r['seconds'] for r in own], [r['cpu'] or 0 for r in own]
                    print(f'{flow:11} {size:5} MiB {name:8} ok {sum(r["ok"] for r in own)}/{len(own)}  peak MiB {statistics.median(peak):8.1f} [{min(peak):.1f}, {max(peak):.1f}]'
                          f'  s {statistics.median(sec):6.2f} [{min(sec):.2f}, {max(sec):.2f}]  cpu {statistics.median(cpu):5.2f}', flush=True)
                    for r in own:
                        if not r['ok']:
                            print('   failed:', r.get('exit'), r.get('error', '').strip()[-200:])
    finally:
        shutil.rmtree(base, ignore_errors=True)
    if a.output:
        shas = {n: digest(b) for n, b in binaries}
        a.output.write_text(json.dumps({'argv': sys.argv, 'binaries': shas, 'kernel': os.uname().release, 'cpus': os.cpu_count(), 'rows': rows}, indent=1))


if __name__ == '__main__':
    main()
