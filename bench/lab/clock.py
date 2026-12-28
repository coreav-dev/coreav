"""What the memmove samples without a caller are: where in the code, when in the run, and whether another memmove changes the time."""
import collections, json, os, random, re, statistics, subprocess, sys
from pathlib import Path

bins, work, out, gop = *map(Path, sys.argv[1:4]), sys.argv[4]
CELLS = {'A': (640, 480), 'B': (368, 800), 'C': (480, 416), 'D': (640, 368), 'E': (640, 368)}
host = subprocess.run('nproc; lscpu | grep -E "Model name|Thread|L3|Hypervisor"; ldd --version | head -1', shell=True, capture_output=True, text=True).stdout
(out / 'host.txt').write_text(host)
print(host, flush=True)


def command(label, q, stream):
    w, h = CELLS[label]
    return ['taskset', '-c', '1', str(bins / 'native-ring'), str(w), str(h), str(q), '60', str(work / f'{label}.yuv'), stream, '/dev/null', gop, '1']


result = {}
for label, q in (('E', 22), ('E', 28), ('B', 28), ('A', 22)):
    rows = collections.Counter()
    when = collections.Counter()
    comms = collections.Counter()
    n = 0
    for _ in range(12):
        subprocess.run(['sudo', 'perf', 'record', '-q', '-e', 'cpu-clock:u', '-F', '3989', '--call-graph', 'dwarf,512', '-o', '/tmp/p.data', '--',
                        *command(label, q, '/tmp/s')], check=True, stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
        text = subprocess.run(['sudo', 'perf', 'script', '-i', '/tmp/p.data', '--no-inline', '-F', 'comm,time,ip,sym,symoff,dso'],
                              capture_output=True, text=True, errors='replace').stdout
        samples = [s.splitlines() for s in text.split('\n\n') if s.strip()]
        times = [float(re.search(r'(\d+\.\d+):', s[0])[1]) for s in samples]
        t0, t1 = min(times), max(times)
        for s, t in zip(samples, times):
            n += 1
            comms[s[0].split()[0]] += 1
            frames = [f.strip() for f in s[1:]]
            kind = 'alone' if len(frames) == 1 else 'called'
            leaf = frames[0].split(None, 1)[1] if frames else 'none'
            if 'memmove' in leaf:
                rows[kind + ' ' + leaf] += 1
                when[kind, int(20 * (t - t0) / (t1 - t0 + 1e-9))] += 1
            elif kind == 'alone':
                rows['alone other ' + re.sub(r'\+0x\w+', '', leaf)] += 1
    result[f'{label}{q}'] = dict(samples=n, comms=comms.most_common(5), rows=rows.most_common(60), when=sorted((k[0], k[1], v) for k, v in when.items()))
    print(label, q, n, comms.most_common(5), rows.most_common(25), flush=True)
    print('   when', sorted((k[0], k[1], v) for k, v in when.items()), flush=True)
    (out / 'alone.json').write_text(json.dumps(result))
subprocess.run(f'objdump -d --no-show-raw-insn $(ldd {bins}/native-ring | grep -o "/.*libc.so.6") | grep -c . ; gdb --version | head -1', shell=True)
ARMS = {
    'default': {},
    'again': {},
    'no rep movsb': {'GLIBC_TUNABLES': 'glibc.cpu.x86_rep_movsb_threshold=100000000'},
    'no avx512': {'GLIBC_TUNABLES': 'glibc.cpu.hwcaps=-AVX512F,-AVX512VL'},
    'no erms': {'GLIBC_TUNABLES': 'glibc.cpu.hwcaps=-ERMS,-FSRM,-AVX512F,-AVX512VL'},
}
T = collections.defaultdict(list)
for r in range(20):
    for label, q in (('A', 22), ('A', 28), ('B', 22), ('B', 28), ('C', 22), ('C', 28), ('D', 22), ('D', 28), ('E', 22), ('E', 28)):
        names = list(ARMS)
        random.shuffle(names)
        for a in names:
            p = subprocess.run(command(label, q, '/tmp/s2'), capture_output=True, text=True, check=True, env={**os.environ, **ARMS[a]})
            T[label + str(q), a].append(float(p.stdout.split()[0]))
for a in ARMS:
    v = {c: statistics.median(T[c, a]) / statistics.median(T[c, 'default']) for c, x in T if x == a}
    print(f'{a:14} mean {statistics.mean(v.values()):.4f}', {c: round(x, 3) for c, x in v.items()}, flush=True)
(out / 'tunables.json').write_text(json.dumps([[*k, v] for k, v in T.items()]))
