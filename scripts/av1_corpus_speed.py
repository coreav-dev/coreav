#!/usr/bin/env python3
"""One-thread decoding time of the AV1 files of corpus v1, against the pinned
FFmpeg, and where CoreAV spends it (docs/design/av1-decoder.md, "Speed
target"). Reference numbers, not a bar.

    av1_corpus_speed.py run --files DIR --candidate BIN --profiled BIN
                            --ffmpeg PATH --ffprobe PATH --out FILE
                            [--baseline BIN --baseline-profiled BIN]
                            [--packets N] [--repeats N] [--threads N,N]
        Of each file whose default video stream is AV1, the first N packets
        are copied to an IVF file. Each arm decodes it `--repeats` times,
        the arms taking turns, all on one CPU: crates/coreav-backend-av1/examples/decode.rs
        built from the candidate and from the baseline, and
        `ffmpeg -threads 1 -f null` with its default AV1 decoder. An arm's
        time is its fastest run. Every arm must show the same number of
        frames, at least one; the oracle's are counted in a run of their own.
        Callgrind then counts the instructions of one decode by each
        decoder, process start included.
        `--profiled` and `--baseline-profiled` are
        the same decoders with line tables at fixed addresses, each sampled
        once with `perf record`; a sample goes to the kernel function the
        decoder called, or else to the decoder's module. Files are named by
        their SHA-256. Last, the candidate and FFmpeg decode the file with
        each number of `--threads`, on every CPU and taking turns.

    av1_corpus_speed.py summarize --records DIR
        The geometric mean of each ratio, and each family's share of the
        profile, every file weighing the same.

Python standard library only.
"""
import argparse
import collections
import json
import math
import os
import pathlib
import re
import statistics
import subprocess
import sys
import tempfile
import time

sys.path.insert(0, str(pathlib.Path(__file__).resolve().parent))
import av1_corpus  # noqa: E402
import av1_speed  # noqa: E402
import test_oracle  # noqa: E402
import thumbnail_oracle  # noqa: E402

CPU = 1
FRAME = re.compile(r'crates/coreav-(kernels-av1|av1)/src/(?:simd/)?(\w+)')


def pinned(command, **kwargs):
    return subprocess.run(['taskset', '-c', str(CPU), *map(str, command)], check=True, capture_output=True, timeout=3600,
                          **kwargs)


def seconds(command):
    started = time.perf_counter()
    result = pinned(command)
    return time.perf_counter() - started, result.stdout


def oracle_command(ffmpeg, stream, threads=1):
    return [ffmpeg, '-hide_banner', '-nostdin', '-loglevel', 'error', '-threads', str(threads), '-i', stream, '-map', '0:v:0',
            '-fps_mode', 'passthrough', '-f', 'null', '-']


def oracle_frames(ffmpeg, stream):
    """The frames `oracle_command` decodes, counted by a run that is not
    timed: `framecrc` writes a line for each, after its header's `#` lines."""
    command = oracle_command(ffmpeg, stream)
    command[command.index('null')] = 'framecrc'
    lines = pinned(command).stdout.decode().splitlines()
    return sum(1 for line in lines if line.strip() and not line.startswith('#'))


def scaling(args, stream, frames):
    """The seconds of the candidate and of FFmpeg at each number of threads,
    on every CPU: the fastest of the runs."""
    found = {}
    for threads in args.threads:
        arms = {'candidate': [args.candidate, '--threads', str(threads), stream],
                'oracle': oracle_command(args.ffmpeg, stream, threads)}
        if args.baseline:
            arms['baseline'] = [args.baseline, '--threads', str(threads), stream]
        times = {name: [] for name in arms}
        for _ in range(args.repeats):
            for name, command in arms.items():
                started = time.perf_counter()
                result = subprocess.run(list(map(str, command)), check=True, capture_output=True, timeout=3600)
                times[name].append(time.perf_counter() - started)
                if name == 'candidate' and int(result.stdout) != frames:
                    raise SystemExit(f'{threads} threads show {int(result.stdout)} frames, one shows {frames}')
        found[str(threads)] = {name: min(t) for name, t in times.items()}
        for name, command in arms.items():
            child = subprocess.Popen(list(map(str, command)), stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
            found[str(threads)][name + ' kB'] = os.wait4(child.pid, 0)[2].ru_maxrss
    return found


def matched_frames(shown):
    """The one number of frames every arm showed, from the numbers by arm:
    times of arms that did different work, or none, are not comparable."""
    counts = {count for numbers in shown.values() for count in numbers}
    if len(counts) != 1 or min(counts) <= 0:
        raise SystemExit(f'the arms did not show the same frames: { {arm: sorted(n) for arm, n in shown.items()} }')
    return counts.pop()


def family(frames):
    """What a sample counts for, from its inlined call chain, innermost
    first: pairs of function name and source path."""
    kernel = decoder = None
    for name, path in frames:
        match = FRAME.search(path)
        if not match:
            continue
        crate, module = match.groups()
        name = [word for word in re.findall(r'\w+', re.sub(r'::<.*>$', '', name))
                if word != 'closure' and not word.isdigit()][-1]
        if crate == 'kernels-av1' and module not in ('lib', 'simd'):
            kernel = f'kernel {module}: {name}'
        elif crate == 'av1' and decoder is None:
            decoder = f'decoder {module}'
    return kernel or decoder or 'other'


def chains(text):
    """The call chain of each address in the output of `addr2line -a -f -i`."""
    found, frames = {}, None
    lines = iter(text.splitlines())
    for line in lines:
        if line.startswith('0x'):
            frames = found.setdefault(int(line, 16), [])
        elif frames is not None:
            frames.append((line, next(lines, '')))
    return found


def library(line):
    """What a sample outside the decoder counts for, from its line of
    `perf script`: address, symbol and file."""
    match = re.fullmatch(r'\s*\w+\s+(.*?)\s*\(([^()]*)\)\s*', line)
    return f'library {pathlib.PurePath(match[2]).name}: {match[1]}' if match else 'library'


def profile(binary, stream, work):
    data = work / 'perf.data'
    pinned(['perf', 'record', '-q', '-e', 'cpu-clock', '-F', '1999', '-o', data, binary, stream])
    script = subprocess.run(['perf', 'script', '-i', str(data), '-F', 'ip,sym,dso'], check=True, capture_output=True,
                            text=True, timeout=3600).stdout
    samples = collections.Counter()
    names = {}
    for line in script.splitlines():
        fields = line.split()
        if fields:
            address = int(fields[0], 16)
            samples[address] += 1
            names[address] = line
    own = [a for a in samples if pathlib.Path(binary).name in names[a]]
    resolved = chains(subprocess.run(['addr2line', '-a', '-f', '-i', '-C', '-e', str(binary)], check=True,
                                     input='\n'.join(hex(a) for a in own), capture_output=True, text=True,
                                     timeout=3600).stdout)
    counts = collections.Counter()
    for address, count in samples.items():
        if address in resolved:
            counts[family(resolved[address])] += count
        else:
            counts[library(names[address])] += count
    total = sum(counts.values())
    return {name: count / total for name, count in counts.most_common()}


def run(args):
    qualified = test_oracle.require(args.ffmpeg, args.ffprobe)
    args.ffmpeg, args.ffprobe = str(qualified.ffmpeg), str(qualified.ffprobe)
    records = []
    listing = json.loads((pathlib.Path(args.files) / 'files.json').read_text())
    for entry in listing:
        with tempfile.TemporaryDirectory() as directory:
            work = pathlib.Path(directory)
            record = measure(pathlib.Path(entry['path']), work, args)
        if record:
            records.append({'sha256': entry['sha256'], **record})
            print(json.dumps(records[-1]), flush=True)
    pathlib.Path(args.out).write_text(json.dumps(records, indent=1) + '\n')


def is_av1(codec, why):
    """Whether a file is one to measure, from what `default_video_codec` says
    of it. A file whose codec is not known would leave the ratios unseen."""
    if codec is None:
        raise SystemExit(f'the codec of a file is not known: {why}')
    return codec == 'av1'


def measure(path, work, args):
    if not is_av1(*av1_corpus.default_video_codec(path, args)):
        return None
    stream = work / 'stream.ivf'
    index = thumbnail_oracle.default_video(path, args.ffmpeg, args.ffprobe)
    subprocess.run([args.ffmpeg, '-v', 'error', '-nostdin', '-i', str(path), '-map', f'0:{index}', '-c', 'copy',
                    '-frames:v', str(args.packets), '-f', 'ivf', str(stream)], check=True, capture_output=True,
                   timeout=600)
    probed = subprocess.run([args.ffprobe, '-v', 'error', '-show_entries', 'stream=width,height,pix_fmt', '-of', 'json',
                             str(stream)], check=True, capture_output=True, timeout=600)
    video = json.loads(probed.stdout)['streams'][0]
    arms = {'candidate': [args.candidate, stream], 'oracle': oracle_command(args.ffmpeg, stream)}
    if args.baseline:
        arms['baseline'] = [args.baseline, stream]
    times = {name: [] for name in arms}
    shown = {name: set() for name in arms}
    shown['oracle'].add(oracle_frames(args.ffmpeg, stream))
    for _ in range(args.repeats):
        for name, command in arms.items():
            elapsed, output = seconds(command)
            times[name].append(elapsed)
            if name != 'oracle':
                shown[name].add(int(output))
    frames = matched_frames(shown)
    profiles = {'candidate': args.profiled}
    if args.baseline_profiled:
        profiles['baseline'] = args.baseline_profiled
    return {'width': video['width'], 'height': video['height'], 'format': video['pix_fmt'], 'frames': frames,
            'seconds': {name: min(t) for name, t in times.items()},
            'spread': {name: max(t) / min(t) for name, t in times.items()},
            'instructions': {name: av1_speed.instructions(list(map(str, command)))
                             for name, command in arms.items() if name != 'oracle'},
            'profile': {name: profile(binary, stream, work) for name, binary in profiles.items()},
            'scaling': scaling(args, stream, frames), 'cpus': os.cpu_count()}


def geomean(values):
    return math.exp(statistics.fmean(map(math.log, values)))


def thread_counts(text):
    counts = [int(n) for n in text.split(',')]
    if min(counts) < 1:
        raise argparse.ArgumentTypeError('a number of threads below 1')
    return counts


def scaling_summary(records):
    """A row for each number of threads: the candidate's time over FFmpeg's at
    the same number, and each one's over its own at the first."""
    counts = list(records[0].get('scaling', {}))
    if not counts:
        return []
    if any(list(r['scaling']) != counts for r in records):
        raise SystemExit('the files were not all timed at the same numbers of threads')
    cpus = sorted({r['cpus'] for r in records})
    lines = ['', f'On {" and ".join(map(str, cpus))} CPUs:', '',
             '| Threads | Candidate / oracle | Range | Candidate, of its first row | Oracle, of its first row |',
             '|---|---|---|---|---|']
    for count in counts:
        over = [r['scaling'][count]['candidate'] / r['scaling'][count]['oracle'] for r in records]
        own = [geomean([r['scaling'][count][arm] / r['scaling'][counts[0]][arm] for r in records])
               for arm in ('candidate', 'oracle')]
        lines.append(f'| {count} | {geomean(over):.4f} | {min(over):.4f} to {max(over):.4f} | '
                     f'{own[0]:.4f} | {own[1]:.4f} |')
    return lines


def summary(records):
    lines = [f'{len(records)} files']
    pairs = [('seconds', 'candidate', 'oracle'), ('seconds', 'baseline', 'oracle'),
             ('seconds', 'candidate', 'baseline'), ('instructions', 'candidate', 'baseline')]
    for unit, a, b in pairs:
        ratios = [r[unit][a] / r[unit][b] for r in records if a in r[unit] and b in r[unit]]
        if ratios:
            lines.append(f'{unit}, {a} / {b}: geometric mean {geomean(ratios):.4f}, median {statistics.median(ratios):.4f}, '
                         f'{min(ratios):.4f} to {max(ratios):.4f}')
    lines += scaling_summary(records)
    for arm in ('baseline', 'candidate'):
        profiles = [r['profile'][arm] for r in records if arm in r['profile']]
        if profiles:
            shares = collections.Counter()
            for shown in profiles:
                for name, share in shown.items():
                    shares[name] += share / len(profiles)
            lines += ['', f'| Share of the {arm} | Where |', '|---|---|']
            lines += [f'| {share:.2%} | {name} |' for name, share in shares.most_common() if share >= 0.002]
    return '\n'.join(lines)


def shard_records(directory, shards):
    """The records of every one of the `shards` shards: ratios over some of
    them are not the corpus's."""
    paths = [pathlib.Path(directory) / f'shard-{k}.json' for k in range(shards)]
    missing = [path.name for path in paths if not path.is_file()]
    if missing:
        raise SystemExit(f'no records of {", ".join(missing)}')
    return [r for path in paths for r in json.loads(path.read_text())]


def summarize(args):
    records = shard_records(args.records, args.shards)
    if not records:
        raise SystemExit('no file was measured')
    print(summary(records))


def main():
    parser = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    commands = parser.add_subparsers(dest='command', required=True)
    p = commands.add_parser('run')
    for name in ('files', 'candidate', 'profiled', 'ffmpeg', 'ffprobe', 'out'):
        p.add_argument('--' + name, required=True)
    p.add_argument('--baseline')
    p.add_argument('--baseline-profiled')
    p.add_argument('--packets', type=int, default=60)
    p.add_argument('--repeats', type=int, default=3)
    p.add_argument('--threads', type=thread_counts, default=[1, 4, 8])
    p = commands.add_parser('summarize')
    p.add_argument('--records', required=True)
    p.add_argument('--shards', type=int, required=True)
    args = parser.parse_args()
    {'run': run, 'summarize': summarize}[args.command](args)


if __name__ == '__main__':
    main()
