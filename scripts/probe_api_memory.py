#!/usr/bin/env python3
"""Diagnose API process RSS using the same isolated service fixture.

Pass --binary name=/path/to/release-test-executable for each build. This reads
only the child servers' /proc files. It separates anonymous memory from resident
executable/library mappings; it is not a latency benchmark or an acceptance gate.
Every service response is checked against the independent fixture oracle.
"""

import argparse
from collections import defaultdict
import json
from pathlib import Path
import random
import re
import shutil
import statistics
import tempfile

import bench_services as common


def snapshot(pid, binary):
    root = Path('/proc') / str(pid)
    result = {'status_kib': {}, 'regions_kib': []}
    keys = {'VmRSS', 'VmHWM', 'RssAnon', 'RssFile', 'RssShmem',
            'VmData', 'VmStk', 'VmExe', 'VmLib'}
    for line in (root / 'status').read_text().splitlines():
        key, _, value = line.partition(':')
        if key in keys:
            result['status_kib'][key] = int(value.split()[0])
    try:
        for line in (root / 'smaps').read_text().splitlines():
            parts = line.split()
            if re.match(r'^[0-9a-f]+-[0-9a-f]+ ', line):
                name = ' '.join(parts[5:]) or '[anonymous]'
                region = {'permissions': parts[1], 'file_offset': parts[2],
                          'name': name, 'is_test_executable': name == str(binary)}
                result['regions_kib'].append(region)
            elif parts[0].rstrip(':') in {'Rss', 'Pss', 'Shared_Clean', 'Shared_Dirty',
                                           'Private_Clean', 'Private_Dirty', 'Anonymous'}:
                region[parts[0].rstrip(':')] = int(parts[1])
    except OSError as error:
        result['smaps_unavailable'] = str(error)
    return result


def summarize(trials):
    result = {}
    for role in sorted({item['role'] for item in trials}):
        own = [item for item in trials if item['role'] == role]
        stages = {}
        for stage in ('after_readiness', 'after_api_completion'):
            status = {key: common.distribution([item[stage]['status_kib'][key] for item in own])
                      for key in own[0][stage]['status_kib']}
            mappings = defaultdict(list)
            for item in own:
                aggregate = defaultdict(int)
                for region in item[stage]['regions_kib']:
                    name = 'TEST_EXECUTABLE' if region['is_test_executable'] else Path(region['name']).name
                    aggregate[name + ' ' + region['permissions']] += region.get('Rss', 0)
                for key, value in aggregate.items():
                    mappings[key].append(value)
            stages[stage] = {'status_kib': status,
                             'resident_mapping_mean_kib': {key: statistics.mean(values) for key, values in mappings.items()}}
        result[role] = stages
    return result


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('--binary', action='append', required=True, metavar='NAME=PATH')
    parser.add_argument('--output', type=Path, required=True)
    parser.add_argument('--tmpdir', type=Path, required=True)
    parser.add_argument('--rounds', type=int, default=16)
    parser.add_argument('--requests', type=int, default=10)
    parser.add_argument('--size', choices=tuple(common.SIZES), default='small')
    parser.add_argument('--status', choices=('false', 'true'), default='true')
    parser.add_argument('--seed', type=int, default=20261209)
    parser.add_argument('--fresh-executable', action='store_true', help='Use a verified private executable copy for every server; preparation precedes snapshots')
    args = parser.parse_args()
    if args.rounds < 1 or args.requests < 1:
        parser.error('rounds and requests must be positive')
    binaries = {}
    for value in args.binary:
        name, separator, filename = value.partition('=')
        if not separator or not name or name in binaries:
            parser.error('--binary needs a unique NAME=PATH')
        binaries[name] = Path(filename).resolve(strict=True)
    args.tmpdir.mkdir(parents=True, exist_ok=True)
    work = Path(tempfile.mkdtemp(prefix='fast-docker-api-memory-', dir=args.tmpdir))
    report = {'schema_version': 1, 'purpose': 'diagnostic only; no latency or CPU verdict',
              'host': common.host_info(), 'fixture_directory': str(work),
              'settings': {key: str(value) if isinstance(value, Path) else value for key, value in vars(args).items()},
              'binaries': {role: {'path': str(path), 'sha256': common.sha_file(path)} for role, path in binaries.items()},
              'harness_sha256': common.sha_file(Path(__file__)),
              'shared_helpers_sha256': common.sha_file(Path(common.__file__)),
              'order': 'fixed-seed shuffled build order in each round',
              'executable_preparation': (common.EXECUTABLE_COPY_METHOD + '; parent-side copy/hash/fsync precedes startup and all snapshots; copies for every build prepared in independent seeded order and retained through each round'
                                         if args.fresh_executable else 'original supplied executable inode; no per-server preparation'),
              'trials': [], 'complete': False}
    try:
        fixture = common.make_fixture(work, args.size, common.SIZES[args.size])
        report['fixture'] = fixture.manifest
        expected = common.oracle(fixture, args.status == 'true')
        rng = random.Random(args.seed)
        for round_index in range(args.rounds):
            order = list(binaries)
            rng.shuffle(order)
            paths = [binaries[role] for role in order]
            with common.prepared_round_executables(paths, fixture.root, args.fresh_executable, args.seed + round_index) as copies:
                for position, role in enumerate(order):
                    binary = binaries[role]
                    with common.Server(binary, fixture.root, 1, 30, fresh_executable=args.fresh_executable,
                                       executable_copy=copies[position]) as server:
                        before = snapshot(server.pid, server.executable_path)
                        for _ in range(args.requests):
                            common.verify(server.clients[0].request('/services?status=' + args.status), expected)
                        common.completion_barrier(server)
                        after = snapshot(server.pid, server.executable_path)
                    report['trials'].append({'role': role, 'round': round_index, 'position': position,
                                             'server_executable_preparation': server.executable_preparation,
                                             'after_readiness': before, 'after_api_completion': after,
                                             'verified_responses': args.requests})
                    common.checkpoint(args.output, report)
        report['summary'] = summarize(report['trials'])
        report['complete'] = True
    finally:
        shutil.rmtree(work)
        report['fixture_cleanup_completed'] = True
        common.checkpoint(args.output, report)
    print(json.dumps({role: {key: value['mean'] for key, value in stages['after_api_completion']['status_kib'].items()}
                      for role, stages in report['summary'].items()}))


if __name__ == '__main__':
    main()
