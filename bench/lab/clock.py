"""Where one-thread encoding time goes: samples of the CPU clock by function and, for leaf functions, by caller."""
import collections, json, subprocess, sys, time
from pathlib import Path

bins, work, out, gop = *map(Path, sys.argv[1:4]), sys.argv[4]
CELLS = {'A': (640, 480), 'B': (368, 800), 'C': (480, 416), 'D': (640, 368), 'E': (640, 368)}
host = subprocess.run('nproc; lscpu | grep -E "Model name|Thread|L3|Hypervisor"; perf --version', shell=True, capture_output=True, text=True).stdout
(out / 'host.txt').write_text(host)
print(host, flush=True)


def command(label, q, stream):
    w, h = CELLS[label]
    return ['taskset', '-c', '1', str(bins / 'native-ring'), str(w), str(h), str(q), '60', str(work / f'{label}.yuv'), stream, '/dev/null', gop, '1']


s = subprocess.run(['sudo', 'perf', 'stat', '-e', 'cycles:u,instructions:u,cache-misses:u', *command('E', 28, '/tmp/s')], capture_output=True, text=True)
(out / 'stat.txt').write_text(s.stdout + s.stderr)
print(s.stderr, flush=True)
result = {}
for label in CELLS:
    for q in (22, 28):
        leaf, pair, n = collections.Counter(), collections.Counter(), 0
        start = time.time()
        rounds = 0
        while time.time() - start < 45:
            rounds += 1
            subprocess.run(['sudo', 'perf', 'record', '-q', '-e', 'cpu-clock:u', '-F', '3989', '--call-graph', 'dwarf,512', '-o', '/tmp/p.data', '--',
                            *command(label, q, '/tmp/s')], check=True, stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
            text = subprocess.run(['sudo', 'perf', 'script', '-i', '/tmp/p.data', '--no-inline', '-F', 'ip,sym'], capture_output=True, text=True, errors='replace').stdout
            for sample in text.split('\n\n'):
                names = [line.split(None, 1)[1].strip() if len(line.split(None, 1)) > 1 else '?' for line in sample.splitlines() if line.strip()]
                if names:
                    n += 1
                    leaf[names[0]] += 1
                    pair[names[0] + ' <- ' + (names[1] if len(names) > 1 else '?')] += 1
        result[f'{label}{q}'] = dict(samples=n, rounds=rounds, leaf=leaf.most_common(200), pair=pair.most_common(400))
        print(label, q, rounds, n, [(k[:60], round(100 * v / n, 1)) for k, v in leaf.most_common(6)], flush=True)
        (out / 'clock.json').write_text(json.dumps(result))
