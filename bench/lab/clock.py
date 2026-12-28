"""Where one-thread encoding time goes, by function, and what the C library's copies cost."""
import collections, json, os, random, statistics, subprocess, sys
from pathlib import Path

bins, work, out, gop = *map(Path, sys.argv[1:4]), sys.argv[4]
CELLS = {'A': (640, 480), 'B': (368, 800), 'C': (480, 416), 'D': (640, 368), 'E': (640, 368)}
QPS = (22, 28)
host = subprocess.run('nproc; lscpu | grep -E "Model name|Thread|L3|Hypervisor"; ldd --version | head -1', shell=True, capture_output=True, text=True).stdout
(out / 'host.txt').write_text(host)
print(host, flush=True)


def command(name, label, q, stream):
    w, h = CELLS[label]
    return ['taskset', '-c', '1', str(bins / f'native-{name}'), str(w), str(h), str(q), '60', str(work / f'{label}.yuv'), stream, '/dev/null', gop, '1']


result = {}
for name in ('ring', 'musl'):
    for label in CELLS:
        for q in QPS:
            leaf, rounds = collections.Counter(), 12 if label in 'DE' else 24
            for _ in range(rounds):
                subprocess.run(['sudo', 'perf', 'record', '-q', '-e', 'cpu-clock:u', '-F', '3989', '-o', '/tmp/p.data', '--', *command(name, label, q, '/tmp/s')],
                               check=True, stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
                text = subprocess.run(['sudo', 'perf', 'script', '-i', '/tmp/p.data', '-F', 'comm,ip,sym'], capture_output=True, text=True, errors='replace').stdout
                for line in text.splitlines():
                    parts = line.split(None, 2)
                    if len(parts) == 3:
                        leaf[parts[2]] += 1
            n = sum(leaf.values())
            result[f'{name} {label}{q}'] = dict(samples=n, rounds=rounds, leaf=leaf.most_common(250))
            print(name, label, q, n // rounds, [(k[:50], round(100 * v / n, 1)) for k, v in leaf.most_common(5)], flush=True)
            (out / 'clock.json').write_text(json.dumps(result))

shim = Path('/tmp/copy.c')
shim.write_text(r'''
#include <stddef.h>
void *memcpy(void *d, const void *s, size_t n) {
    void *r = d; size_t w = n >> 3; n &= 7;
    __asm__ volatile("rep movsq" : "+D"(d), "+S"(s), "+c"(w) : : "memory");
    __asm__ volatile("rep movsb" : "+D"(d), "+S"(s), "+c"(n) : : "memory");
    return r;
}
void *memmove(void *d, const void *s, size_t n) {
    if ((size_t)((char *)d - (const char *)s) >= n) return memcpy(d, s, n);
    char *a = d; const char *b = s;
    while (n--) a[n] = b[n];
    return d;
}
''')
subprocess.run(['gcc', '-O2', '-fno-builtin', '-fno-tree-loop-distribute-patterns', '-shared', '-fPIC', '-o', '/tmp/copy.so', str(shim)], check=True)
ARMS = {
    'default': ('ring', {}),
    'again': ('ring', {}),
    'no erms': ('ring', {'GLIBC_TUNABLES': 'glibc.cpu.hwcaps=-ERMS,-FSRM,-AVX512F,-AVX512VL'}),
    'string copies': ('ring', {'LD_PRELOAD': '/tmp/copy.so'}),
    'musl': ('musl', {}),
}
T = collections.defaultdict(list)
for r in range(20):
    for label in CELLS:
        for q in QPS:
            names = list(ARMS)
            random.shuffle(names)
            for a in names:
                name, env = ARMS[a]
                p = subprocess.run(command(name, label, q, '/tmp/s2'), capture_output=True, text=True, check=True, env={**os.environ, **env})
                T[label + str(q), a].append(float(p.stdout.split()[0]))
for a in ARMS:
    v = {c: statistics.median(T[c, a]) / statistics.median(T[c, 'default']) for c, x in T if x == a}
    print(f'{a:14} mean {statistics.mean(v.values()):.4f}', {c: round(x, 3) for c, x in v.items()}, flush=True)
(out / 'arms.json').write_text(json.dumps([[*k, v] for k, v in T.items()]))
