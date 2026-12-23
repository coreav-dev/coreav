import argparse
import json
import os
import pathlib
import platform
import re
import statistics
import subprocess
import sys

ROOT = pathlib.Path(__file__).resolve().parents[1]
sys.path.insert(0, str(ROOT / 'scripts'))
import hevc_reference as ref
import test_oracle


def main():
    p = argparse.ArgumentParser()
    p.add_argument('--bins', type=pathlib.Path, required=True)
    p.add_argument('--arms', required=True)
    p.add_argument('--only', required=True)
    p.add_argument('--out', type=pathlib.Path, required=True)
    p.add_argument('--frames', type=int, default=8)
    p.add_argument('--repeats', type=int, default=5)
    p.add_argument('--count', default='1')
    p.add_argument('--annotate', default='')
    args = p.parse_args()
    arms = tuple(args.arms.split(','))
    out = args.out
    out.mkdir(parents=True, exist_ok=True)
    oracle = test_oracle.require('/tmp/m/oracle/ffmpeg', '/tmp/m/oracle/ffprobe')
    cpu = min(os.sched_getaffinity(0))
    binaries = {arm: args.bins / (arm + '.bin') for arm in arms}
    report = dict(complete=False, host=platform.uname()._asdict(),
        cpu=next(l.split(':', 1)[1].strip() for l in pathlib.Path('/proc/cpuinfo').read_text().splitlines()
                 if l.startswith('model name')),
        binaries={arm: ref.conformance.digest(path) for arm, path in binaries.items()}, files=[])
    wanted = set(args.only.split(','))
    selected = argparse.Namespace(only=wanted, frames=args.frames)
    prepared = pathlib.Path('/tmp/m/inputs')
    prepared.mkdir(parents=True, exist_ok=True)
    pool = ref.round_files.pool()
    pool.limits.max_requests = 600
    pool.limits.max_bytes = 6 << 30

    def save():
        (out / 'results.json').write_text(json.dumps(report, indent=1))

    try:
        for identity, source, _ in ref.inputs(selected, oracle, prepared, pool):
            row = dict(id=identity, arms={})
            for arm, binary in binaries.items():
                row['arms'][arm] = dict(identity=ref.verify(binary, oracle, source, timeout=900), calls=[])
            if len({json.dumps(a['identity'], sort_keys=True) for a in row['arms'].values()}) != 1:
                raise ValueError('arm_output_differs')
            frames = row['arms'][arms[0]]['identity']['frames']

            def run(arm):
                stdout, receipt = ref.command(['taskset', '-c', str(cpu), binaries[arm], source, 'decode', '1'],
                                              timeout=900)
                ref.check_work('coreav', stdout, frames)
                if json.loads(stdout)['thread_limit'] != 1:
                    raise ValueError('not_single_thread')
                return receipt

            for arm in arms:
                run(arm)
            for repeat in range(args.repeats):
                shift = repeat % len(arms)
                order = arms[shift:] + arms[:shift]
                if repeat % 2:
                    order = tuple(reversed(order))
                for arm in order:
                    row['arms'][arm]['calls'].append(dict(repeat=repeat, **run(arm)))
            for arm in arms:
                row['arms'][arm]['median_wall'] = statistics.median(c['wall'] for c in row['arms'][arm]['calls'])
                if args.count != '1':
                    continue
                count = out / f'{identity}-{arm}.callgrind'
                try:
                    stdout, _ = ref.command(['taskset', '-c', str(cpu), 'valgrind', '--tool=callgrind',
                        '--error-exitcode=99', '--cache-sim=no', '--branch-sim=no', '--collect-jumps=no',
                        '--dump-instr=no', f'--callgrind-out-file={count}', binaries[arm], source, 'decode', '1'],
                        timeout=7200)
                except subprocess.CalledProcessError as error:
                    row['arms'][arm]['count_failure'] = (error.stderr or b'').decode(errors='replace')[-2000:]
                    continue
                ref.check_work('coreav', stdout, frames)
                text = count.read_text()
                total = re.search(r'^summary: (\d+)\s*$', text, re.M)
                row['arms'][arm]['instructions'] = int(total[1])
                data, _ = ref.command(['callgrind_annotate', '--auto=no', '--inclusive=no',
                    '--show=Ir', '--threshold=99.8', count], timeout=900)
                (out / f'{identity}-{arm}-no.txt').write_bytes(data)
                if args.annotate and arm == arms[-1]:
                    sources = [f'/tmp/m/{arm}/{path}' for path in args.annotate.split(',')]
                    data, _ = ref.command(['callgrind_annotate', '--auto=no', '--inclusive=no',
                        '--show=Ir', '--threshold=100', '--context=0', count, *sources], timeout=900)
                    (out / f'{identity}-{arm}-lines.txt').write_bytes(data)
                count.unlink()
            report['files'].append(row)
            save()
            source.unlink(missing_ok=True)
            print(identity, {a: row['arms'][a]['median_wall'] for a in arms}, flush=True)
        report['complete'] = {row['id'] for row in report['files']} == wanted
    finally:
        report['r2_requests'] = pool.limits.requests
        pool.close()
        save()


if __name__ == '__main__':
    main()
