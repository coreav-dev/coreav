"""What the 8x8 transform and other missing tools save, counted with the x264 program limited to the native encoder's tools."""
import json, math, os, random, statistics, subprocess, sys, time
from concurrent.futures import ThreadPoolExecutor
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parents[2] / 'scripts'))
import h264_x264_reference as ref  # noqa: E402

mode, work, bins, (label, gop) = sys.argv[1], Path(sys.argv[2]), Path(sys.argv[3]), sys.argv[4].split('-')
_, _, w, h, _ = ref.INPUTS[label]
ref.INPUTS = {label: ref.INPUTS[label]}
if mode == 'prepare':
    from types import SimpleNamespace
    ref.prepare(SimpleNamespace(work=work, oracle_bin=bins))
    raise SystemExit

out = Path(sys.argv[5])
out.mkdir(parents=True, exist_ok=True)


def limited(parts='p8x8,i4x4', *more, dct=False, tree=False, wp='0'):
    return ['--ref', '4', *([] if dct else ['--no-8x8dct']), '--weightp', wp, '--no-weightb', '--partitions', parts, '--direct', 'spatial',
            *([] if tree else ['--no-mbtree']), '--qp', '{q}', '--pbratio', '1.78', *more]


B8 = 'p8x8,b8x8,i4x4'
ARMS = dict(
    native=None,
    lim=limited(),
    t8=limited(dct=True),
    b8=limited(B8),
    b8t8=limited(B8, dct=True),
    limt0=limited('p8x8,i4x4', '--trellis', '0'),
    t8t0=limited('p8x8,i4x4', '--trellis', '0', dct=True),
    b8t0=limited(B8, '--trellis', '0'),
    b8t8t0=limited(B8, '--trellis', '0', dct=True),
    s6=limited('p8x8,i4x4', '--subme', '6'),
    b8s6=limited(B8, '--subme', '6'),
    b8t8s6=limited(B8, '--subme', '6', dct=True),
)
TIMED = ('native', 'lim', 't8', 'b8', 'b8t8', 'limt0', 't8t0', 'b8t0', 'b8t8t0')
source = work / f'{label}.yuv'


def argv(arm, q, threads, stream, recon):
    if ARMS[arm] is None:
        return ref.command(bins, 'native-base', label, q, threads, source, stream, recon, gop)
    line = ref.command(bins, 'x264-medium-psnr', label, q, threads, source, stream, recon, gop)
    at = line.index('--input-res')
    line[at:at] = [a.replace('{q}', str(q)) for a in ARMS[arm]]
    if '--qp' in ARMS[arm]:
        i = line.index('--crf')
        del line[i:i + 2]
    return line


def quality(job):
    arm, q = job
    d = work / 'x' / f'{arm}-{q}'
    d.mkdir(parents=True, exist_ok=True)
    stream, decoded, recon = d / 's.h264', d / 'd.yuv', d / 'r.yuv'
    line = argv(arm, q, '1', stream, recon)
    line = line[3:] if line[0] == 'taskset' else line
    r = subprocess.run(line, capture_output=True, text=True, timeout=1800)
    if r.returncode:
        raise SystemExit(f'{arm} {q}: {r.stderr[-400:]}')
    subprocess.run(ref.decode_command(bins / 'ffmpeg', stream, decoded), check=True, timeout=600)
    if ARMS[arm] is None and ref.digest(recon) != ref.digest(decoded):
        raise SystemExit(f'{arm} {q}: reconstruction differs from the oracle decode')
    row = dict(arm=arm, q=q, clip='short', bytes=stream.stat().st_size, planes=ref.plane_errors(source, decoded, w, h),
               info=[l for l in r.stderr.splitlines() if '[info]' in l])
    for f in (stream, decoded, recon):
        f.unlink(missing_ok=True)
    return row


with ThreadPoolExecutor(os.cpu_count()) as pool:
    cells = list(pool.map(quality, [(a, q) for q in range(20, 43, 2) for a in ARMS]))
(out / 'cells.json').write_text(json.dumps(dict(label=label, gop=gop, arms=ARMS, cells=cells)))
print('quality done', flush=True)

rng, rows = random.Random(int.from_bytes(os.urandom(4), 'big')), []
for r in range(11):
    for threads in ref.THREADS:
        for q in ref.TIMING_QPS:
            order = list(TIMED)
            rng.shuffle(order)
            for arm in order:
                name = 'native-base' if ARMS[arm] is None else 'x264-medium-psnr'
                call = ref.run(argv(arm, q, threads, work / 't.h264', work / 't.yuv'))
                if r:
                    rows.append(dict(arm=arm, q=q, threads=threads, r=r, wall=call['wall'], cpu=call['cpu'], enc=ref.encode_seconds(name, call)))
(out / 'times.json').write_text(json.dumps(dict(label=label, gop=gop, host=ref.host(), rows=rows)))
for threads in ref.THREADS:
    for arm in TIMED:
        print(threads, arm, round(statistics.median(x['enc'] for x in rows if x['arm'] == arm and x['threads'] == threads), 4))
