"""Where the encoder copies memory: calls by size and call site, and time by call site, in the glibc and the musl build."""
import bisect, collections, functools, hashlib, json, os, re, struct, subprocess, sys
from pathlib import Path

bins, work, out, gop = *map(Path, sys.argv[1:4]), sys.argv[4]
CELLS = {'A': (640, 480), 'B': (368, 800), 'C': (480, 416), 'D': (640, 368), 'E': (640, 368)}
QPS = (22, 28)
RATE = 3989
run = lambda *a, **k: subprocess.run(a, capture_output=True, text=True, errors='replace', **k).stdout
host = run('sh', '-c', 'nproc; lscpu | grep -E "Model name|Thread|L3|Hypervisor"; ldd --version | head -1')
(out / 'host.txt').write_text(host)
print(host, flush=True)


@functools.cache
def loads(path):
    return [(int(m[1], 16), int(m[2], 16), int(m[3], 16)) for m in re.finditer(r'LOAD\s+0x(\w+)\s+0x(\w+)\s+0x\w+\s+0x(\w+)', run('readelf', '-lW', path))]


def vaddr(path, offset):
    for o, v, size in loads(path):
        if o <= offset < o + size:
            return offset - o + v


@functools.cache
def symbols(path):
    source = path
    if 'libc' in Path(path).name:
        m = re.search(r'Build ID: (\w\w)(\w+)', run('readelf', '-n', path))
        debug = f'/usr/lib/debug/.build-id/{m[1]}/{m[2]}.debug' if m else ''
        source = debug if os.path.exists(debug) else path
    text = run('nm', '-C', '--defined-only', source) or run('nm', '-DC', '--defined-only', source)
    rows = sorted((int(p[0], 16), p[2]) for p in (l.split(None, 2) for l in text.splitlines()) if len(p) == 3 and p[1] in 'tTwWiu')
    return [a for a, _ in rows], [n for _, n in rows]


@functools.cache
def symbol(path, address):
    a, n = symbols(path)
    i = bisect.bisect_right(a, address) - 1
    return n[i] if i >= 0 else '?'


def samples(data):
    """Yields (thread name unused, ip place, return place) of each sample; a place is (file, address in the file's terms)."""
    raw = memoryview(Path(data).read_bytes())
    assert bytes(raw[:8]) == b'PERFILE2'
    attrs, _, start, size = struct.unpack_from('<4Q', raw, 24)
    kind, = struct.unpack_from('<Q', raw, attrs + 24)
    assert kind & 1 << 12 and kind & 1 << 13, hex(kind)
    regs = struct.unpack_from('<Q', raw, attrs + 80)[0].bit_count()
    maps = []

    def place(ip):
        for lo, hi, off, name in reversed(maps):
            if lo <= ip < hi:
                return name, vaddr(name, ip - lo + off) if name.startswith('/') else None
        return None, None
    at, end = start, start + size
    while at < end:
        t, _, n = struct.unpack_from('<IHH', raw, at)
        if t == 10:
            lo, ln, off = struct.unpack_from('<3Q', raw, at + 16)
            maps.append((lo, lo + ln, off, bytes(raw[at + 72:at + n]).split(b'\0')[0].decode()))
        elif t == 9:
            p = at + 8 + (8 if kind & 1 << 16 else 0)
            ip, = struct.unpack_from('<Q', raw, p)
            for bit in (0, 1, 2, 3, 6, 9, 7, 8):
                p += 8 if kind & 1 << bit else 0
            assert not kind & 1 << 4
            if kind & 1 << 5:
                p += 8 + 8 * struct.unpack_from('<Q', raw, p)[0]
            assert not kind & (1 << 10 | 1 << 11)
            abi, = struct.unpack_from('<Q', raw, p)
            p += 8 + (8 * regs if abi else 0)
            stack, = struct.unpack_from('<Q', raw, p)
            top = struct.unpack_from('<Q', raw, p + 8)[0] if stack >= 8 else None
            yield place(ip), (place(top) if top else (None, None))
        at += n


def command(binary, label, q, stream, threads):
    w, h = CELLS[label]
    pin = ['taskset', '-c', '1'] if threads == 1 else []
    return [*pin, str(binary), str(w), str(h), str(q), '60', str(work / f'{label}.yuv'), stream, '/dev/null', gop, str(threads)]


def is_copy(name):
    return re.search(r'mem(cpy|move|set)', name) and 'coreav' not in name


streams, result = {}, {}
sites = collections.defaultdict(set)
spots = collections.defaultdict(collections.Counter)


def stream(label, q, arm, path):
    d = hashlib.sha256(Path(path).read_bytes()).hexdigest()
    streams.setdefault(f'{label}{q}', {}).setdefault(d, []).append(arm)
    assert len(streams[f'{label}{q}']) == 1, (label, q, streams[f'{label}{q}'])


for label in CELLS:
    for q in QPS:
        for arm, binary, env in (('glibc', 'native-copy', {'LD_PRELOAD': '/tmp/count.so'}), ('musl', 'native-musl-count', {})):
            Path('/tmp/copies').unlink(missing_ok=True)
            subprocess.run(command(bins / binary, label, q, '/tmp/s', 1), env={**os.environ, **env, 'COPY_OUT': '/tmp/copies'}, check=True, stdout=subprocess.DEVNULL)
            stream(label, q, 'count ' + arm, '/tmp/s')
            raw = Path('/tmp/copies').read_bytes()
            n, lost = struct.unpack_from('<2Q', raw)
            assert n and not lost, (n, lost)
            maps = [(int(m[1], 16), int(m[2], 16), int(m[3], 16), m[4]) for m in
                    re.finditer(r'^(\w+)-(\w+) \S+ (\w+) \S+ \S+ +(\S+)$', raw[16 + 24 * n:].decode(), re.M)]
            rows = collections.Counter()
            for i in range(n):
                back, what, calls = struct.unpack_from('<3Q', raw, 16 + 24 * i)
                name, address = next(((f, vaddr(f, back - lo + off)) for lo, hi, off, f in maps if lo <= back < hi), ('?', None))
                own = Path(name).name == binary
                if own:
                    sites[arm].add(address)
                rows[address if own else Path(name).name, what >> 56, what & (1 << 56) - 1] += calls
            result[f'count {arm} {label}{q}'] = [[*k, v] for k, v in rows.items()]
            print('count', arm, label, q, sum(rows.values()), 'calls', sum(k[2] * v for k, v in rows.items()) >> 20, 'MiB', flush=True)
        os.environ['NOTE_OUT'] = str(out / f'note-{label}{q}.txt')
        subprocess.run(command(bins / 'native-note', label, q, '/tmp/s', 1), check=True, stdout=subprocess.DEVNULL)
        stream(label, q, 'note', '/tmp/s')
        del os.environ['NOTE_OUT']

for threads in (1, 0):
    for label in CELLS:
        for q in QPS:
            tallies = {arm: (collections.Counter(), collections.Counter()) for arm in ('glibc', 'musl')}
            rounds = 12 if label in 'DE' else 30
            for r in range(rounds):
                for arm in (('glibc', 'musl') if r % 2 else ('musl', 'glibc')):
                    binary = bins / {'glibc': 'native-copy', 'musl': 'native-musl'}[arm]
                    subprocess.run(['sudo', 'perf', 'record', '-q', '-e', 'cpu-clock:u', '-F', str(RATE), '--call-graph', 'dwarf,64', '-o', '/tmp/p.data', '--',
                                    *command(binary, label, q, '/tmp/s2', threads)], check=True, stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
                    stream(label, q, f'sampled {arm}', '/tmp/s2')
                    subprocess.run(['sudo', 'chmod', 'a+r', '/tmp/p.data'], check=True)
                    leaf, called = tallies[arm]
                    for (name, address), (back, site) in samples('/tmp/p.data'):
                        f = symbol(name, address) if name and address is not None else str(name)
                        leaf[f] += 1
                        if name and address is not None and Path(name).name == binary.name:
                            spots[f'{arm} t{threads} {label}{q}'][address] += 1
                        if is_copy(f):
                            own = back and Path(back).name == binary.name and site is not None
                            if own:
                                sites[arm].add(site)
                            called[site if own else str(back), f] += 1
            for arm, (leaf, called) in tallies.items():
                n = sum(leaf.values())
                result[f'time {arm} t{threads} {label}{q}'] = dict(samples=n, rounds=rounds, leaf=leaf.most_common(400), called=[[*k, v] for k, v in called.items()])
                lost = sum(v for (k, _), v in called.items() if not isinstance(k, int))
                print('time', arm, threads, label, q, n // rounds, f'copying {100 * sum(called.values()) / n:.1f}% site unknown {100 * lost / n:.2f}%', flush=True)
    (out / 'copies.json').write_text(json.dumps(result))

lines = {}
for arm, binary in (('glibc', 'native-copy'), ('musl', 'native-musl'), ('musl-count', 'native-musl-count')):
    wanted = sorted(sites['musl' if arm.startswith('musl') else arm])
    text = subprocess.run(['addr2line', '-afiC', '-e', str(bins / binary)], input='\n'.join(hex(a - 1) for a in wanted), capture_output=True, text=True).stdout
    for chunk in re.split(r'^(?=0x)', text, flags=re.M)[1:]:
        head, *rest = chunk.splitlines()
        lines.setdefault(arm, {})[int(head, 16) + 1] = [f'{Path(rest[i + 1].split(" ")[0]).name} {rest[i]}' for i in range(0, len(rest) - 1, 2)][:8]
    lines[arm + ' function'] = {a: symbol(str(bins / binary), a - 1) for a in wanted}
(out / 'lines.json').write_text(json.dumps(lines))
own = {}
for arm in ('glibc', 'musl'):
    binary = str(bins / ('native-copy' if arm == 'glibc' else 'native-musl'))
    wanted = sorted({a for k, v in spots.items() if k.startswith(arm) for a in v})
    text = subprocess.run(['addr2line', '-afiC', '-e', binary], input='\n'.join(map(hex, wanted)), capture_output=True, text=True).stdout
    chains = {}
    for chunk in re.split(r'^(?=0x)', text, flags=re.M)[1:]:
        head, *rest = chunk.splitlines()
        chains[int(head, 16)] = [f'{rest[i + 1].split(" ")[0]} {rest[i]}' for i in range(0, len(rest) - 1, 2)]
    for k, v in spots.items():
        if k.startswith(arm):
            rows = collections.Counter()
            for a, n in v.items():
                chain = chains.get(a, [])
                crate = [i for i, c in enumerate(chain) if '/crates/' in c.split(' ')[0]]
                near = chain[crate[0]] if crate else (chain or ['?'])[0]
                rows[symbol(binary, a), Path(near.split(' ')[0]).name, ' <- '.join(Path(chain[i].split(' ')[0]).name for i in crate[1:4]), chain[0].split(' ', 1)[1] if chain and crate and crate[0] else ''] += n
            own[k] = [[*a, n] for a, n in rows.most_common(3000)]
(out / 'spots.json').write_text(json.dumps(own))
(out / 'streams.json').write_text(json.dumps(streams))
print('streams identical in every arm', {k: len(next(iter(v.values()))) for k, v in streams.items()})
