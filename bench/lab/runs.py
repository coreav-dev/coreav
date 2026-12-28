"""What the 8x8 transform for inter blocks saves in the native encoder, from a prototype that writes it."""
import gzip, json, math, os, subprocess, sys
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
source = work / f'{label}.yuv'
INTERVAL = ref.GOPS[gop][0]
FRAMES = source.stat().st_size // (w * h * 3 // 2)
ARMS = json.loads((Path(__file__).parent / 'arms.json').read_text())


def encode(job):
    arm, q = job
    d = work / 'x' / f'{arm}-{q}'
    d.mkdir(parents=True, exist_ok=True)
    stream, decoded, recon, log = d / 's.h264', d / 'd.yuv', d / 'r.yuv', d / 'log'
    knobs = dict(ARMS[arm])
    name = knobs.pop('BIN')
    env = {**os.environ, **{f'EXP_{k}': str(v) for k, v in knobs.items()}}
    if arm == 'x8' and q in ref.QUALITY_QPS:
        env['EXP_LOG'] = str(log)
    r = subprocess.run([str(bins / f'native-{name}'), str(w), str(h), str(q), str(FRAMES), str(source), str(stream), str(recon), str(INTERVAL), '1'],
                       capture_output=True, text=True, env=env, timeout=3000)
    if r.returncode:
        raise SystemExit(f'{arm} {q}: {r.stderr[-400:]}')
    subprocess.run(ref.decode_command(bins / 'ffmpeg', stream, decoded), check=True, timeout=600)
    if ref.digest(recon) != ref.digest(decoded):
        raise SystemExit(f'{arm} {q}: reconstruction differs from the oracle decode')
    row = dict(arm=arm, q=q, clip='short', bytes=stream.stat().st_size, sha=ref.digest(stream), planes=ref.plane_errors(source, decoded, w, h))
    if log.exists():
        (out / f'log-{q}.csv.gz').write_bytes(gzip.compress(log.read_bytes(), 6))
    for f in (stream, decoded, recon, log):
        f.unlink(missing_ok=True)
    return row


with ThreadPoolExecutor(os.cpu_count()) as pool:
    cells = list(pool.map(encode, [(a, q) for q in range(20, 43, 2) for a in ARMS]))
(out / 'cells.json').write_text(json.dumps(dict(label=label, gop=gop, cells=cells)))

if gop == 'default':
    def count(job):
        arm, q = job
        d = work / 'c' / f'{arm}-{q}'
        d.mkdir(parents=True, exist_ok=True)
        cg = out / f'{arm}-{q}.cg'
        knobs = dict(ARMS[arm])
        name = knobs.pop('BIN')
        env = {**os.environ, **{f'EXP_{k}': str(v) for k, v in knobs.items()}}
        r = subprocess.run(['valgrind', '--tool=callgrind', f'--callgrind-out-file={cg}', str(bins / f'native-{name}'), str(w), str(h), str(q),
                            '30', str(source), str(d / 's'), '/dev/null', str(INTERVAL), '1'], capture_output=True, text=True, env=env)
        assert r.returncode == 0, r.stderr[-800:]
        n = int(r.stderr.split('Collected :')[1].split()[0])
        if arm == 'plain':
            (out / f'{arm}-{q}.tree.txt').write_text(subprocess.run(['callgrind_annotate', '--tree=calling', '--inclusive=yes', '--threshold=99.5', str(cg)],
                                                               capture_output=True, text=True).stdout)
        cg.unlink()
        return arm, q, n
    with ThreadPoolExecutor(os.cpu_count()) as pool:
        (out / 'ir.json').write_text(json.dumps(list(pool.map(count, [(a, q) for a in ARMS for q in (22, 28)]))))
