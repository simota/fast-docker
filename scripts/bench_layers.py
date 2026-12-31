#!/usr/bin/env python3
"""Time to store image layers: pull, load, build and commit, before vs after.

Run as root on Linux with the data root on a filesystem that can hold overlay
upper directories. No container is started, so no cgroup v2 setup is needed.

  scripts/bench_layers.py fetch IMAGES library/python:3.12 library/node:22
  scripts/bench_layers.py run --binary before=PATH --binary after=PATH \
      --images IMAGES --flows pull,load,build,build-cached,commit \
      --trials 7 --output result.json [--rate-mb 125] [--cpus 0]

`fetch` copies real linux/amd64 images from a registry (--registry) to disk with
curl. `run` serves them from a local registry in its own process.

  pull          fast-docker pull into an empty store, one row per image
  pull-together one fast-docker pull per image, started together, into one empty store
  load          fast-docker load of the same image, saved once, into an empty store
  load-plain    the same load with uncompressed layers in the archive
  build         build --no-cache of a Dockerfile that copies --files small files
  build-cached  the same build again with nothing changed
  commit        commit of a container with a 256 MiB random file and 4,000 small files

Every command is timed from spawn to exit after a sync, and peak RSS and CPU
seconds are those of the command. Binaries alternate order between trials.
The first trial of each binary is compared in full: names, types, modes, owners,
sizes, extended attributes, file and symlink times, contents and hard links of every
stored layer, and the digest of every stored blob. Build layers carry the time of
the build, so their times and digests are not compared. Later trials
must store the same layers. --rate-mb caps the registry at that many MB/s in total,
--cpus pins the command to those CPUs.
"""

import argparse
import gzip
import hashlib
import http.server
import json
import multiprocessing
import os
import random
import re
import shutil
import statistics
import stat
import subprocess
import sys
import tarfile
import tempfile
import threading
import time
from pathlib import Path

from bench_lifecycle import ratio_ci
from bench_memory import LAUNCH

ACCEPT = ', '.join(('application/vnd.oci.image.index.v1+json', 'application/vnd.docker.distribution.manifest.list.v2+json',
                    'application/vnd.oci.image.manifest.v1+json', 'application/vnd.docker.distribution.manifest.v2+json'))
SEND = 1 << 18
TOGETHER = 'for i; do "$0" pull -q "$i" & p="$p $!"; done; for x in $p; do wait $x || exit 1; done'


def curl(*args):
    p = subprocess.run(['curl', '-sSfL', '--retry', '4', *args], capture_output=True)
    if p.returncode:
        raise SystemExit(f'{args[-1]}: {p.stderr.decode().strip()}')
    return p.stdout


def fetch(a):
    out = Path(a.directory)
    out.mkdir(parents=True, exist_ok=True)
    for image in a.image:
        repo, tag = image.rsplit(':', 1)
        base = f'https://{a.registry}/v2/{repo}'
        token = json.loads(curl(f'https://{a.registry}/v2/token?service={a.registry}&scope=repository:{repo}:pull'))['token']
        auth = ('-H', f'Authorization: Bearer {token}')
        index = json.loads(curl(*auth, '-H', f'Accept: {ACCEPT}', f'{base}/manifests/{tag}'))
        digest = next(m['digest'] for m in index['manifests'] if m['platform']['architecture'] == 'amd64')
        body = curl(*auth, '-H', f'Accept: {ACCEPT}', f'{base}/manifests/{digest}')
        manifest = json.loads(body)
        for blob in [manifest['config'], *manifest['layers']]:
            path = out / blob['digest'].replace(':', '_')
            if not path.exists():
                curl(*auth, '-o', f'{path}.part', f'{base}/blobs/{blob["digest"]}')
                os.rename(f'{path}.part', path)
        (out / f'{repo.replace("/", "_")}_{tag}.manifest').write_bytes(body)
        print(f'{image}: {len(manifest["layers"])} layers, {sum(l["size"] for l in manifest["layers"]) / 1e6:.0f} MB', flush=True)


def serve(root, rate, port):
    lock, next_send = threading.Lock(), [0.0]

    def pace(n):
        if not rate:
            return
        with lock:
            start = max(next_send[0], time.monotonic())
            next_send[0] = start + n / (rate * 1e6)
        time.sleep(max(0, start - time.monotonic()))

    class Handler(http.server.BaseHTTPRequestHandler):
        protocol_version = 'HTTP/1.1'

        def log_message(self, *_):
            pass

        def do_GET(self):
            m = re.search(r'/v2/(.+)/(manifests|blobs)/(.+)$', self.path)
            manifest = m[2] == 'manifests'
            path = root / (f'{m[1].replace("/", "_")}_{m[3]}.manifest' if manifest else m[3].replace(':', '_'))
            kind = json.loads(path.read_bytes())['mediaType'] if manifest else 'application/octet-stream'
            size = path.stat().st_size
            self.send_response(200)
            self.send_header('Content-Type', kind)
            self.send_header('Content-Length', str(size))
            self.end_headers()
            self.wfile.flush()
            with path.open('rb') as f:
                offset = 0
                while offset < size:
                    n = min(SEND, size - offset)
                    pace(n)
                    offset += os.sendfile(self.connection.fileno(), f.fileno(), offset, n)

    server = http.server.ThreadingHTTPServer(('127.0.0.1', 0), Handler)
    server.daemon_threads = True
    port.send(server.server_port)
    server.serve_forever()


def layer_digest(layer, times):
    h, links = hashlib.sha256(), {}
    for base, dirs, files in os.walk(layer):
        dirs.sort()
        for name in sorted(dirs + files):
            path = os.path.join(base, name)
            md = os.lstat(path)
            kind = stat.S_IFMT(md.st_mode)
            first = links.setdefault(md.st_ino, os.path.relpath(path, layer))
            row = [first, os.path.relpath(path, layer), md.st_mode, md.st_uid, md.st_gid, md.st_rdev]
            if kind != stat.S_IFDIR:
                row += [md.st_size] + ([md.st_mtime_ns] if times and kind != stat.S_IFCHR else [])
            if kind == stat.S_IFLNK:
                row.append(os.readlink(path))
            row += [(k, os.getxattr(path, k, follow_symlinks=False)) for k in sorted(os.listxattr(path, follow_symlinks=False))]
            h.update(repr(row).encode())
            if kind == stat.S_IFREG:
                with open(path, 'rb') as f:
                    h.update(hashlib.file_digest(f, 'sha256').digest())
    return h.hexdigest()


def inspect_store(root, times):
    layers = root / 'image/layers'
    result = {}
    for layer in sorted(p for p in layers.iterdir() if p.is_dir() and p.name != 'empty'):
        info = json.loads(layer.with_suffix('.blobinfo').read_text())
        with layer.with_suffix('.blob').open('rb') as f:
            blob = 'sha256:' + hashlib.file_digest(f, 'sha256').hexdigest()
        if blob != info['digest'] or layer.with_suffix('.blob').stat().st_size != info['size']:
            raise SystemExit(f'{layer}: stored blob does not match its record')
        key = layer.name if times else 'built'
        result[key] = [layer_digest(layer, times), layer.with_suffix('.size').read_text(), info if times else None]
    return result


def fixture_files(directory, count, rng):
    text = ''.join(f'const m{i} = require("./m{i}");\n' for i in range(4000)).encode()
    for i in range(count):
        path = directory / f'p{i // 100}' / 'lib'
        path.mkdir(parents=True, exist_ok=True)
        start, size = rng.randrange(60000), min(60000, int(rng.lognormvariate(7.3, 1.2)))
        (path / f'f{i}.js').write_bytes(b'// %d\n' % i + text[start:start + size])


class Bench:
    def __init__(self, a, work):
        self.a, self.work, self.port = a, work, None
        self.binaries = dict(b.split('=', 1) for b in a.binary)
        self.first = next(iter(self.binaries.values()))

    def call(self, binary, root, *args):
        env = dict(os.environ, FAST_DOCKER_ROOT=str(root))
        p = subprocess.run([binary, *args], env=env, capture_output=True, text=True, stdin=subprocess.DEVNULL)
        if p.returncode:
            raise SystemExit(f'{binary} {" ".join(args)}: exit {p.returncode}\n{p.stderr}')
        return p.stdout.strip()

    def timed(self, binary, root, *args):
        usage = self.work / 'usage'
        pin = ['taskset', '-c', self.a.cpus] if self.a.cpus else []
        os.sync()
        start = time.perf_counter()
        self.call('perl', root, '-e', LAUNCH, '61', str(usage), *pin, binary, *args)
        seconds = time.perf_counter() - start
        status, rss, cpu = usage.read_text().split()
        if status != '0':
            raise SystemExit(f'{binary} {" ".join(args)}: status {status}')
        return {'seconds': seconds, 'peak_mib': int(rss) / 1024, 'cpu_seconds': float(cpu)}

    def fresh(self):
        root = self.work / 'store'
        shutil.rmtree(root, ignore_errors=True)
        root.mkdir()
        return root

    def pull(self, image):
        name = f'127.0.0.1:{self.port}/{image}'
        return lambda binary: (root := self.fresh(), self.timed(binary, root, 'pull', '-q', name))

    def pull_together(self):
        names = [f'127.0.0.1:{self.port}/{image}' for image in self.a.image or sorted(self.catalog())]
        return lambda binary: (root := self.fresh(), self.timed('sh', root, '-c', TOGETHER, binary, *names))

    def load(self, image, plain=False):
        seed, archive = self.work / 'seed', self.work / 'image.tar'
        seed.mkdir()
        name = f'127.0.0.1:{self.port}/{image}'
        self.call(self.first, seed, 'pull', '-q', name)
        self.call(self.first, seed, 'save', '-o', str(archive), name)
        shutil.rmtree(seed)
        if plain:
            unpacked = self.work / 'unpacked'
            with tarfile.open(archive) as t:
                t.extractall(unpacked, filter='data')
            for layer in json.loads((unpacked / 'manifest.json').read_text())[0]['Layers']:
                path, packed = unpacked / layer, unpacked / 'packed'
                path.rename(packed)
                with gzip.open(packed) as source, path.open('wb') as target:
                    shutil.copyfileobj(source, target, 1 << 20)
                packed.unlink()
            with tarfile.open(archive, 'w') as t:
                t.add(unpacked, '.')
            shutil.rmtree(unpacked)
        return lambda binary: (root := self.fresh(), self.timed(binary, root, 'load', '-q', '-i', str(archive)))

    def context(self):
        directory = self.work / 'context'
        if not directory.exists():
            directory.mkdir()
            fixture_files(directory / 'src', self.a.files, random.Random(1))
            (directory / 'Dockerfile').write_text('FROM scratch\nCOPY src /app/\n')
        return str(directory)

    def build(self, cached):
        context = self.context()

        def trial(binary):
            root = self.fresh()
            if cached:
                self.call(binary, root, 'build', '-q', '-t', 'built', context)
            return root, self.timed(binary, root, 'build', '-q', *([] if cached else ['--no-cache']), '-t', 'built', context)
        return trial

    def commit(self):
        root, big = self.work / 'commit-store', self.work / 'changes'
        root.mkdir()
        big.mkdir()
        (big / 'blob').write_bytes(random.Random(2).randbytes(256 << 20))
        fixture_files(big / 'small', 4000, random.Random(3))
        subprocess.run(['tar', '-cf', self.work / 'empty.tar', '-T', '/dev/null'], check=True)
        self.call(self.first, root, 'import', str(self.work / 'empty.tar'), 'empty')
        container = self.call(self.first, root, 'create', 'empty', '/none')
        self.call(self.first, root, 'cp', f'{big}/.', f'{container}:/')

        def trial(binary):
            if self.call(self.first, root, 'images', '-q', 'committed'):
                self.call(self.first, root, 'rmi', 'committed')
            return root, self.timed(binary, root, 'commit', container, 'committed')
        return trial

    def flows(self):
        for flow in self.a.flows.split(','):
            if flow in ('pull', 'load', 'load-plain'):
                for image in self.a.image or sorted(self.catalog()):
                    yield f'{flow} {image}', True, self.pull(image) if flow == 'pull' else self.load(image, flow == 'load-plain')
            elif flow == 'pull-together':
                yield flow, True, self.pull_together()
            elif flow in ('build', 'build-cached'):
                yield f'{flow}, {self.a.files} files', False, self.build(flow == 'build-cached')
            elif flow == 'commit':
                yield 'commit', True, self.commit()
            else:
                raise SystemExit(f'unknown flow {flow}')

    def catalog(self):
        return [p.name.removesuffix('.manifest').replace('_', '/', 1).replace('_', ':') for p in Path(self.a.images).glob('*.manifest')]

    def run(self):
        rows = {}
        for title, times, trial in self.flows():
            samples = {name: [] for name in self.binaries}
            expected = names = None
            for n in range(self.a.trials):
                order = list(self.binaries.items())
                for name, binary in order if n % 2 == 0 else reversed(order):
                    root, sample = trial(binary)
                    samples[name].append(sample)
                    if n == 0:
                        got = inspect_store(root, times)
                        if expected not in (None, got):
                            raise SystemExit(f'{title}: {name} stored different layers')
                        expected = got
                    elif times:
                        stored = sorted(p.name for p in (root / 'image/layers').iterdir())
                        if names not in (None, stored):
                            raise SystemExit(f'{title}: {name} stored different layers')
                        names = stored
            rows[title] = samples
            self.report(title, samples)
        return rows

    def report(self, title, samples):
        for name, s in samples.items():
            text = '  '.join(f'{key} {statistics.median(v):.2f} [{min(v):.2f}, {max(v):.2f}]'
                             for key in ('seconds', 'cpu_seconds', 'peak_mib') for v in [[x[key] for x in s]])
            print(f'{title:34} {name:8} {text}', flush=True)
        if len(samples) == 2:
            a, b = ([x['seconds'] for x in s] for s in samples.values())
            low, high = ratio_ci(a, b, random.Random(1))
            print(f'{title:34} speedup {statistics.median(a) / statistics.median(b):.2f}x, 95% interval {low:.2f} to {high:.2f}', flush=True)


def run(a):
    if a.trials < 1 or not a.binary:
        raise SystemExit('--trials must be at least 1 and --binary is required')
    with tempfile.TemporaryDirectory(prefix='fast-docker-layers-', dir=a.work_dir) as work:
        bench = Bench(a, Path(work))
        if a.images:
            here, there = multiprocessing.Pipe()
            multiprocessing.Process(target=serve, args=(Path(a.images), a.rate_mb, there), daemon=True).start()
            bench.port = here.recv()
        rows = bench.run()
    if a.output:
        uname = os.uname()
        Path(a.output).write_text(json.dumps({'arguments': vars(a), 'kernel': uname.release, 'machine': uname.machine,
                                              'cpu_count': os.cpu_count(), 'rows': rows}, indent=2) + '\n')


def main():
    p = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    sub = p.add_subparsers(dest='command', required=True)
    f = sub.add_parser('fetch')
    f.add_argument('directory')
    f.add_argument('image', nargs='+')
    f.add_argument('--registry', default='mirror.gcr.io')
    r = sub.add_parser('run')
    r.add_argument('--binary', action='append', default=[], metavar='NAME=PATH')
    r.add_argument('--images', help='directory written by fetch; needed by pull and load')
    r.add_argument('--image', action='append', help='only this image; repeatable')
    r.add_argument('--flows', default='pull,load,build,build-cached,commit')
    r.add_argument('--files', type=int, default=20000)
    r.add_argument('--trials', type=int, default=5)
    r.add_argument('--rate-mb', type=float, default=0)
    r.add_argument('--cpus', default='')
    r.add_argument('--work-dir')
    r.add_argument('--output')
    a = p.parse_args()
    (fetch if a.command == 'fetch' else run)(a)


if __name__ == '__main__':
    sys.exit(main())
