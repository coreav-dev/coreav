import argparse
import json
import os
import pathlib
import platform
import re
import subprocess
import sys
import time

ROOT = pathlib.Path(__file__).resolve().parents[1]
sys.path.insert(0, str(ROOT / 'scripts'))
import hevc_reference as ref
import test_oracle


def main():
    p = argparse.ArgumentParser()
    p.add_argument('--bin', type=pathlib.Path, required=True)
    p.add_argument('--out', type=pathlib.Path, required=True)
    p.add_argument('--only', required=True)
    p.add_argument('--ff', type=pathlib.Path, required=True)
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
        for frames, tag in ((args.frames, 'perf'),):
            pool = ref.round_files.pool()
            pool.limits.max_requests = 600
            pool.limits.max_bytes = 6 << 30
            prepared = pathlib.Path(f'/tmp/prof/inputs-{tag}')
            prepared.mkdir(parents=True, exist_ok=True)
            selected = argparse.Namespace(only=wanted, frames=frames)
            for identity, source, _ in ref.inputs(selected, oracle, prepared, pool):
                row = dict(id=identity, bytes=source.stat().st_size, arms={})
                try:
                    ident = ref.verify(args.bin, oracle, source, timeout=900)
                    row['identity'] = ident

                    def ffmpeg(threads, binary=oracle.ffmpeg):
                        command = ref.ffmpeg_command(binary, source, True, ['-f', 'null', '-'])
                        command[command.index('-threads') + 1] = str(threads)
                        return command

                    commands = {f'native_{t}': [args.bin, source, 'decode', str(t)] for t in (1, 4)}
                    commands |= {f'ffmpeg_{t}': ffmpeg(t) for t in (1, 4)}
                    commands |= {f'symbols_{t}': ffmpeg(t, args.ff) for t in (1, 4)}
                    calls = {name: [] for name in commands}
                    for repeat in range(-1, 9):
                        for name, command in commands.items():
                            start = time.perf_counter()
                            child = subprocess.Popen(list(map(str, command)), stdout=subprocess.DEVNULL,
                                                     stderr=subprocess.DEVNULL, env=ref.CHILD_ENV)
                            _, status, usage = os.wait4(child.pid, 0)
                            if status:
                                raise ValueError('run_failed')
                            if repeat >= 0:
                                calls[name].append(dict(wall=time.perf_counter() - start, user=usage.ru_utime,
                                    system=usage.ru_stime, faults=usage.ru_minflt,
                                    voluntary=usage.ru_nvcsw, involuntary=usage.ru_nivcsw))
                    row['calls'] = calls
                    stdout, _ = ref.command(list(map(str, commands['native_4'])), timeout=900)
                    row['info'] = json.loads(stdout)
                    for name, command in commands.items():
                        if name.startswith('ffmpeg'):
                            continue
                        data = out / f'{identity}-{name}.perf'
                        ref.command([args.perf, 'record', '-e', 'cpu-clock', '-F', '4000', '-o', data, '--']
                                    + list(map(str, command)), timeout=1800)
                        text, _ = ref.command([args.perf, 'report', '-i', data, '--no-children', '--sort', 'dso,symbol',
                                               '--stdio', '--percent-limit', '0.02'], timeout=900)
                        (out / f'{identity}-{name}.txt').write_bytes(text)
                        data.unlink()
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
