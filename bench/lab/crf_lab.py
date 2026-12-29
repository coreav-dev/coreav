"""CRF comparison on A to E: quality (every CRF, one thread) and interleaved timing. crf_lab.py WORK BINS OUT GOP [quality|timing]"""
import json, os, random, statistics, subprocess, sys
from concurrent.futures import ThreadPoolExecutor
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parents[2] / 'scripts'))
import h264_x264_reference as ref  # noqa: E402

Q = (18, 20, 22, 23, 25, 26, 28, 31, 34, 37, 40)
TREE = ['--no-mbtree']
X = {'x-def': [], 'x-psnr': ['--tune', 'psnr'], 'x-def-notree': TREE, 'x-psnr-notree': ['--tune', 'psnr', *TREE],
     'x-psnr-flat': ['--tune', 'psnr', *TREE, '--qcomp', '1'], 'x-psnr-qp': ['--tune', 'psnr']}
N = ('n-crf', 'n-qp')


def argv(bins, arm, label, q, threads, gop, source, stream, recon):
    _, _, w, h, _ = ref.INPUTS[label]
    native, keyint = ref.GOPS[gop]
    if arm in N:
        call = [str(bins / 'native'), str(w), str(h), ('crf:' if arm == 'n-crf' else '') + str(q), str(ref.FRAMES), str(source),
                str(stream), str(recon), str(native), '1' if threads == '1' else '0']
    else:
        call = [str(bins / 'x264'), '--preset', 'medium', *X[arm], '--qp' if arm.endswith('-qp') else '--crf', str(q),
                *(['--keyint', str(keyint)] if keyint else []), *(['--threads', '1'] if threads == '1' else []),
                '--input-res', f'{w}x{h}', '--fps', '30', '--input-csp', 'i420', '--input-range', 'tv', '--range', 'tv',
                '--colorprim', 'bt709', '--transfer', 'bt709', '--colormatrix', 'bt709', '--frames', str(ref.FRAMES),
                '--no-progress', '-o', str(stream), str(source)]
    return (['taskset', '-c', '0'] if threads == '1' and recon == ref.UNREAD else []) + call


def cell(bins, work, gop, job):
    label, q, arm, threads = job
    _, _, w, h, _ = ref.INPUTS[label]
    d = work / 'c' / f'{label}-{q}-{arm}-{threads}'
    d.mkdir(parents=True)
    source, stream, recon, decoded = work / f'{label}.yuv', d / 's.h264', d / 'r.yuv', d / 'd.yuv'
    r = subprocess.run(argv(bins, arm, label, q, threads, gop, source, stream, recon), capture_output=True, text=True, timeout=1800)
    if r.returncode:
        raise SystemExit(f'{job}: {r.stderr[-400:]}')
    subprocess.run(ref.decode_command(bins / 'ffmpeg', stream, decoded), check=True, timeout=600)
    if arm in N and ref.digest(recon) != ref.digest(decoded):
        raise SystemExit(f'{job}: reconstruction differs from the oracle decode')
    out = dict(input=label, q=q, arm=arm, threads=threads, bytes=stream.stat().st_size, stream=ref.digest(stream),
               planes=ref.plane_errors(source, decoded, w, h),
               info=[l for l in r.stderr.splitlines() if 'frame ' in l and '[info]' in l])
    for f in (stream, recon, decoded):
        f.unlink(missing_ok=True)
    return out


def main():
    work, bins, out, gop, mode = Path(sys.argv[1]), Path(sys.argv[2]), Path(sys.argv[3]), sys.argv[4], sys.argv[5]
    out.mkdir(parents=True, exist_ok=True)
    (out / 'host.json').write_text(json.dumps(dict(ref.host(), gop=gop)))
    if mode == 'quality':
        jobs = [(l, q, a, t) for l in ref.INPUTS for q in Q for a in (*N, *X) for t in (('1', 'default') if a in ('n-crf', 'x-def', 'x-psnr') else ('1',))]
        with ThreadPoolExecutor(os.cpu_count()) as pool:
            cells = list(pool.map(lambda j: cell(bins, work, gop, j), jobs))
        (out / 'cells.json').write_text(json.dumps(cells))
        print(len(cells), 'cells')
        return
    order, rows, streams = random.Random(int(os.environ.get('SEED', '0'))), [], {}
    stream = work / 't.h264'
    arms = ['n-crf', 'n-qp', 'x-def', 'x-psnr', 'x-def-notree', 'x-psnr-notree']
    for label in ref.INPUTS:
        for q in (22, 28):
            for threads in ref.THREADS:
                for turn in range(11):
                    order.shuffle(arms)
                    for arm in arms:
                        stream.unlink(missing_ok=True)
                        call = ref.run(argv(bins, arm, label, q, threads, gop, work / f'{label}.yuv', stream, ref.UNREAD))
                        same = streams.setdefault((label, q, arm, threads), ref.produced(stream)) == ref.produced(stream)
                        rows.append(dict(input=label, q=q, arm=arm, threads=threads, warmup=turn == 0, wall=call['wall'],
                                         cpu=call['cpu'], same=same))
            print('timing', label, q, flush=True)
    (out / 'timing.json').write_text(json.dumps(rows))


if __name__ == '__main__':
    main()
