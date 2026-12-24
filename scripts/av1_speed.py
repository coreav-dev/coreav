#!/usr/bin/env python3
"""The AV1 decoder's speed checkpoint (docs/design/av1-decoder.md, "Speed
target"): the scalar decoder against the pinned oracle, one thread each, on
8-bit and 10-bit 4:2:0 streams.

    av1_speed.py --native BIN --oracle-bin DIR --out FILE [--repeats N] STREAM...

For each stream whose every output frame is 4:2:0 at 8 or 10 bits, it
counts the instructions of one decode of each with Callgrind, and times
`--repeats` decodes of each, alternating, keeping each one's fastest. The
native decoder is `crates/coreav-av1/examples/framemd5.rs --decode-only`;
the oracle is `ffmpeg -threads 1 ... -f null` with its default AV1
decoder. Both counts include process start, given once as `startup`: the
native example on a stream of one temporal delimiter and `ffmpeg
-version`. Reference numbers, not a bar. Python standard library only.
"""

import argparse
import json
import math
import pathlib
import re
import statistics
import subprocess
import sys
import tempfile
import time

sys.path.insert(0, str(pathlib.Path(__file__).resolve().parent))
import av1_conformance  # noqa: E402

COLLECTED = re.compile(rb'Collected : (\d+)')
FORMATS = {'yuv420p', 'yuv420p10le'}


def native_command(native, stream):
    return [str(native), '--decode-only', str(stream)]


def oracle_command(ffmpeg, stream):
    return [str(ffmpeg), '-hide_banner', '-nostdin', '-loglevel', 'error', '-threads', '1', '-i', str(stream),
            '-map', '0:v:0', '-f', 'null', '-']


def instructions(command):
    result = subprocess.run(['valgrind', '--tool=callgrind', '--callgrind-out-file=/dev/null', *command],
                            capture_output=True, timeout=7200)
    match = COLLECTED.search(result.stderr)
    if result.returncode != 0 or not match:
        raise SystemExit(f'{command}: {result.stderr.decode(errors="replace")[-400:]}')
    return int(match.group(1))


def seconds(command):
    started = time.perf_counter()
    subprocess.run(command, check=True, capture_output=True, timeout=7200)
    return time.perf_counter() - started


def geomean(values):
    return math.exp(sum(math.log(v) for v in values) / len(values)) if values else None


def main():
    parser = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    parser.add_argument('--native', required=True)
    parser.add_argument('--oracle-bin', required=True)
    parser.add_argument('--out', required=True)
    parser.add_argument('--repeats', type=int, default=5)
    parser.add_argument('streams', nargs='+')
    args = parser.parse_args()
    ffmpeg = av1_conformance.oracle_pin_bin(args.oracle_bin)
    rows = []
    for stream in args.streams:
        listed = subprocess.run([args.native, stream], capture_output=True, timeout=7200)
        frames = av1_conformance.native_output(listed.stdout.decode())['frames']
        if listed.returncode != 0 or not frames or {f[2] for f in frames} - FORMATS:
            continue
        native_ir = instructions(native_command(args.native, stream))
        oracle_ir = instructions(oracle_command(ffmpeg, stream))
        native_s, oracle_s = [], []
        for _ in range(args.repeats):
            native_s.append(seconds(native_command(args.native, stream)))
            oracle_s.append(seconds(oracle_command(ffmpeg, stream)))
        rows.append({'stream': pathlib.Path(stream).name, 'frames': len(frames),
                     'pixels': sum(f[0] * f[1] for f in frames), 'format': frames[0][2],
                     'native_instructions': native_ir, 'oracle_instructions': oracle_ir,
                     'native_seconds': min(native_s), 'oracle_seconds': min(oracle_s)})
        print(json.dumps(rows[-1]), flush=True)
    with tempfile.TemporaryDirectory() as work:
        empty = pathlib.Path(work, 'empty.obu')
        empty.write_bytes(bytes([0x12, 0x00]))
        startup = {'native_instructions': instructions(native_command(args.native, empty)),
                   'oracle_instructions': instructions([str(ffmpeg), '-hide_banner', '-version'])}
    summary = {'streams': len(rows), 'startup': startup}
    for kind in ('instructions', 'seconds'):
        ratios = [r[f'native_{kind}'] / r[f'oracle_{kind}'] for r in rows]
        summary[kind] = {
            'geomean_ratio': geomean(ratios), 'median_ratio': statistics.median(ratios) if ratios else None,
            'total_ratio': (sum(r[f'native_{kind}'] for r in rows) / sum(r[f'oracle_{kind}'] for r in rows))
            if rows else None,
        }
    pathlib.Path(args.out).write_text(json.dumps({'summary': summary, 'streams': rows}, indent=1))
    print(json.dumps(summary, indent=1))


if __name__ == '__main__':
    main()
