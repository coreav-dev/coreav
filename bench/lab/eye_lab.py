"""CRF scale against x264's default tuning on real clips: size, SSIM and VMAF.
eye_lab.py pick OUT | clip SPEC WORK BINS OUT  (SPEC: 'ref' or 'category:rank' in the salted order)"""
import hashlib, json, math, os, subprocess, sys
from concurrent.futures import ThreadPoolExecutor
from fractions import Fraction
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parents[2] / 'scripts'))
import h264_x264_reference as ref  # noqa: E402

QUOTA = {'phone': 5, 'camera': 4, 'web': 4, 'screen': 4, 'editor': 3}
OURS, THEIRS, FRAMES = range(14, 39), (18, 23, 28, 33), 300
CLEAN = {k: v for k, v in os.environ.items() if not k.startswith('R2_')}


def bucket():
    import boto3
    return boto3.client('s3', endpoint_url=os.environ['R2_ENDPOINT'], aws_access_key_id=os.environ['R2_ACCESS_KEY_ID'],
                        aws_secret_access_key=os.environ['R2_SECRET_ACCESS_KEY'], region_name='auto')


def order(client):
    files = json.loads(client.get_object(Bucket=os.environ['R2_BUCKET'], Key='corpus/v1/manifest.json')['Body'].read())['files']
    used = {spec[0] for spec in ref.INPUTS.values()}
    out = {}
    for category in QUOTA:
        out[category] = sorted(
            (e for e in files if e['set'] == 'real' and not e['holdout'] and e['category'] == category
             and e['size'] <= 250e6 and e['ext'] in ('mp4', 'mov', 'm4v', 'webm', 'mkv') and any(t.startswith('v:') for t in e['tags'])
             and not {'10bit+', 'encrypted', 'rotation', 'tkhd-transform'} & set(e['tags'])
             and e['sha256'] not in used and hashlib.sha256(e['key'].rsplit('/', 1)[-1].encode()).hexdigest() not in used),
            key=lambda e: hashlib.sha256(('coreav-crf-scale-1:' + e['sha256']).encode()).hexdigest())
    return out


def fetch(client, entry, path):
    client.download_file(os.environ['R2_BUCKET'], entry['key'], str(path))
    if ref.digest(path) != entry['sha256']:
        raise SystemExit('a clip does not match its identity')


def shape(ffprobe, path):
    """(width, height, rate, start) of a usable clip, or why it is not."""
    r = subprocess.run([str(ffprobe), '-v', 'error', '-select_streams', 'v:0', '-show_streams', '-show_format', '-of', 'json', str(path)],
                       capture_output=True, text=True, timeout=300, env=CLEAN)
    try:
        info = json.loads(r.stdout)
        s = info['streams'][0]
        rate, seconds = Fraction(s['avg_frame_rate']), float(info['format']['duration'])
        w, h = s['width'], s['height']
    except (KeyError, IndexError, ValueError, ZeroDivisionError):
        return 'no usable video'
    if s.get('pix_fmt') not in ('yuv420p', 'yuvj420p') or s.get('field_order', 'progressive') not in ('progressive', 'unknown'):
        return 'not progressive 8-bit 4:2:0'
    if s.get('color_transfer') in ('smpte2084', 'arib-std-b67') or min(w, h) < 320 or not 10 <= rate <= 61:
        return 'transfer, size or rate'
    fps = max(10, round(rate))
    if seconds * fps < FRAMES * 1.05:
        return 'too short'
    k = min(1, 1920 / w, 1080 / h)
    return (int(w * k) // 2 * 2, int(h * k) // 2 * 2, fps, max(0, min(seconds / 3, seconds - FRAMES / fps - .5)))


def pick(out):
    client, chosen, tmp = bucket(), [], Path(os.environ['RUNNER_TEMP']) / 'pick'
    for category, entries in order(client).items():
        keys, n = set(), 0
        for rank, entry in enumerate(entries):
            if n == QUOTA[category]:
                break
            if entry['device_key'] in keys:
                continue
            fetch(client, entry, tmp)
            found = shape(Path(os.environ['RUNNER_TEMP']) / 'bin/ffprobe', tmp)
            tmp.unlink()
            print(category, rank, found if isinstance(found, str) else f'{found[0]}x{found[1]} at {found[2]}', flush=True)
            if not isinstance(found, str):
                chosen.append(f'{category}:{rank}'); keys.add(entry['device_key']); n += 1
    Path(out).write_text('specs=' + json.dumps(['ref', *chosen]) + '\n')


def metrics(ffmpeg, decoded, source, w, h, fps, d):
    grow = h < 1080 and w * 1080 // h <= 2600
    size = f'{w * 1080 // h // 2 * 2}:1080:flags=bicubic'
    g = ('[0:v]split=3[a][b][c];[1:v]split=3[x][y][z];[a][x]ssim=stats_file=' + str(d / 'ssim.txt') + '[o1];'
         f'[b][y]libvmaf=log_fmt=json:log_path={d}/v.json:n_threads=4[o2];'
         + (f'[c]scale={size}[cc];[z]scale={size}[zz];[cc][zz]libvmaf=log_fmt=json:log_path={d}/u.json:n_threads=4[o3]' if grow
            else '[c][z]xpsnr[o3]'))
    raw = ['-f', 'rawvideo', '-pix_fmt', 'yuv420p', '-s', f'{w}x{h}', '-r', str(fps)]
    r = subprocess.run([str(ffmpeg), '-nostdin', '-v', 'error', *raw, '-i', str(decoded), *raw, '-i', str(source), '-lavfi', g,
                        *[a for o in ('o1', 'o2', 'o3') for a in ('-map', f'[{o}]', '-f', 'null', '-')]],
                       capture_output=True, text=True, timeout=3600, env=CLEAN)
    if r.returncode:
        raise SystemExit('metrics failed: ' + r.stderr[-600:])
    ss = [dict(p.split(':') for p in l.split()[:-1] if ':' in p) for l in (d / 'ssim.txt').read_text().splitlines()]
    ss = [(float(s['All']), float(s['Y'])) for s in ss]
    out = dict(ssim=sum(a for a, _ in ss) / len(ss), ssim_y=sum(b for _, b in ss) / len(ss), ssim_y_p5=sorted(b for _, b in ss)[len(ss) // 20])
    for name in ('v', 'u'):
        p = d / f'{name}.json'
        if p.exists():
            v = [f['metrics']['vmaf'] for f in json.loads(p.read_text())['frames']]
            out[{'v': 'vmaf', 'u': 'vmaf_1080'}[name]] = sum(v) / len(v)
            out[{'v': 'vmaf_p5', 'u': 'vmaf_1080_p5'}[name]] = sorted(v)[len(v) // 20]
            assert len(v) == len(ss)
            p.unlink()
    return out


def measure(name, bins, d, source, w, h, fps, frames):
    import numpy
    rows, stream, decoded = [], d / 's.h264', d / 'd.yuv'
    for side, q in [*(('x264', q) for q in THEIRS), *(('ours', q) for q in OURS)]:
        ref.fresh(stream, decoded)
        if side == 'ours':
            argv = [str(bins / 'native'), str(w), str(h), f'crf:{q}', str(frames), str(source), str(stream), '/dev/null', '250', '0']
        else:
            argv = [str(bins / 'x264'), '--preset', 'medium', '--crf', str(q), '--input-res', f'{w}x{h}', '--fps', str(fps),
                    '--input-csp', 'i420', '--input-range', 'tv', '--range', 'tv', '--frames', str(frames), '--no-progress',
                    '-o', str(stream), str(source)]
        r = subprocess.run(argv, capture_output=True, text=True, timeout=3600, env=CLEAN)
        if r.returncode:
            rows.append(dict(clip=name, side=side, q=q, refused=r.stderr[-200:])); continue
        subprocess.run(ref.decode_command(bins / 'ffmpeg', stream, decoded), check=True, timeout=1800, env=CLEAN)
        a, b = numpy.memmap(source, numpy.uint8, 'r'), numpy.memmap(decoded, numpy.uint8, 'r')
        if a.size != b.size:
            raise SystemExit(f'{name} {side} {q}: picture count differs')
        n, y, sse = w * h * 3 // 2, w * h, [0, 0]
        for i in range(frames):
            e = (a[i * n:(i + 1) * n].astype(numpy.int32) - b[i * n:(i + 1) * n]) ** 2
            sse[0] += int(e[:y].sum()); sse[1] += int(e[y:].sum())
        rows.append(dict(clip=name, side=side, q=q, bytes=stream.stat().st_size, w=w, h=h, fps=fps, frames=frames,
                         psnr_y=10 * math.log10(65025 * y * frames / max(1, sse[0])),
                         psnr_c=10 * math.log10(65025 * (n - y) * frames / max(1, sse[1])),
                         **metrics(bins / 'ffmpeg', decoded, source, w, h, fps, d)))
        print(name, side, q, flush=True)
    ref.fresh(stream, decoded)
    return rows


def clip(spec, work, bins, out):
    work, bins, out, rows = Path(work), Path(bins), Path(out), []
    out.mkdir(parents=True, exist_ok=True)
    if spec == 'ref':
        def one(label):
            _, _, w, h, _ = ref.INPUTS[label]
            d = work / f'd-{label}'; d.mkdir()
            return measure(label, bins, d, work / f'{label}.yuv', w, h, 30, ref.FRAMES)
        with ThreadPoolExecutor(2) as pool:
            rows = [r for part in pool.map(one, ref.INPUTS) for r in part]
    else:
        work.mkdir(parents=True, exist_ok=True)
        category, rank = spec.split(':')
        client = bucket()
        fetch(client, order(client)[category][int(rank)], work / 'original')
        w, h, fps, start = shape(bins / 'ffprobe', work / 'original')
        source = work / 'source.yuv'
        subprocess.run([str(bins / 'ffmpeg'), '-nostdin', '-v', 'error', '-ss', f'{start:.3f}', '-i', str(work / 'original'), '-an', '-sn', '-map', '0:v:0',
                        '-vf', f'fps={fps},scale={w}:{h}:flags=bicubic:out_range=tv,format=yuv420p', '-frames:v', str(FRAMES), '-f', 'rawvideo', str(source)],
                       check=True, timeout=1800, env=CLEAN)
        (work / 'original').unlink()
        frames = source.stat().st_size // (w * h * 3 // 2)
        if frames < 200 or source.stat().st_size % (w * h * 3 // 2):
            raise SystemExit(f'{spec}: {frames} pictures')
        rows = measure(spec, bins, work, source, w, h, fps, frames)
    (out / 'rows.json').write_text(json.dumps(rows))


if __name__ == '__main__':
    {'pick': pick, 'clip': clip}[sys.argv[1]](*sys.argv[2:])
