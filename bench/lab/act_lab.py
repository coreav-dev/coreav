"""Lab only: the CRF activity pass before and after. act_lab.py WORK BINS OUT GOP SEED"""
import json, random, statistics as st, subprocess, sys
from pathlib import Path
sys.path.insert(0, str(Path(__file__).resolve().parents[2] / 'scripts'))
import h264_x264_reference as ref  # noqa: E402

work, bins, out, gop, seed = Path(sys.argv[1]), Path(sys.argv[2]), Path(sys.argv[3]), sys.argv[4], int(sys.argv[5])
out.mkdir(parents=True, exist_ok=True)
ARMS = ('base', 'new', 'coded', 'base-musl', 'new-musl', 'x264-medium')
stream = work / 's.h264'


def argv(arm, label, q, threads):
    if arm.startswith('x264'):
        return ref.command(bins, arm, label, q, threads, work / f'{label}.yuv', stream, ref.UNREAD, gop)
    call = ref.command(bins, 'native-candidate-crf', label, q, threads, work / f'{label}.yuv', stream, ref.UNREAD, gop)
    return [str(bins / f'native-{arm}') if a.endswith('/native-candidate') else a for a in call]


def call(arm, label, q, threads):
    ref.fresh(stream)
    r = ref.run(argv(arm, label, q, threads))
    return r, ref.produced(stream)


if seed == 1:
    same = 0
    for label in ref.INPUTS:
        for q in range(10, 52):
            for threads in ref.THREADS:
                a, b = call('base', label, q, threads)[1], call('new', label, q, threads)[1]
                if not a == b == call('coded', label, q, threads)[1]:
                    raise SystemExit(f'{label} CRF {q} {threads}: the stream changed')
                same += 1
    print(same, 'streams identical', flush=True)
    (out / 'streams.txt').write_text(f'{same} identical\n')
order, rows = random.Random(seed), []
for label in ref.INPUTS:
    for q in ref.TIMING_QPS:
        for threads in ref.THREADS:
            for round_ in range(11):
                arms = list(ARMS)
                order.shuffle(arms)
                for arm in arms:
                    r, _ = call(arm, label, q, threads)
                    if round_:
                        rows.append(dict(input=label, q=q, threads=threads, arm=arm, wall=r['wall'],
                                         ns=None if arm.startswith('x264') else int(r['stdout'].split()[1])))
(out / 'rows.json').write_text(json.dumps(dict(host=ref.host(), gop=gop, rows=rows)))
