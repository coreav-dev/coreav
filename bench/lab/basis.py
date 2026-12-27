"""Distance to x264 medium when timed calls write the reconstruction (old) and when neither encoder does (new)."""
import json, os, random, subprocess, sys
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parents[2] / 'scripts'))
import h264_x264_reference as ref  # noqa: E402

bins, work, out, gop = Path(sys.argv[1]), Path(sys.argv[2]), Path(sys.argv[3]), sys.argv[4]
ARMS = {'old-main': 'file', 'new-main': '/dev/null', 'old-pr': 'file', 'new-pr': '/dev/null', 'x264-medium': None, 'x264-medium-avx2': None}
out.mkdir(parents=True, exist_ok=True)
rng, want = random.Random(int.from_bytes(os.urandom(4), 'big')), {}
rows = open(out / 'runs.jsonl', 'w')
(out / 'host.json').write_text(json.dumps(dict(ref.host(), gop=gop)))
for r in range(13):
    for label in ref.INPUTS:
        for q in ref.TIMING_QPS:
            for threads in ref.THREADS:
                order = list(ARMS)
                rng.shuffle(order)
                for arm in order:
                    name = arm if arm.startswith('x264') else 'native-' + arm
                    stream, recon = work / 't.h264', work / 't.rec' if ARMS[arm] == 'file' else Path('/dev/null')
                    ref.fresh(stream, work / 't.rec')
                    call = ref.run(ref.command(bins, name, label, q, threads, work / f'{label}.yuv', stream, recon, gop))
                    digest = ref.produced(stream)
                    if name.startswith('native-'):
                        assert want.setdefault((label, q), digest) == digest, (arm, label, q, threads)
                    if r:
                        rows.write(json.dumps(dict(arm=arm, input=label, q=q, threads=threads, r=r, wall=call['wall'], cpu=call['cpu'],
                                                   enc=ref.encode_seconds(name, call))) + '\n')
    rows.flush()
    print('round', r, flush=True)
