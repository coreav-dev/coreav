import argparse
import json
import os
import pathlib
import platform
import re
import subprocess
import sys

ROOT = pathlib.Path(__file__).resolve().parents[1]
sys.path.insert(0, str(ROOT / 'scripts'))
import hevc_reference as ref
import test_oracle


def main():
    p = argparse.ArgumentParser()
    p.add_argument('--bin', type=pathlib.Path, required=True)
    p.add_argument('--out', type=pathlib.Path, required=True)
    p.add_argument('--only', required=True)
    p.add_argument('--frames', type=int, default=32)
    p.add_argument('--count-frames', type=int, default=8)
    p.add_argument('--perf', default='perf')
    args = p.parse_args()
    out = args.out
    out.mkdir(parents=True, exist_ok=True)
    oracle = test_oracle.require('/tmp/prof/oracle/ffmpeg', '/tmp/prof/oracle/ffprobe')
    cpu = min(os.sched_getaffinity(0))
    report = dict(complete=False, host=platform.uname()._asdict(),
        cpu=next(l.split(':', 1)[1].strip() for l in pathlib.Path('/proc/cpuinfo').read_text().splitlines()
                 if l.startswith('model name')), files=[])
    wanted = set(args.only.split(','))
    requests = 0

    def save():
        (out / 'results.json').write_text(json.dumps(report, indent=1))

    try:
        for frames, tag in ((args.frames, 'perf'), (args.count_frames, 'count')):
            pool = ref.round_files.pool()
            pool.limits.max_requests = 600
            pool.limits.max_bytes = 6 << 30
            prepared = pathlib.Path(f'/tmp/prof/inputs-{tag}')
            prepared.mkdir(parents=True, exist_ok=True)
            selected = argparse.Namespace(only=wanted, frames=frames)
            for identity, source, _ in ref.inputs(selected, oracle, prepared, pool):
                row = dict(id=identity, tag=tag)
                try:
                    ident = ref.verify(args.bin, oracle, source, timeout=900)
                    row.update(frames=ident['frames'], depth=ident['depth'])
                    cmd = ['taskset', '-c', str(cpu), args.bin, source, 'decode', '1']
                    if tag == 'perf':
                        walls = []
                        for _ in range(3):
                            stdout, receipt = ref.command(cmd, timeout=900)
                            ref.check_work('coreav', stdout, ident['frames'])
                            walls.append(receipt['wall'])
                        info = json.loads(stdout)
                        row.update(walls=walls, thread_limit=info['thread_limit'], max_workers=info['max_workers'],
                                   bins=info['bins'])
                        data = out / f'{identity}.perf'
                        ref.command([args.perf, 'record', '-e', 'cpu-clock', '-F', '4000', '-o', data, '--'] + cmd,
                                    timeout=1800)
                        text, _ = ref.command([args.perf, 'report', '-i', data, '--no-children', '--sort', 'dso,symbol',
                                               '--stdio', '--percent-limit', '0.02'], timeout=900)
                        (out / f'{identity}-perf.txt').write_bytes(text)
                        data.unlink()
                    else:
                        count = out / f'{identity}.callgrind'
                        stdout, _ = ref.command(['taskset', '-c', str(cpu), 'valgrind', '--tool=callgrind',
                            '--error-exitcode=99', '--cache-sim=no', '--branch-sim=no', '--collect-jumps=no',
                            '--dump-instr=no', f'--callgrind-out-file={count}'] + cmd[3:], timeout=7200)
                        ref.check_work('coreav', stdout, ident['frames'])
                        total = re.search(r'^summary: (\d+)\s*$', count.read_text(), re.M)
                        row['instructions'] = int(total[1])
                        for inclusive in ('yes', 'no'):
                            data, _ = ref.command(['callgrind_annotate', '--auto=no', '--inclusive=' + inclusive,
                                '--show=Ir', '--threshold=99.5', count], timeout=900)
                            (out / f'{identity}-{inclusive}.txt').write_bytes(data)
                except subprocess.CalledProcessError as error:
                    row['failure'] = dict(code=error.returncode, stderr=(error.stderr or b'').decode(errors='replace')[-2000:],
                                          stdout=(error.stdout or b'').decode(errors='replace')[-1000:])
                report['files'].append(row)
                save()
                source.unlink(missing_ok=True)
                print(identity, tag, flush=True)
            requests += pool.limits.requests
            pool.close()
        report['complete'] = True
    finally:
        report['r2_requests'] = requests
        save()


if __name__ == '__main__':
    main()
