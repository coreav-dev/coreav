"""Interleaved encode times of spin lengths, alone, oversubscribed and beside other work."""
import hashlib, json, os, random, subprocess, sys, time
from pathlib import Path

bins, work, out = map(Path, sys.argv[1:4])
CELLS = {'A': (640, 480), 'B': (368, 800), 'C': (480, 416), 'D': (640, 368), 'E': (640, 368)}
ARMS = {'base': ('base', None), 'pool': ('pool', None)}
MODES = {  # threads, encoders at once, busy loops, qps, arms, rounds
    't1': (1, 1, 0, (22, 28), tuple(ARMS), 10),
    't2': (2, 1, 0, (22, 28), tuple(ARMS), 15),
    't0': (0, 1, 0, (22, 28), tuple(ARMS), 25),
    'x4': (0, 4, 0, (22, 28), tuple(ARMS), 10),
}
(out / 'host.txt').write_text(subprocess.run('nproc; lscpu | grep -E "Model name|Thread|L3"', shell=True, capture_output=True, text=True).stdout)
print((out / 'host.txt').read_text(), flush=True)
want = {}
rng = random.Random(int.from_bytes(os.urandom(4), 'big'))
rows = open(out / 'runs.jsonl', 'w')
for r in range(25):
    for mode, (threads, copies, hogs, qps, arms, rounds) in MODES.items():
        if r >= rounds:
            continue
        busy = [subprocess.Popen(['sh', '-c', 'while :; do :; done']) for _ in range(hogs)]
        for label, (w, h) in CELLS.items():
            for q in qps:
                order = list(arms)
                rng.shuffle(order)
                for arm in order:
                    name, spins = ARMS[arm]
                    env = {**os.environ, **({} if spins is None else {'EXP_SPIN': spins})}
                    pin = ['taskset', '-c', '1'] if threads == 1 else []
                    start, before = time.perf_counter(), os.times()
                    ps = [subprocess.Popen([*pin, str(bins / f'native-{name}'), str(w), str(h), str(q), '60', str(work / f'{label}.yuv'),
                                            f'/tmp/o{i}.h264', f'/tmp/o{i}.yuv', '250', str(threads)], stdout=subprocess.PIPE, text=True, env=env)
                          for i in range(copies)]
                    secs = [float(p.communicate()[0]) for p in ps]
                    wall, after = time.perf_counter() - start, os.times()
                    assert not any(p.returncode for p in ps)
                    for i in range(copies):
                        d = hashlib.sha256(Path(f'/tmp/o{i}.h264').read_bytes()).hexdigest()
                        assert want.setdefault((label, q), d) == d, (label, q, arm, mode)
                    rows.write(json.dumps(dict(mode=mode, cell=f'{label}{q}', arm=arm, r=r, enc=sum(secs) / len(secs), wall=wall,
                                               cpu=after[2] + after[3] - before[2] - before[3])) + '\n')
        for p in busy:
            p.kill()
            p.wait()
    rows.flush()
    print('round', r, flush=True)
