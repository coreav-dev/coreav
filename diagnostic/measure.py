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


def trained(source, base):
    env = {k: v for k, v in os.environ.items() if not k.startswith('R2_')}
    root = pathlib.Path('/tmp/m/trained')
    root.mkdir(exist_ok=True)
    raw = root / 'raw'
    subprocess.run(['rm', '-rf', str(raw)], check=True)
    host = 'x86_64-unknown-linux-gnu'

    def build(flags, tag):
        subprocess.run(['cargo', 'build', '--locked', '--release', '--target', host, '-p', 'coreav-backend-hevc',
                        '--features', 'native-hevc,test-support', '--example', 'reference'], check=True,
                       cwd=f'/tmp/m/{base}', env=dict(env, RUSTFLAGS=flags, CARGO_TARGET_DIR=str(root / tag)))
        return root / tag / host / 'release/examples/reference'

    probe = build(f'-Cprofile-generate={raw}', 'probe')
    for threads in ('1', '4'):
        subprocess.run([str(probe), str(source), 'decode', threads], check=True, stdout=subprocess.DEVNULL)
    sysroot = subprocess.run(['rustc', '--print', 'sysroot'], check=True, capture_output=True, text=True,
                             env=env).stdout.strip()
    merged = root / 'merged.profdata'
    subprocess.run([f'{sysroot}/lib/rustlib/{host}/bin/llvm-profdata', 'merge', '-o', str(merged), str(raw)], check=True)
    final = root / 'trained.bin'
    final.write_bytes(build(f'-Cprofile-use={merged}', 'use').read_bytes())
    final.chmod(0o755)
    return final


def ceiling(identity, source, binaries, oracle, out):
    base = next(iter(binaries))
    arms = dict(binaries)
    copy = pathlib.Path('/tmp/m/bins/copy.bin')
    copy.write_bytes(binaries[base].read_bytes())
    copy.chmod(0o755)
    arms['copy'] = copy
    profiled = any(name.startswith('on-') for name in arms)
    if not profiled:
        arms['trained'] = trained(source, base)
    row = dict(id=identity, arms={})
    for arm, binary in arms.items():
        row['arms'][arm] = dict(identity=ref.verify(binary, oracle, source, timeout=900), calls=[], calls4=[])
    if len({json.dumps(a['identity'], sort_keys=True) for a in row['arms'].values()}) != 1:
        raise ValueError('arm_output_differs')
    frames = row['arms'][base]['identity']['frames']
    names = tuple(arms)
    for repeat in range(-1, 11):
        shift = repeat % len(names)
        order = names[shift:] + names[:shift]
        if repeat % 2:
            order = tuple(reversed(order))
        for threads, calls in (('1', 'calls'), ('4', 'calls4')):
            for arm in order:
                stdout, receipt = ref.command([arms[arm], source, 'decode', threads], timeout=900)
                ref.check_work('coreav', stdout, frames)
                if json.loads(stdout)['thread_limit'] != int(threads):
                    raise ValueError('thread_limit')
                if repeat >= 0:
                    row['arms'][arm][calls].append(dict(repeat=repeat, **receipt))
    if profiled:
        perf = sorted(pathlib.Path('/usr/lib/linux-tools').glob('*/perf'))[0]
        for arm in names:
            for threads in ('1', '4'):
                data = pathlib.Path('/tmp/m/perf.data')
                ref.command([perf, 'record', '-e', 'cpu-clock', '-F', '4000', '-o', data, '--', arms[arm], source,
                             'decode', threads], timeout=1800)
                text, _ = ref.command([perf, 'report', '-i', data, '--no-children', '--sort', 'dso,symbol', '--stdio',
                                       '--percent-limit', '0.02'], timeout=900)
                (out / f'{identity}-{arm}_{threads}.txt').write_bytes(text)
    print(identity, {a: [statistics.median(c['wall'] for c in row['arms'][a][k]) for k in ('calls', 'calls4')]
                     for a in names}, flush=True)
    return row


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
    p.add_argument('--ceiling', default='')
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
        items = ref.inputs(selected, oracle, prepared, pool)
        if args.ceiling == '2':
            items = list(items)
            binaries = {next(iter(binaries)): next(iter(binaries.values()))}
            for identity, source, _ in items:
                built = trained(source, next(iter(binaries)))
                kept = args.bins / f'on-{identity}.bin'
                kept.write_bytes(built.read_bytes())
                kept.chmod(0o755)
                binaries[f'on-{identity}'] = kept
            for identity, source, _ in items:
                report['files'].append(ceiling(identity, source, binaries, oracle, out))
                save()
            items = []
        for identity, source, _ in items:
            if args.ceiling == '1':
                report['files'].append(ceiling(identity, source, binaries, oracle, out))
                save()
                source.unlink(missing_ok=True)
                continue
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
