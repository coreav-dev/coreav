#!/usr/bin/env python3
"""AV1 bar C1 on AOM's AV1 conformance streams (docs/design/av1-decoder.md,
"Streams", set 2): every output frame of every stream, at each operating
point its reference commands select, against the stream's reference MD5 and
the pinned oracle.

    av1_conformance.py plan --out PLAN
    av1_conformance.py run --plan PLAN --shard I --shards N --native BIN
        --oracle-bin DIR --work DIR --out FILE
    av1_conformance.py report --plan PLAN --divergences FILE [--select REGEX] RESULT...

The streams come in one archive (SOURCE). Nothing else of it is fetched:
`plan` reads its central directory, which must have the pinned SHA-256, and
the reference commands and MD5s of every stream, and writes the
configurations to decode. `run` fetches the streams of one shard by range,
each checked against the CRC-32 and size the pinned directory gives, and
decodes each configuration with the native example
(crates/coreav-av1/examples/framemd5.rs) and with the oracle. `report`
checks that the shards' results are those of every reference command of the
plan, each once and from its own shard, checks the recorded divergences and
exits 1 on any problem. Python standard library only.

A configuration is a reference command: the length-delimited format
(Annex B) or not, an operating point, and whether every spatial layer is
output. It is decoded with one thread and with several, which must print
the same. Each must give the reference MD5 of all its output frames; each
frame must equal the oracle's in order, size, pixel format and MD5. An
operating point the stream does not have selects operating point 0, so its
reference MD5 must be that of operating point 0. The error streams have no
reference output: the decoder, built with overflow checks, must refuse them
or decode them without a crash. Large-scale tile streams are outside the decoding scope.
"""

import argparse
import collections
import hashlib
import json
import os
import pathlib
import re
import shlex
import struct
import subprocess
import sys
import time
import urllib.request
import zlib

sys.path.insert(0, str(pathlib.Path(__file__).resolve().parent))
import oracle_pin  # noqa: E402
from oracle_audio import INPUT_ARGS as AUDIO_DECODE_INPUT  # noqa: E402

# Downloaded in CI for testing; no streams are redistributed.
SOURCE = {
    'url': 'https://aom-cwg-av1-argon-streams-public.s3.us-east-1.amazonaws.com/'
           'argon_coveragetool_av1_base_and_extended_profiles_v2.1.1.zip',
    'size': 7028947374,
    'central_directory_sha256': '1a0a6f790dcad39cdfa87c6bef3c7c3e91a65579a3f23fe0e182b188979b78de',
}
ROOT = 'argon_coveragetool_av1_base_and_extended_profiles_v2.1/'
JUDGED = ('core', 'core_special', 'not_annexb', 'not_annexb_special', 'stress')
GROUPS = [f'profile{p}_{g}' for p in range(3) for g in JUDGED] + ['profile_switching']
ERROR_GROUPS = [f'profile{p}_error' for p in range(3)]
TIMEOUT = 3600
NATIVE_FAILURE = 1
# The second decode of every configuration, at the threads of the host.
THREADS = max(2, os.cpu_count() or 1)


def fetch_range(start, length):
    request = urllib.request.Request(SOURCE['url'], headers={'Range': f'bytes={start}-{start + length - 1}'})
    for attempt in range(5):
        try:
            with urllib.request.urlopen(request, timeout=300) as response:
                data = response.read()
            if len(data) == length:
                return data
        except OSError:
            if attempt == 4:
                raise
        time.sleep(5 * (attempt + 1))
    raise SystemExit(f'bytes {start} to {start + length - 1}: short read')


class Member:
    """A file of the archive, as its central directory entry gives it."""

    def __init__(self, name, method, crc, compressed, size, offset):
        self.name, self.method, self.crc = name, method, crc
        self.compressed, self.size, self.offset = compressed, size, offset

    def read(self, span=None, span_start=0):
        """The member's bytes, from `span` (archive bytes starting at
        `span_start`) or fetched, checked against its CRC-32 and size."""
        if span is None:
            span_start = self.offset
            span = fetch_range(self.offset, 30 + 65535 * 2 + self.compressed)
        at = self.offset - span_start
        if span[at:at + 4] != b'PK\x03\x04':
            raise SystemExit(f'{self.name}: no local file header')
        name_len, extra_len = struct.unpack('<HH', span[at + 26:at + 30])
        data = span[at + 30 + name_len + extra_len:at + 30 + name_len + extra_len + self.compressed]
        if self.method == 8:
            data = zlib.decompress(data, -15)
        elif self.method != 0:
            raise SystemExit(f'{self.name}: compression method {self.method}')
        if len(data) != self.size or zlib.crc32(data) != self.crc:
            raise SystemExit(f'{self.name}: CRC-32 or size differs from the central directory')
        return data


def central_directory():
    """Every member of the archive, by name below ROOT."""
    tail = fetch_range(SOURCE['size'] - 98, 98)
    locator = tail.rfind(b'PK\x06\x07')
    if locator < 0:
        raise SystemExit('no ZIP64 end of central directory locator')
    record_at = struct.unpack('<Q', tail[locator + 8:locator + 16])[0]
    record = fetch_range(record_at, 56)
    size, offset = struct.unpack('<QQ', record[40:56])
    directory = fetch_range(offset, size)
    if hashlib.sha256(directory).hexdigest() != SOURCE['central_directory_sha256']:
        raise SystemExit('the central directory differs from the pinned SHA-256')
    members = {}
    p = 0
    while p < len(directory):
        if directory[p:p + 4] != b'PK\x01\x02':
            raise SystemExit('a malformed central directory entry')
        method = struct.unpack('<H', directory[p + 10:p + 12])[0]
        crc, compressed, size = struct.unpack('<III', directory[p + 16:p + 28])
        name_len, extra_len, comment_len = struct.unpack('<HHH', directory[p + 28:p + 34])
        offset = struct.unpack('<I', directory[p + 42:p + 46])[0]
        name = directory[p + 46:p + 46 + name_len].decode()
        extra = directory[p + 46 + name_len:p + 46 + name_len + extra_len]
        q = 0
        while q + 4 <= len(extra):
            tag, length = struct.unpack('<HH', extra[q:q + 4])
            if tag == 1:
                values = iter(struct.unpack(f'<{length // 8}Q', extra[q + 4:q + 4 + length // 8 * 8]))
                if size == 0xFFFFFFFF:
                    size = next(values)
                if compressed == 0xFFFFFFFF:
                    compressed = next(values)
                if offset == 0xFFFFFFFF:
                    offset = next(values)
            q += 4 + length
        p += 46 + name_len + extra_len + comment_len
        if name.startswith(ROOT) and not name.endswith('/'):
            members[name[len(ROOT):]] = Member(name, method, crc, compressed, size, offset)
    return members


def read_all(members):
    """The bytes of each of `members`, fetched as one span."""
    start = min(m.offset for m in members)
    end = max(m.offset + 30 + 65535 * 2 + m.compressed for m in members)
    span = fetch_range(start, min(end, SOURCE['size']) - start)
    return {m: m.read(span, start) for m in members}


def configuration(script):
    """The stream and the options of a reference command."""
    lines = [shlex.split(line) for line in script.decode().splitlines() if '$LIBAV1/' in line]
    words = lines[0] if len(lines) == 1 else []
    if words[:1] != ['$LIBAV1/aomdec'] or not words[1].startswith('$ARGON_STREAMS_INPUT/'):
        raise SystemExit(f'an unexpected reference command: {script!r}')
    stream = words[1].removeprefix('$ARGON_STREAMS_INPUT/')
    options = {'annexb': False, 'all_layers': False, 'operating_point': 0}
    args = iter(words[2:])
    for arg in args:
        if arg == '--rawvideo':
            continue
        if arg == '-o':
            next(args)
        elif arg == '--annexb':
            options['annexb'] = True
        elif arg == '--all-layers':
            options['all_layers'] = True
        elif arg.startswith('--oppoint='):
            options['operating_point'] = int(arg.split('=', 1)[1])
        else:
            raise SystemExit(f'an unexpected reference decoder option {arg!r}')
    return stream, options


def plan(args):
    members = central_directory()
    streams = []
    for group in GROUPS + ERROR_GROUPS:
        commands = [m for name, m in members.items() if name.startswith(f'{group}/ref_cmd/')]
        md5s = {kind: {} if group in ERROR_GROUPS else {
            m.name[len(ROOT) + len(f'{group}/{kind}/'):]: data
            for m, data in read_all([m for name, m in members.items()
                                     if name.startswith(f'{group}/{kind}/')]).items()}
            for kind in ('md5_ref', 'md5_no_film_grain')}
        by_stream = {}
        for member, script in read_all(commands).items():
            stream, options = configuration(script)
            relative = member.name[len(ROOT) + len(f'{group}/ref_cmd/'):]
            if group not in ERROR_GROUPS:
                for kind, key in (('md5_ref', 'md5'), ('md5_no_film_grain', 'md5_no_film_grain')):
                    listed = md5s[kind][relative[:-len('.sh')] + '.md5'].decode().split()
                    if len(listed) != 2 or listed[1] != 'out.yuv' or not re.fullmatch(r'[0-9a-f]{32}', listed[0]):
                        raise SystemExit(f'{group}/{kind}/{relative}: an unexpected MD5 file')
                    options[key] = listed[0]
            options['command'] = relative
            by_stream.setdefault(stream, []).append(options)
        for stream, configurations in sorted(by_stream.items()):
            member = members[f'{group}/streams/{stream}']
            streams.append({
                'group': group, 'stream': stream, 'error': group in ERROR_GROUPS,
                'member': [member.name, member.method, member.crc, member.compressed, member.size, member.offset],
                'configurations': sorted(configurations, key=lambda c: c['command']),
            })
    out = pathlib.Path(args.out)
    out.parent.mkdir(parents=True, exist_ok=True)
    out.write_text(json.dumps({'source': SOURCE, 'streams': streams}, indent=0))
    print(f'{len(streams)} streams, {sum(len(s["configurations"]) for s in streams)} reference commands')


def shard_of(streams, shards):
    """Each stream's shard: the largest streams first, each to the shard
    with the fewest bytes to decode so far."""
    loads = [0] * shards
    assignment = {}
    for s in sorted(streams, key=lambda s: (-s['member'][4] * len(s['configurations']), s['group'], s['stream'])):
        shard = loads.index(min(loads))
        assignment[(s['group'], s['stream'])] = shard
        loads[shard] += s['member'][4] * max(1, len({c['operating_point'] for c in s['configurations']}))
    return assignment


def native_output(text):
    """What the native example printed: its frames, the operating point
    counts, the temporal units that change the format, the MD5s of all its
    output (`output` and `output-luma`) and its error."""
    out = {'frames': [], 'operating_points': [], 'format_changes': [], 'output': None, 'output-luma': None,
           'error': None, 'identity_matrix': False, 'kinds': []}
    for line in text.splitlines():
        kind, _, rest = line.partition(' ')
        if kind == 'frame':
            width, height, depth, ssx, ssy, mono, matrix, frame_type, existing, temporal, spatial, md5 = rest.split()
            out['frames'].append((int(width), int(height),
                                  pixel_format(int(depth), int(ssx), int(ssy), int(mono), int(matrix)), md5))
            out['kinds'].append(f'{frame_type}{" shown again" if existing == "1" else ""} T{temporal}S{spatial}')
            out['identity_matrix'] |= int(matrix) == 0
        elif kind == 'operating-points':
            out['operating_points'].append(int(rest))
        elif kind == 'format-change':
            out['format_changes'].append(int(rest))
        elif kind in ('output', 'output-luma', 'error'):
            out[kind] = rest
    return out


def leb128(data, at):
    value = 0
    for i in range(8):
        byte = data[at + i]
        value |= (byte & 0x7F) << (7 * i)
        if not byte & 0x80:
            return value, at + i + 1
    raise ValueError('leb128 continues past its eighth byte')


def unit_offsets(data, annexb):
    """The byte offset of each temporal unit of a stream: each
    `temporal_unit_size` of the length-delimited format, or else each
    temporal delimiter OBU."""
    offsets, at = [], 0
    while at < len(data):
        if annexb:
            offsets.append(at)
            size, at = leb128(data, at)
            at += size
        else:
            header = data[at]
            extension = (header >> 2) & 1
            if (header >> 3) & 15 == 2:
                offsets.append(at)
            if not (header >> 1) & 1:
                break
            size, end = leb128(data, at + 1 + extension)
            at = end + size
    return offsets


def segments(data, annexb, changes):
    """The stream cut before each temporal unit in `changes`."""
    offsets = unit_offsets(data, annexb)
    cuts = [0] + [offsets[u] for u in changes if 0 < u < len(offsets)] + [len(data)]
    return [data[a:b] for a, b in zip(cuts, cuts[1:]) if b > a]


def pixel_format(bit_depth, ssx, ssy, mono, matrix):
    suffix = '' if bit_depth == 8 else f'{bit_depth}le'
    if mono:
        return 'gray' + suffix
    if (ssx, ssy) == (0, 0) and matrix == 0:
        return 'gbrp' + suffix
    layout = {(1, 1): '420', (1, 0): '422', (0, 0): '444'}[(ssx, ssy)]
    return f'yuv{layout}p{suffix}'


def neutral_color(identity_matrix):
    """A bitstream filter that sets the color description of each sequence
    header to unspecified, keeping identity matrix coefficients, and the
    color range to full. The samples decode the same: of these values the
    decoding process reads only MC_IDENTITY (film grain, 7.18.3.5). FFmpeg's
    command line then needs no conversion between color spaces or ranges it
    cannot convert."""
    values = 'color_primaries=2:transfer_characteristics=2:color_range=pc'
    if not identity_matrix:
        values += ':matrix_coefficients=2'
    return ['-bsf:v', f'av1_metadata={values}']


def oracle_frames(ffmpeg, stream, options):
    """The oracle's output frames, `(width, height, pixel format, MD5)`, and
    the end of its error output when it gives no frames (None) or no MD5s
    (each None). FFmpeg's command line hashes frames through an encoder; when
    that fails, the stream is hashed again with square pixels, then also with
    a neutral color description (neutral_color)."""
    decoder = ['-oppoint', str(options['operating_point']), '-alllayers', str(int(options['all_layers'])),
               '-f', 'av1' if options['annexb'] else 'obu']
    probe = subprocess.run([str(ffmpeg.with_name('ffprobe')), '-v', 'error', *decoder, '-select_streams', 'v:0',
                            '-show_entries', 'frame=width,height,pix_fmt', '-of', 'json', str(stream)],
                           capture_output=True, timeout=TIMEOUT)
    if probe.returncode != 0:
        return None, oracle_error(probe.stderr)
    sizes = [(f['width'], f['height'], f['pix_fmt']) for f in json.loads(probe.stdout).get('frames', [])]
    square = ['-vf', 'setsar=1']
    for color, filters in (([], []), ([], square), (neutral_color(options['identity_matrix']), square)):
        md5s = subprocess.run([str(ffmpeg), '-hide_banner', '-nostdin', '-loglevel', 'error', *decoder,
                               *color, *AUDIO_DECODE_INPUT, '-i', str(stream), '-map', '0:v:0', *filters,
                               '-fps_mode', 'passthrough', '-noautoscale', '-f', 'framemd5', '-'],
                              capture_output=True, timeout=TIMEOUT)
        if md5s.returncode == 0:
            break
    else:
        return [(*size, None) for size in sizes], oracle_error(md5s.stderr)
    hashes = [line.rsplit(',', 1)[-1].strip() for line in md5s.stdout.decode().splitlines()
              if line.strip() and not line.startswith('#')]
    if len(sizes) != len(hashes):
        return None, f'ffprobe lists {len(sizes)} frames, framemd5 {len(hashes)}'
    return [(*size, md5) for size, md5 in zip(sizes, hashes)], None


def oracle_error(stderr):
    """The last lines of FFmpeg's error output, without the addresses that
    change from run to run."""
    lines = re.sub(r' @ 0x[0-9a-f]+', '', stderr.decode(errors='replace')).strip().splitlines()
    negotiation = [line.strip() for line in lines if line.strip().startswith(('Link ', 'src:', 'dst:'))]
    return ' / '.join(negotiation[-6:] + lines[-4:])


def oracle_segments(ffmpeg, path, options, changes):
    """The oracle's output frames, and the errors of the pieces whose frames
    it gives without MD5s, decoding the stream in pieces cut where the format
    changes, which one FFmpeg output cannot follow. None for the frames when
    a piece gives none."""
    frames, errors = [], []
    pieces = segments(path.read_bytes(), options['annexb'], changes) if changes else [None]
    for i, piece in enumerate(pieces):
        part = path if piece is None else path.with_name(f'{path.name}.{i}')
        if piece is not None:
            part.write_bytes(piece)
        theirs, error = oracle_frames(ffmpeg, part, options)
        if piece is not None:
            part.unlink()
        if theirs is None:
            return None, [f'piece {i}: {error}']
        if error:
            errors.append(f'piece {i}: {error}')
        frames += theirs
    return frames, errors


def run_native(native, stream, options):
    command = [str(native), str(stream)]
    if options['annexb']:
        command.append('--annexb')
    if options['all_layers']:
        command.append('--all-layers')
    command += ['--operating-point', str(options['operating_point'])]
    if not options.get('film_grain', True):
        command.append('--no-film-grain')
    started = time.monotonic()
    result = subprocess.run(command, capture_output=True, timeout=TIMEOUT)
    seconds = time.monotonic() - started
    threaded = subprocess.run([*command, '--threads', str(THREADS)], capture_output=True, timeout=TIMEOUT)
    return result, seconds, threads_differ(result, threaded)


def threads_differ(one, many):
    """The problem of a decode with `THREADS` threads whose lines or exit
    status are not those of one thread."""
    if (one.returncode, one.stdout) == (many.returncode, many.stdout):
        return []
    lines = zip(one.stdout.decode().splitlines(), many.stdout.decode().splitlines())
    first = next((i for i, (a, b) in enumerate(lines) if a != b), 'past the shorter output')
    return [f'{THREADS} threads differ from one: exit status {many.returncode} for {one.returncode}, line {first}']


def run(args):
    data = json.loads(pathlib.Path(args.plan).read_text())
    if data['source'] != SOURCE:
        raise SystemExit('the plan was made from another source')
    ffmpeg = oracle_pin_bin(args.oracle_bin)
    work = pathlib.Path(args.work)
    work.mkdir(parents=True, exist_ok=True)
    assignment = shard_of(data['streams'], args.shards)
    results = []
    for s in data['streams']:
        if assignment[(s['group'], s['stream'])] != args.shard:
            continue
        if args.select and not re.search(args.select, f'{s["group"]}/{s["stream"]}'):
            continue
        member = Member(*s['member'])
        path = work / s['stream']
        path.write_bytes(member.read())
        results.extend(judge(s, path, args.native, ffmpeg))
        path.unlink()
        print(f'{s["group"]}/{s["stream"]}: {sum(1 for r in results if r["stream"] == s["stream"] and r["problems"])} '
              f'configurations with problems', flush=True)
    pathlib.Path(args.out).write_text(json.dumps(
        {'shard': args.shard, 'shards': args.shards, 'select': args.select or None, 'results': results}, indent=0))


def oracle_pin_bin(directory):
    directory = pathlib.Path(directory)
    problems = list(oracle_pin.verify_bin(directory))
    if problems:
        raise SystemExit('; '.join(problems))
    return directory / 'ffmpeg'


def judge(s, path, native, ffmpeg):
    """The result of each configuration of stream `s`, at `path`."""
    key = {'group': s['group'], 'stream': s['stream']}
    if s['error']:
        options = s['configurations'][0]
        result, seconds, differs = run_native(native, path, options)
        problems = differs if result.returncode in (0, NATIVE_FAILURE) else [
            f'native exit status {result.returncode}: {result.stderr.decode(errors="replace")[-500:]}']
        return [{**key, 'command': options['command'], 'seconds': seconds, 'problems': problems}]
    decoded = {}
    count = None
    results = []
    for options in sorted(s['configurations'], key=lambda c: c['operating_point']):
        op = options['operating_point']
        if count is not None and op >= count:
            op = 0
        variant = (options['annexb'], options['all_layers'], op)
        if variant not in decoded:
            result, seconds, differs = run_native(native, path, {**options, 'operating_point': op})
            native_run = native_output(result.stdout.decode())
            frames = native_run['frames']
            if count is None:
                count = max(native_run['operating_points'], default=1)
            problems = differs
            if result.returncode != 0:
                problems.append(f'native exit status {result.returncode}: '
                                f'{native_run["error"] or result.stderr.decode()[-500:]}')
            theirs, errors = oracle_segments(
                ffmpeg, path, {**options, 'operating_point': op, 'identity_matrix': native_run['identity_matrix']},
                native_run['format_changes'])
            if theirs is None:
                problems.append(f'the oracle gives no frames: {errors[0]}')
            else:
                problems += compare_frames(frames, theirs)
                problems += [f'{NO_MD5}{error}' for error in errors]
            decoded[variant] = {'output': native_run['output'], 'output_luma': native_run['output-luma'],
                                'problems': problems, 'seconds': seconds,
                                'frames': len(frames),
                                'native_frames': [[*f, k] for f, k in zip(frames, native_run['kinds'])][:40],
                                'oracle_frames': (theirs or [])[:40]}
        d = decoded[variant]
        problems = list(d['problems'])
        detail = {}
        if d['output_luma'] == options['md5'] != d['output']:
            detail['reference_hashes_monochrome_as'] = 'luma'
        elif d['output'] == options['md5'] != d['output_luma']:
            detail['reference_hashes_monochrome_as'] = '4:2:0'
        if options['md5'] not in (d['output'], d['output_luma']):
            problems.append(f'output MD5 {d["output"]}, reference {options["md5"]}')
            if 'without_grain' not in d:
                plain, *_ = run_native(native, path, {**options, 'operating_point': op, 'film_grain': False})
                plain_run = native_output(plain.stdout.decode())
                d['without_grain'] = (plain_run['output'], plain_run['output-luma'])
            detail = {'native_frames': d['native_frames'], 'oracle_frames': d['oracle_frames'],
                      'without_grain_matches': options['md5_no_film_grain'] in d['without_grain']}
        elif d['problems']:
            detail.update(native_frames=d['native_frames'], oracle_frames=d['oracle_frames'])
        if d.setdefault('described', False):
            detail.pop('native_frames', None)
            detail.pop('oracle_frames', None)
        d['described'] = d['described'] or bool(detail)
        results.append({**key, 'command': options['command'], 'variant': variant_name(*variant), 'seconds': d['seconds'],
                        'frames': d['frames'], 'problems': problems, **detail})
    return results


def variant_name(annexb, all_layers, operating_point):
    return ' '.join([*['annexb'] * annexb, *['all-layers'] * all_layers, f'op {operating_point}'])


OMITS = 'the oracle omits output frame '
NO_MD5 = 'the oracle gives no MD5s: '

# What FFmpeg's threads log as they stop after a failed format negotiation, in
# an order that changes from run to run, so that oracle_error keeps some of it.
CLOSING = frozenset({
    '[vf#0:0] Terminating thread with return code -38 (Function not implemented)',
    '[vost#0:0/rawvideo] [enc:rawvideo] Could not open encoder before EOF',
    '[vost#0:0/rawvideo] Task finished with error code: -22 (Invalid argument)',
    '[vost#0:0/rawvideo] Terminating thread with return code -22 (Invalid argument)',
    '[out#0/framemd5] Nothing was written into output file, because at least one of its streams received no packets.',
})


def stable(problem):
    """A failed format negotiation by its cause, the filter links and the
    color spaces each side takes, without the CLOSING lines. Every other line
    stays, and so does the whole of any other problem."""
    if not re.match(rf'{NO_MD5}piece \d+: Link ', problem):
        return problem
    return ' / '.join(line for line in problem.split(' / ') if line not in CLOSING)


def compare_frames(ours, theirs):
    """Nothing when the frames are equal in order, a frame whose MD5 the
    oracle does not give being compared by size and format. When the oracle's
    frames are ours without some of them, those omitted; the others are then
    equal. Otherwise the first difference."""
    def same(a, b):
        return a[:3] == b[:3] and b[3] in (None, a[3])
    omitted, at = [], 0
    for i, frame in enumerate(ours):
        if at < len(theirs) and same(frame, theirs[at]):
            at += 1
        else:
            omitted.append(i)
    if at == len(theirs):
        return [f'{OMITS}{i} of {len(ours)}: {ours[i]}' for i in omitted]
    first = next((i for i, (a, b) in enumerate(zip(ours, theirs)) if not same(a, b)), min(len(ours), len(theirs)))
    return [f'{len(ours)} output frames, the oracle {len(theirs)}; frame {first}: '
            f'{ours[first] if first < len(ours) else None}, the oracle '
            f'{theirs[first] if first < len(theirs) else None}']


def incomplete(plan, shards, select):
    """How the shards' results differ from the plan: each shard once, all of
    one split and of `select`, each with the reference commands of its
    streams, each once."""
    split = {s['shards'] for s in shards}
    if len(split) != 1:
        return [f'results of splits into {sorted(split)} shards']
    split, = split
    found = sorted(s['shard'] for s in shards)
    if found != list(range(split)):
        return [f'shards {found}, not each of {split} once']
    assignment = shard_of(plan['streams'], split)
    expected = {i: [] for i in range(split)}
    for s in plan['streams']:
        k = (s['group'], s['stream'])
        if not select or re.search(select, '/'.join(k)):
            commands = s['configurations'][:1] if s['error'] else s['configurations']
            expected[assignment[k]] += [(*k, c['command']) for c in commands]
    problems = []
    for shard in shards:
        i = shard['shard']
        if shard['select'] != select:
            problems.append(f'shard {i} selected {shard["select"]!r}, not {select!r}')
        want = collections.Counter(expected[i])
        got = collections.Counter((r['group'], r['stream'], r['command']) for r in shard['results'])
        problems += [f'shard {i}: no result of {"/".join(k)}' for k in sorted((want - got))]
        problems += [f'shard {i}: an unexpected result of {"/".join(k)}' for k in sorted((got - want))]
    return problems


def report(args):
    """Fails when the results are not those of the plan, on a problem that is
    not the recorded divergence of its stream and variant, and on a recorded
    divergence that changed or disappeared. Only frames the oracle omits,
    with every other frame equal, and frames it gives no MD5 of can be
    recorded: any other problem fails. Problems are compared as `stable`
    gives them."""
    plan = json.loads(pathlib.Path(args.plan).read_text())
    if plan['source'] != SOURCE:
        raise SystemExit('the plan was made from another source')
    shards = [json.loads(pathlib.Path(path).read_text()) for path in args.results]
    results = [r for s in shards for r in s['results']]
    known = {}
    for d in json.loads(pathlib.Path(args.divergences).read_text()):
        if args.select and not re.search(args.select, f'{d["group"]}/{d["stream"]}'):
            continue
        for p in d['problems']:
            if not p['problem'].startswith((OMITS, NO_MD5)):
                raise SystemExit(f'{d["group"]}/{d["stream"]}: not a divergence of the oracle: {p["problem"]}')
            for variant in p['variants']:
                known.setdefault((d['group'], d['stream'], variant), set()).add(p['problem'])
    failures = incomplete(plan, shards, args.select or None)
    seen = set()
    for r in results:
        k = (r['group'], r['stream'], r.get('variant'))
        seen.add(k)
        problems = {stable(p) for p in r['problems']}
        for problem in sorted(problems - known.get(k, set())):
            failures.append(f'{r["group"]}/{r["stream"]} {r["command"]}: {problem}')
        for problem in sorted(known.get(k, set()) - problems):
            failures.append(f'{r["group"]}/{r["stream"]} {r["command"]}: recorded, but gone: {problem}')
    failures += [f'{"/".join(k[:2])} {k[2]}: recorded, but not run' for k in sorted(known.keys() - seen)]
    print(f'{len({(r["group"], r["stream"]) for r in results})} streams, {len(results)} reference commands, '
          f'{sum(r.get("frames", 0) for r in results)} output frames, {len(failures)} failures, '
          f'{len({k[:2] for k in known})} streams with recorded divergences'
          + (f', only the streams that match {args.select!r}' if args.select else ''))
    for line in failures[:200]:
        print(line)
    if failures:
        raise SystemExit(1)


def main():
    parser = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    sub = parser.add_subparsers(dest='command', required=True)
    p = sub.add_parser('plan')
    p.add_argument('--out', required=True)
    r = sub.add_parser('run')
    r.add_argument('--plan', required=True)
    r.add_argument('--shard', type=int, required=True)
    r.add_argument('--shards', type=int, required=True)
    r.add_argument('--native', required=True)
    r.add_argument('--oracle-bin', required=True)
    r.add_argument('--work', required=True)
    r.add_argument('--out', required=True)
    r.add_argument('--select', help='only the streams whose GROUP/STREAM matches this regular expression')
    o = sub.add_parser('report')
    o.add_argument('--plan', required=True)
    o.add_argument('--divergences', required=True)
    o.add_argument('--select', help='the regular expression the run was given')
    o.add_argument('results', nargs='+')
    args = parser.parse_args()
    {'plan': plan, 'run': run, 'report': report}[args.command](args)


if __name__ == '__main__':
    main()
