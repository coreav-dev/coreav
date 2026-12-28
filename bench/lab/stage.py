"""Where encoding time goes, by call stack, at one and default threads, and what x264 medium spends as its tools are switched off one after another."""
import bisect, collections, functools, gzip, hashlib, json, os, random, re, struct, subprocess, sys
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parents[2] / 'scripts'))
import h264_x264_reference as ref  # noqa: E402

bins, work, out, gop = *map(Path, sys.argv[1:4]), sys.argv[4]
CELLS = [(label, q) for label in ref.INPUTS for q in ref.TIMING_QPS]
RATE = 3989
run = lambda *a, **k: subprocess.run(a, capture_output=True, text=True, errors='replace', **k).stdout
host = run('sh', '-c', 'nproc; lscpu | grep -E "Model name|Thread|L3|Hypervisor"; ldd --version | head -1')
(out / 'host.txt').write_text(host)
print(host, flush=True)

STEPS = [
    ('trellis', ['--trellis', '0']),
    ('rd', ['--subme', '5']),
    ('subpel', ['--subme', '1']),
    ('partitions', ['--partitions', 'none', '--no-8x8dct']),
    ('refs', ['--ref', '1', '--no-mixed-refs']),
    ('search', ['--me', 'dia']),
    ('lookahead', ['--no-mbtree', '--rc-lookahead', '0', '--b-adapt', '0', '--weightp', '0', '--no-weightb', '--aq-mode', '0', '--no-scenecut']),
    ('cabac', ['--no-cabac']),
    ('deblock', ['--no-deblock']),
]
ARMS = {'native': None, 'native-fp': None, 'medium': [], 'medium-avx2': []}
options = []
for name, more in STEPS:
    options = options + more
    ARMS['-' + name] = options
stream = work / 't.h264'


def argv(arm, label, q, threads):
    source = work / f'{label}.yuv'
    if ARMS[arm] is None:
        return ref.command(bins, arm if arm != 'native' else 'native-stage', label, q, threads, source, stream, Path('/dev/null'), gop)
    line = ref.command(bins, 'x264-medium-avx2' if arm == 'medium-avx2' else 'x264-medium', label, q, threads, source, stream, Path('/dev/null'), gop)
    at = line.index('--input-res')
    line[at:at] = ARMS[arm]
    return line


@functools.cache
def loads(path):
    return [(int(m[1], 16), int(m[2], 16), int(m[3], 16)) for m in re.finditer(r'LOAD\s+0x(\w+)\s+0x(\w+)\s+0x\w+\s+0x(\w+)', run('readelf', '-lW', path))]


def vaddr(path, offset):
    for o, v, size in loads(path):
        if o <= offset < o + size:
            return offset - o + v


@functools.cache
def symbols(path):
    text = run('nm', '-D', '--defined-only', path)
    rows = sorted((int(p[0], 16), p[2]) for p in (l.split(None, 2) for l in text.splitlines()) if len(p) == 3 and p[1] in 'tTwWiu')
    return [a for a, _ in rows], [n for _, n in rows]


def chains(data, binary):
    """Yields each sample's stack, innermost first: addresses in the encoder's binary, or names of other files' symbols."""
    raw = memoryview(Path(data).read_bytes())
    assert bytes(raw[:8]) == b'PERFILE2'
    attrs, _, start, size = struct.unpack_from('<4Q', raw, 24)
    kind, = struct.unpack_from('<Q', raw, attrs + 24)
    assert kind & 1 << 5, hex(kind)
    maps = []

    @functools.lru_cache(1 << 16)
    def place(ip, seen):
        for lo, hi, off, name in reversed(maps):
            if lo <= ip < hi:
                if not name.startswith('/'):
                    return name
                address = vaddr(name, ip - lo + off)
                if name == binary:
                    return address
                a, n = symbols(name)
                i = bisect.bisect_right(a, address or 0) - 1
                return Path(name).name + ':' + (n[i] if i >= 0 else '?')
        return '?'
    at, end = start, start + size
    while at < end:  # the buffers of several CPUs are not in order, so the maps come first
        t, _, n = struct.unpack_from('<IHH', raw, at)
        if t == 10:
            lo, ln, off = struct.unpack_from('<3Q', raw, at + 16)
            maps.append((lo, lo + ln, off, bytes(raw[at + 72:at + n]).split(b'\0')[0].decode()))
        at += n
    at = start
    while at < end:
        t, _, n = struct.unpack_from('<IHH', raw, at)
        if t == 9:
            p = at + 8 + (8 if kind & 1 << 16 else 0)
            for bit in (0, 1, 2, 3, 6, 9, 7, 8):
                p += 8 if kind & 1 << bit else 0
            assert not kind & 1 << 4
            count, = struct.unpack_from('<Q', raw, p)
            ips = [ip for ip in struct.unpack_from(f'<{count}Q', raw, p + 8) if ip < 0xfffffffffffff000]
            yield tuple(place(ip - (i > 0), len(maps)) for i, ip in enumerate(ips))
        at += n


def digest():
    return hashlib.sha256(stream.read_bytes()).hexdigest()


want, stacks, rounds = {}, collections.defaultdict(collections.Counter), 8
for threads in ref.THREADS:
    for label, q in CELLS:
        for _ in range(rounds):
            subprocess.run(['sudo', 'perf', 'record', '-q', '-e', 'cpu-clock:u', '-F', str(RATE), '--call-graph', 'fp', '-o', '/tmp/p.data', '--',
                            *argv('native-fp', label, q, threads)], check=True, stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
            subprocess.run(['sudo', 'chmod', 'a+r', '/tmp/p.data', str(stream)], check=True)
            assert want.setdefault((label, q), digest()) == digest(), (label, q, threads)
            stacks[f'{threads} {label}{q}'].update(chains('/tmp/p.data', str(bins / 'native-fp')))
            subprocess.run(['sudo', 'rm', '-f', str(stream)], check=True)
        c = stacks[f'{threads} {label}{q}']
        lost = sum(n for k, n in c.items() if k and k[0] == '?') / sum(c.values())
        assert lost < .02, lost
        print(threads, label, q, sum(c.values()), 'samples', len(c), 'stacks, mean depth', round(sum(len(k) * v for k, v in c.items()) / sum(c.values()), 1), flush=True)
places = sorted({a for c in stacks.values() for k in c for a in k if isinstance(a, int)})
text = subprocess.run(['addr2line', '-a', '-i', '-f', '-C', '-e', str(bins / 'native-fp')], input='\n'.join(map(hex, places)), capture_output=True, text=True, check=True).stdout.splitlines()
frames, current, i = {}, None, 0
while i < len(text):
    if re.fullmatch(r'0x[0-9a-f]{16}', text[i]):
        current = frames.setdefault(int(text[i], 16), [])
        i += 1
    else:
        current.append((re.sub(r'::h[0-9a-f]{16}$', '', text[i]), '/'.join(text[i + 1].split(' ')[0].split('/')[-3:])))
        i += 2
assert len(frames) == len(places)
with gzip.open(out / 'stacks.json.gz', 'wt') as f:
    json.dump(dict(rounds=rounds, rate=RATE, frames=frames, stacks={k: [[list(s), n] for s, n in c.items()] for k, c in stacks.items()}), f)

rng = random.Random(int.from_bytes(os.urandom(4), 'big'))
with open(out / 'times.jsonl', 'w') as rows:
    for r in range(11):
        for threads in ref.THREADS:
            for label, q in CELLS:
                order = list(ARMS)
                rng.shuffle(order)
                for arm in order:
                    stream.unlink(missing_ok=True)
                    call = ref.run(argv(arm, label, q, threads))
                    if ARMS[arm] is None:
                        assert want[label, q] == digest(), (label, q, arm)
                    if r:
                        rows.write(json.dumps(dict(arm=arm, cell=f'{label}{q}', threads=threads, r=r, wall=call['wall'], cpu=call['cpu'], bytes=stream.stat().st_size)) + '\n')
        rows.flush()
        print('round', r, flush=True)
