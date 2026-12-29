"""Lab only. rel.py BINS INPUTS OUT ROUNDS MINUTES: release commands, musl against its copies and glibc, interleaved."""
import collections, hashlib, json, os, random, shutil, subprocess, sys, time
from pathlib import Path

bins, inputs, out = map(Path, sys.argv[1:4])
rounds, minutes = int(sys.argv[4]), float(sys.argv[5])
out.mkdir(parents=True, exist_ok=True)
shm = Path('/dev/shm/lab')
shutil.rmtree(shm, ignore_errors=True)
shm.mkdir()
for f in inputs.iterdir():
    shutil.copy(f, shm / f.name)
ARMS = {k: k for k in ('musl', 'again', 'mem', 'cpy', 'set', 'big', 'str')}
for b in ('full', 'opt'):
    shutil.copy2(bins / f'musl-{b}', bins / f'again-{b}')
for f in bins.iterdir():
    f.chmod(0o755)
ENV = {'PATH': '/usr/bin:/bin', 'HOME': '/tmp', 'LC_ALL': 'C', 'COREAV_FALLBACK': '/nonexistent'}
I = lambda n: str(shm / n)
O = lambda n: str(shm / 'out' / n)
ff = lambda *a: ['ffmpeg', '-y', *a]
raw = lambda n: ['ffmpeg', '-v', 'error', '-i', I(n), '-an', '-f', 'rawvideo', '-']
CASES = {  # name: (build, arguments, output file or None for standard output, one CPU only)
    'remux, large packets, MP4 to MP4': ('full', ['remux', I('big.mp4'), O('a.mp4')], 'a.mp4', 0),
    'copy, large packets, MP4 to MKV': ('full', ff('-i', I('big.mp4'), '-c', 'copy', O('a.mkv')), 'a.mkv', 0),
    'copy, large packets, MP4 to TS': ('full', ff('-i', I('big.mp4'), '-c', 'copy', O('a.ts')), 'a.ts', 0),
    'copy, small packets, AAC MP4 to MKV, 1 h': ('full', ff('-i', I('hour-aac.mp4'), '-c', 'copy', O('b.mkv')), 'b.mkv', 0),
    'copy, small packets, AAC MP4 to MKV, 20 min': ('full', ff('-i', I('short-aac.mp4'), '-c', 'copy', O('b.mkv')), 'b.mkv', 0),
    'copy, small packets, Opus WebM to MP4': ('full', ff('-i', I('long-opus.webm'), '-c', 'copy', O('b.mp4')), 'b.mp4', 0),
    'audio extraction': ('full', ff('-i', I('big.mp4'), '-vn', '-c:a', 'copy', O('c.m4a')), 'c.m4a', 0),
    'audio decode, AAC': ('full', ['decode-audio', I('short-aac.mp4'), O('d.wav')], 'd.wav', 0),
    'audio decode, Opus': ('full', ['decode-audio', I('short-opus.webm'), O('e.wav')], 'e.wav', 0),
    'audio decode, FLAC': ('full', ['decode-audio', I('flac.mp4'), O('f.wav')], 'f.wav', 0),
    'ffprobe, format and streams': ('full', ['ffprobe', '-v', 'error', '-show_format', '-show_streams', '-of', 'json', I('big.mp4')], None, 0),
    'ffprobe, packets': ('full', ['ffprobe', '-v', 'error', '-show_packets', '-of', 'json', I('long-aac.mp4')], None, 0),
    'thumbnail, H.264 1080p': ('full', ['thumbnail', I('big.mp4'), '--at', '5', '--exact', '--force', '-o', O('t.jpg')], 't.jpg', 0),
}
for one in (0, 1):
    for label, name, build in (('H.264', 'h264.mp4', 'full'), ('VP9', 'vp9.webm', 'full'), ('AV1', 'av1.mp4', 'full'), ('HEVC', 'hevc.mp4', 'opt')):
        for size, s in (('368p', 'sd'), ('1080p', 'hd')):
            CASES[f'decode, {label} {size}, {"one CPU" if one else "all CPUs"}'] = (build, raw(f'{s}-{name}'), None, one)
    CASES[f'native H.264 encode 368p, {"one CPU" if one else "all CPUs"}'] = (
        'opt', ['--native-h264-encoder', *ff('-i', I('sd-h264.mp4'), '-an', '-c:v', 'libx264', O('g.mp4'))], 'g.mp4', one)


FOCUS = ('1080p', 'to TS', 'AAC MP4 to MKV, 20', 'ffprobe, packets', 'MP4 to MP4')
CASES = {k: v for k, v in CASES.items() if any(f in k for f in FOCUS) and 'thumb' not in k and 'encode' not in k}

def call(arm, case, sink):
    build, args, _, one = CASES[case]
    (shm / 'out').mkdir(exist_ok=True)
    cmd = [*(['taskset', '-c', '1'] if one else []), str(bins / f'{arm}-{build}'), *args]
    err = open('/tmp/err', 'wb')
    start = time.perf_counter()
    p = subprocess.Popen(cmd, stdin=subprocess.DEVNULL, stdout=sink, stderr=err, env=ENV)
    _, status, use = os.wait4(p.pid, 0)
    wall = time.perf_counter() - start
    p.returncode = os.waitstatus_to_exitcode(status)
    err.close()
    if p.returncode:
        raise RuntimeError(f'{arm} {case}: exit {p.returncode}: ' + open('/tmp/err', errors='replace').read()[-400:])
    return dict(wall=wall, user=use.ru_utime, sys=use.ru_stime, rss=use.ru_maxrss, faults=use.ru_minflt)


def digest(path):
    with open(path, 'rb') as f:
        return hashlib.file_digest(f, 'sha256').hexdigest()


for case, (_, args, _, _) in CASES.items():  # what the calling process copies, by caller, size and alignment
    (shm / 'out').mkdir(exist_ok=True)
    p = subprocess.run([str(bins / 'count-opt'), *args], stdin=subprocess.DEVNULL, stdout=subprocess.DEVNULL, stderr=subprocess.PIPE, env=dict(ENV, COPY_OUT=str(out / (case.replace(' ', '_').replace(',', '') + '.copies'))))
    print('count', case, p.returncode, p.stderr[-200:], flush=True)
    shutil.rmtree(shm / 'out', ignore_errors=True)
subprocess.run(f"nm -C {bins}/count-opt | grep -i ' t ' > {out}/symbols.txt", shell=True)
host = subprocess.run('nproc; free -m | head -2; lscpu | grep -E "Model name|Thread|L3|Flags"', shell=True, capture_output=True, text=True).stdout
(out / 'host.txt').write_text(host)
print(host.split('Flags')[0], 'fsrm' in host, 'erms' in host, flush=True)
same, failed, reps = {}, {}, {}
for case, (_, _, file, _) in CASES.items():
    shas = {}
    try:
        for arm in ARMS:
            shutil.rmtree(shm / 'out', ignore_errors=True)
            with open(shm / 'stdout', 'wb') as sink:
                t = call(arm, case, sink)
            path = shm / 'out' / file if file else shm / 'stdout'
            shas[arm] = [digest(path), path.stat().st_size]
        reps[case] = max(1, min(40, round(0.12 / t['wall'])))
        same[case] = shas
        print(case, 'same' if len({tuple(v) for v in shas.values()}) == 1 else f'DIFFERENT {shas}', shas['musl'][1], round(t['wall'], 3), flush=True)
    except RuntimeError as e:
        failed[case] = str(e)
        print('FAILED', e, flush=True)
(shm / 'stdout').unlink(missing_ok=True)
(out / 'same.json').write_text(json.dumps(dict(same=same, failed=failed, reps=reps), indent=1))
if len(failed) > 6:
    sys.exit('too many commands fail')
end = time.monotonic() + minutes * 60
rng = random.Random(int.from_bytes(os.urandom(4), 'big'))
with open(out / 'runs.jsonl', 'w') as rows:
    for r in range(rounds):
        if time.monotonic() > end:
            break
        for case in same:
            order = list(ARMS)
            rng.shuffle(order)
            for arm in order:
                got = []
                for _ in range(reps[case]):
                    shutil.rmtree(shm / 'out', ignore_errors=True)
                    got.append(call(arm, case, subprocess.DEVNULL))
                row = {k: sum(g[k] for g in got) / len(got) for k in ('wall', 'user', 'sys', 'faults')}
                rows.write(json.dumps(dict(r=r, case=case, arm=arm, rss=max(g['rss'] for g in got), **row)) + '\n')
        rows.flush()
        print('round', r, flush=True)
