"""Ceiling of the B-picture run length choice: fixed runs, other ratios, and a searched plan."""
import json, math, os, subprocess, sys
from concurrent.futures import ThreadPoolExecutor
from itertools import product
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parents[2] / 'scripts'))
import h264_x264_reference as ref  # noqa: E402

mode, work, bins, (label, gop) = sys.argv[1], Path(sys.argv[2]), Path(sys.argv[3]), sys.argv[4].split('-')
_, _, w, h, _ = ref.INPUTS[label]
SIZE = w * h * 3 // 2
ref.INPUTS = {label: ref.INPUTS[label]}
if mode == 'prepare':
    from types import SimpleNamespace
    digest = ref.digest
    args = SimpleNamespace(work=work / 'long', oracle_bin=bins)
    ref.FRAMES = 300
    real = ref.INPUTS[label][4]
    ref.digest = lambda p: real if p.suffix == '.yuv' else digest(p)
    ref.prepare(args)
    data = (work / 'long' / f'{label}.yuv').read_bytes()
    (work / f'{label}.yuv').write_bytes(data[:60 * SIZE])
    assert digest(work / f'{label}.yuv') == real, 'the first sixty pictures are the reference input'
    print('pictures', len(data) / SIZE)
    raise SystemExit

import numpy  # noqa: E402

out = Path(sys.argv[5])
INTERVAL = ref.GOPS[gop][0]
CUTS = dict(y=(0, w * h), u=(w * h, w * h * 5 // 4), v=(w * h * 5 // 4, SIZE))
def arm(p=0, b=0, cp=2, cb=2, a=0):
    return dict(BIN='knob', P=p, B=b, CP=cp, CB=cb, A=a)


ARMS = {n: dict(BIN='knob', K=128, A=400, D=50, I=i) for n, i in dict(base=0, i0=1, i1=2, i2=3).items()}
CLIPS = os.environ.get('CLIPS', 'short').split()


TOOK = {}


def errors(source, decoded, frames):
    """Squared error of each plane."""
    sse = dict.fromkeys('yuv', 0)
    a, b = (numpy.memmap(p, dtype=numpy.uint8, mode='r')[:frames * SIZE].reshape(-1, SIZE) for p in (source, decoded))
    if a.shape != b.shape or len(a) != frames:
        raise RuntimeError(f'{decoded}: {b.shape} against {a.shape}')
    for x, y in zip(a, b):
        for plane, (start, end) in CUTS.items():
            d = x[start:end].astype(numpy.int16) - y[start:end]
            sse[plane] += int(numpy.einsum('i,i->', d, d, dtype=numpy.int64))
    return sse


def psnr(sse, frames):
    return {p: 10 * math.log10(255 * 255 * frames * (CUTS[p][1] - CUTS[p][0]) / v) if v else None for p, v in sse.items()}


def encode(tag, source, frames, q, knobs, check=False):
    """Stream bytes and squared errors of one encode."""
    d = work / 'x' / tag
    d.mkdir(parents=True, exist_ok=True)
    stream, decoded, recon = d / 's.h264', d / 'd.yuv', d / 'r.yuv'
    env = dict(os.environ)
    if knobs is None:
        ref.FRAMES = frames
        argv = ref.command(bins, 'x264-medium-psnr', label, q, 'default', source, stream, recon, gop)
        at = argv.index('--input-res')
        argv[at:at] = ['--threads', '1']
    else:
        env.update({f'EXP_{k}': str(v) for k, v in knobs.items()})
        argv = [str(bins / f"native-{knobs['BIN']}"), str(w), str(h), str(q), str(frames), str(source), str(stream), str(recon), str(INTERVAL), '1']
    import resource, time
    began = time.perf_counter()
    r = subprocess.run(argv, capture_output=True, text=True, env=env, timeout=3000)
    took = time.perf_counter() - began
    if r.returncode:
        raise SystemExit(f'{tag}: {r.stderr[-400:]}')
    if check or knobs is None:
        subprocess.run(ref.decode_command(bins / 'ffmpeg', stream, decoded), check=True, timeout=600)
        if knobs is not None and ref.digest(recon) != ref.digest(decoded):
            raise SystemExit(f'{tag}: reconstruction differs from the oracle decode')
    result = stream.stat().st_size, errors(source, decoded if knobs is None else recon, frames)
    TOOK[tag] = took
    for f in (stream, decoded, recon):
        f.unlink(missing_ok=True)
    return result


def cell(arm, q, clip, frames, result, **more):
    size, sse = result
    return dict(arm=arm, q=q, clip=clip, frames=frames, bytes=size, planes={p: dict(sse=sse[p], psnr=v) for p, v in psnr(sse, frames).items()}, **more)


def plans(length):
    """Every way to cut `length` pictures into runs of up to three B pictures and a reference picture."""
    return [''.join(p) for p in product('BP', repeat=length) if p[-1] == 'P' and 'BBBB' not in ''.join(p)]


def search(job):
    """Chooses runs one at a time by the cost of the next eight pictures, in weighted dB along main's own curve."""
    q, source, frames, near = job
    (size0, sse0), (size1, sse1) = near
    dq = sum(k * (psnr(sse0, 1)[p] - psnr(sse1, 1)[p]) for p, k in (('y', .75), ('u', .125), ('v', .125)))
    slope = dq / (size0 - size1)
    base = {p: math.sqrt(sse0[p] * sse1[p]) for p in 'yuv'}

    def cost(result):
        size, sse = result
        return sum(k * 10 / math.log(10) * sse[p] / base[p] for p, k in (('y', .75), ('u', .125), ('v', .125))) + slope * size

    plan, table, seen = 'P', [], {}
    while len(plan) < frames:
        left = frames - len(plan)
        heads = plans(min(4, left))
        tails = [''] if left <= 4 else [t[:left - 4] for t in ('PPPP', 'BPBP', 'BBBP')]
        trial = {}
        for head in heads:
            for tail in dict.fromkeys(tails):
                full = plan + head + tail
                if full not in seen:
                    seen[full] = cost(encode(f'search-{q}', source, len(full), q, dict(PLAN=full)))
                trial[head] = min(trial.get(head, math.inf), seen[full])
        best = min(trial, key=trial.get)
        table.append(dict(at=len(plan), cost=trial))
        plan += best[:best.index('P') + 1]
    return cell('best', q, 'short', frames, encode(f'search-{q}', source, frames, q, dict(PLAN=plan), True), plan=plan, table=table)


out.mkdir(parents=True, exist_ok=True)
cells = []


def save():
    (out / 'cells.json').write_text(json.dumps(dict(label=label, gop=gop, cells=cells, took=TOOK)))


with ThreadPoolExecutor(os.cpu_count()) as pool:
    for clip, source in (('short', work / f'{label}.yuv'), ('long', work / 'long' / f'{label}.yuv')):
        frames = source.stat().st_size // SIZE
        if clip not in CLIPS or clip == 'long' and frames <= 60:
            continue
        ref.FRAMES = frames
        jobs = [(a, q) for q in range(20, 43, 2) for a in ARMS]
        cells += pool.map(lambda j: cell(*j, clip, frames, encode(f'{clip}-{j[0]}-{j[1]}', source, frames, j[1], ARMS[j[0]], True)), jobs)
        save()


def features(source, frames):
    """Quarter-resolution costs of each picture: intra, from 1 to 4 pictures back, and between two pictures."""
    W, H = w // 16 * 4, h // 16 * 4
    data = numpy.memmap(source, dtype=numpy.uint8, mode='r')[:frames * SIZE].reshape(-1, SIZE)
    low = [d[:w * h].reshape(h, w)[:H * 4, :W * 4].reshape(H, 4, W, 4).astype(numpy.uint32).sum((1, 3)) + 8 >> 4 for d in data]
    low = [x.astype(numpy.int16) for x in low]
    blocks = lambda x: x.reshape(H // 4, 4, W // 4, 4).sum((1, 3))
    R = 12

    def match(cur, other):
        pad = numpy.pad(other, R, mode='edge')
        best, pred = blocks(abs(cur - other)), other.copy()
        for dy in range(-R, R + 1):
            for dx in range(-R, R + 1):
                moved = pad[R + dy:R + dy + H, R + dx:R + dx + W]
                cost = blocks(abs(cur - moved))
                better = cost < best
                if better.any():
                    best = numpy.where(better, cost, best)
                    pred = numpy.where(numpy.kron(better, numpy.ones((4, 4), bool)), moved, pred)
        return best, pred

    def one(i):
        cur = low[i]
        intra = blocks(abs(cur - numpy.kron((blocks(cur) + 8) // 16, numpy.ones((4, 4), numpy.int16))))
        back = {d: match(cur, low[i - d]) for d in range(1, 5) if i >= d}
        ahead = {d: match(cur, low[i + d]) for d in range(1, 4) if i + d < len(low)}
        row = dict(intra=int(intra.sum()), zero={d: int(abs(cur - low[i - d]).sum()) for d in back})
        row['p'] = {d: [int(c.sum()), int(numpy.minimum(c, intra).sum()), int((c > intra).sum())] for d, (c, _) in back.items()}
        row['b'] = {}
        for a in range(1, 4):
            for b in range(1, 5 - a):
                if a in back and b in ahead:
                    mean = blocks(abs(cur - (back[a][1] + ahead[b][1] + 1) // 2))
                    row['b'][f'{a}{b}'] = int(numpy.minimum(numpy.minimum(mean, intra), numpy.minimum(back[a][0], ahead[b][0])).sum())
        return row

    with ThreadPoolExecutor(os.cpu_count()) as pool:
        return dict(blocks=W * H // 16, rows=list(pool.map(one, range(len(low)))))


def changes(source, frames):
    """Mean luma and, one to eight pictures after each of the first 40, the matched cost over the flat cost."""
    W, H = w // 16 * 4, h // 16 * 4
    data = numpy.memmap(source, dtype=numpy.uint8, mode='r')[:frames * SIZE].reshape(-1, SIZE)
    low = [d[:w * h].reshape(h, w)[:H * 4, :W * 4].reshape(H, 4, W, 4).astype(numpy.float64).mean((1, 3)) for d in data[:frames]]
    blocks = lambda x: x.reshape(H // 4, 4, W // 4, 4).sum((1, 3))
    rows = []
    for i in range(0, min(40, frames)):
        cur = low[i]
        flat = blocks(abs(cur - numpy.kron(blocks(cur) / 16, numpy.ones((4, 4))))).sum()
        row = dict(at=i, flat=float(flat / (W * H)), mean=float(cur.mean()))
        for d in (1, 4, 8) if i in (0, 32) else (1,):
            if i + d >= len(low):
                continue
            R, best = 3, None
            pad = numpy.pad(cur, R, mode='edge')
            for dy in range(-R, R + 1):
                for dx in range(-R, R + 1):
                    c = blocks(abs(low[i + d] - pad[R + dy:R + dy + H, R + dx:R + dx + W]))
                    best = c if best is None else numpy.minimum(best, c)
            row[f'ch{d}'] = float(best.sum() / (flat + 1))
            row[f'br{d}'] = float(abs(low[i + d].mean() - cur.mean()))
        rows.append(row)
    return rows


(out / 'changes.json').write_text(json.dumps(dict(label=label, gop=gop, rows=changes(work / f'{label}.yuv', (work / f'{label}.yuv').stat().st_size // SIZE))))
