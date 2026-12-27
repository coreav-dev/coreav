"""Whole `coreav ffmpeg -c:v libx264` commands: two builds of coreav and the pinned FFmpeg, interleaved."""
import hashlib, json, os, random, subprocess, sys, time
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parents[2] / 'scripts'))
import h264_x264_reference as ref  # noqa: E402

bins, work, out = Path(sys.argv[1]), Path(sys.argv[2]), Path(sys.argv[3])
out.mkdir(parents=True, exist_ok=True)
(out / 'host.json').write_text(json.dumps(ref.host()))
ENV = {'PATH': '/usr/bin:/bin', 'HOME': str(work)}
for label in ref.INPUTS:
    _, _, w, h, _ = ref.INPUTS[label]
    subprocess.run([str(bins / 'ffmpeg'), '-v', 'error', '-y', '-f', 'rawvideo', '-pix_fmt', 'yuv420p', '-s', f'{w}x{h}', '-r', '30',
                    '-i', str(work / f'{label}.yuv'), '-c:v', 'libx264', '-preset', 'medium', '-crf', '12', str(work / f'{label}.mp4')], check=True)
ARMS = ('main', 'pr', 'ffmpeg')
rng, want = random.Random(int.from_bytes(os.urandom(4), 'big')), {}
rows = open(out / 'runs.jsonl', 'w')
for r in range(13):
    for label in ref.INPUTS:
        for q in ref.TIMING_QPS:
            for gop in (250, 32):
                for threads in ('1', 'default'):
                    order = list(ARMS)
                    rng.shuffle(order)
                    for arm in order:
                        target = work / 'out.mp4'
                        target.unlink(missing_ok=True)
                        argv = [str(bins / 'ffmpeg')] if arm == 'ffmpeg' else [str(bins / f'coreav-{arm}'), '--native-h264-encoder', 'ffmpeg']
                        argv += ['-y', '-i', str(work / f'{label}.mp4'), '-c:v', 'libx264', '-crf', str(q), '-g', str(gop)]
                        if threads == '1':
                            argv = ['taskset', '-c', '0', *argv, '-threads', '1']
                        start = time.perf_counter()
                        done = subprocess.run([*argv, str(target)], env=ENV, stdin=subprocess.DEVNULL, capture_output=True)
                        wall = time.perf_counter() - start
                        assert done.returncode == 0, (argv, done.stderr[-2000:])
                        data = target.read_bytes()
                        if arm != 'ffmpeg':
                            assert b'x264 - core' not in data, argv
                            digest = hashlib.sha256(data).hexdigest()
                            assert want.setdefault((label, q, gop), digest) == digest, argv
                        if r:
                            rows.write(json.dumps(dict(arm=arm, input=label, q=q, gop=gop, threads=threads, r=r, wall=wall, bytes=len(data))) + '\n')
    rows.flush()
    print('round', r, flush=True)
