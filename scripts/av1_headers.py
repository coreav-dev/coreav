#!/usr/bin/env python3
"""AV1 milestone 1 to 3 gates (docs/design/av1-decoder.md, "Gate G1",
"Gate G2" and "Gate G3"): every syntax element CoreAV's OBU reader reads,
every frame header's sizes and every frame a stream shows, compared with
the pinned oracle; the tiles of every intra frame, decoded through their
exit process; and the samples of every intra frame they reconstruct,
compared with the oracle's frame MD5s.

    av1_headers.py fetch --out DIR
    av1_headers.py generate --oracle-bin DIR --out DIR
    av1_headers.py oracle --oracle-bin DIR --out DIR STREAM...
    av1_headers.py compare --native BIN --oracle-out DIR --out FILE STREAM...

`fetch` downloads the published test vectors of
crates/coreav-av1/tests/data/vectors.json with their MD5 lists, keeping
files already there, and checks each against the manifest's SHA-256.
`generate` encodes the registered recipes (RECIPES) with the oracle's AV1
encoder. `oracle` records, for each stream, the oracle's `trace_headers`
log, its `ffprobe -show_frames` list and its `framemd5` list. `compare`
runs the native example (`crates/coreav-av1/examples/headers.rs`) on each
stream and compares; it writes a JSON summary and exits 1 when any stream
differs, an intra frame's tiles are not decoded, or no tile is decoded,
and with --require-pictures when no frame's samples were compared. Each
frame whose samples the native decoder gives out must have the oracle's
MD5; in the streams whose names start with `filters-off` (FILTERS_OFF and
the random frames of the coreav-av1 test `write_random_streams`), whose
in-loop filters are off, every intra frame must, except one that allows
screen content tools and has palette or intra block copy blocks, and at
least one frame must be compared. Intra frames whose samples are not
compared are counted and listed by stream, frame and reason. Python standard
library only.
"""

import argparse
import hashlib
import json
import pathlib
import re
import subprocess
import sys
import time
import urllib.request

ROOT = pathlib.Path(__file__).resolve().parents[1]
sys.path.insert(0, str(ROOT / 'scripts'))
import oracle_pin  # noqa: E402
from oracle_audio import INPUT_ARGS as AUDIO_DECODE_INPUT  # noqa: E402

TIMEOUT = 600
MANIFEST = ROOT / 'crates' / 'coreav-av1' / 'tests' / 'data' / 'vectors.json'

SOURCE = ('-f', 'lavfi', '-i', 'testsrc2=size=352x288:rate=25', '-frames:v', '10')
WIDE = ('-f', 'lavfi', '-i', 'testsrc2=size=1280x720:rate=25', '-frames:v', '6')
SVT = ('-c:v', 'libsvtav1', '-preset', '10')
SMALL = ('-f', 'lavfi', '-i', 'testsrc2=size=176x144:rate=25', '-frames:v', '6')
AOM = ('-c:v', 'libaom-av1', '-cpu-used', '6')
# Sources and settings of the streams whose in-loop filters are off, every
# frame a key frame.
FRACTAL = ('-f', 'lavfi', '-i', 'mandelbrot=size=352x288:rate=25', '-frames:v', '4')
NOISY = ('-f', 'lavfi', '-i', 'testsrc2=size=352x288:rate=25', '-vf', 'noise=alls=30:allf=t', '-frames:v', '4')
INTRA_OFF = 'enable-dlf=0:enable-cdef=0:enable-restoration=0:keyint=1:scm=0'
SMALL_NOISY = ('-f', 'lavfi', '-i', 'testsrc2=size=176x144:rate=25', '-vf', 'noise=alls=30:allf=t', '-frames:v', '3')
AOM_INTRA_OFF = ('-g', '1', '-aom-params', 'loopfilter-control=0:enable-cdef=0:enable-restoration=0')

# Each recipe reaches syntax the published test vectors use rarely or not
# at all. A recipe that fails to encode fails the gate.
RECIPES = {
    'random-access': SOURCE + SVT,
    '10-bit': SOURCE + ('-pix_fmt', 'yuv420p10le') + SVT,
    'tiles': WIDE + SVT + ('-svtav1-params', 'tile-columns=2:tile-rows=1'),
    'film-grain': SOURCE + SVT + ('-svtav1-params', 'film-grain=10'),
    'superres': SOURCE + SVT + ('-svtav1-params', 'superres-mode=1:superres-denom=12'),
    'resize': SOURCE + SVT + ('-svtav1-params', 'resize-mode=1:resize-denom=12'),
    'dynamic-resize': SOURCE + SVT + ('-svtav1-params', 'resize-mode=4'),
    'screen-content': SOURCE + ('-c:v', 'libsvtav1', '-preset', '8', '-svtav1-params', 'scm=1'),
    'quantizer-matrices': SOURCE + SVT + ('-svtav1-params', 'enable-qm=1'),
    'lossless': SOURCE + SVT + ('-svtav1-params', 'lossless=1'),
    'low-delay': SOURCE + SVT + ('-svtav1-params', 'pred-struct=1'),
    'switch-frames': SOURCE + SVT + ('-svtav1-params', 'sframe-dist=4:sframe-mode=1:pred-struct=1'),
    'filters-off': SOURCE + SVT + ('-svtav1-params', 'enable-dlf=0:enable-cdef=0:enable-restoration=0'),
    'overlays': SOURCE + ('-c:v', 'libsvtav1', '-preset', '8', '-svtav1-params', 'enable-overlays=1'),
    'hdr-metadata': SOURCE + ('-pix_fmt', 'yuv420p10le') + SVT + (
        '-svtav1-params',
        'color-primaries=9:transfer-characteristics=16:matrix-coefficients=9:'
        'mastering-display=G(0.2650,0.6900)B(0.1500,0.0600)R(0.6800,0.3200)'
        'WP(0.3127,0.3290)L(1000.0,0.0001):content-light=1000,400'),
    'still-picture': ('-f', 'lavfi', '-i', 'testsrc2=size=352x288', '-frames:v', '1') + SVT + (
        '-svtav1-params', 'avif=1'),
    'loop-restoration': SOURCE + ('-c:v', 'libsvtav1', '-preset', '4', '-svtav1-params',
                                  'enable-restoration=1'),
    'intra-refresh': SOURCE + SVT + ('-svtav1-params', 'irefresh-type=1:keyint=5'),
    '444': SMALL + ('-pix_fmt', 'yuv444p') + AOM,
    'gbr': SMALL + ('-pix_fmt', 'gbrp') + AOM,
    '422-10-bit': SMALL + ('-pix_fmt', 'yuv422p10le') + AOM,
    '12-bit': SMALL + ('-pix_fmt', 'yuv420p12le') + AOM,
    'monochrome': SMALL + ('-pix_fmt', 'gray') + AOM,
    'error-resilient': SMALL + AOM + ('-aom-params', 'error-resilient=1:frame-parallel=1'),
    'palette-intrabc': SMALL + AOM + ('-aom-params', 'tune-content=screen:enable-palette=1:enable-intrabc=1',
                                      '-g', '1'),
    'reference-scaling': SMALL + AOM + ('-aom-params', 'resize-mode=3'),
    'no-order-hint': SMALL + AOM + ('-aom-params', 'reduced-tx-type-set=1:enable-order-hint=0'),
    'segmentation': SMALL + AOM + ('-aom-params', 'aq-mode=1'),
    'delta-lf': SMALL + AOM + ('-aom-params', 'delta-lf-mode=1:cdf-update-mode=0'),
    'filters-off-intra': SOURCE + SVT + ('-svtav1-params', INTRA_OFF),
    'filters-off-preset-2': FRACTAL + ('-c:v', 'libsvtav1', '-preset', '2', '-svtav1-params', INTRA_OFF),
    'filters-off-preset-5': NOISY + ('-c:v', 'libsvtav1', '-preset', '5', '-svtav1-params', INTRA_OFF),
    'filters-off-crf-5': FRACTAL + SVT + ('-crf', '5', '-svtav1-params', INTRA_OFF),
    'filters-off-crf-63': FRACTAL + SVT + ('-crf', '63', '-svtav1-params', INTRA_OFF),
    'filters-off-10-bit': NOISY + ('-pix_fmt', 'yuv420p10le', '-c:v', 'libsvtav1', '-preset', '3', '-crf', '20',
                                   '-svtav1-params', INTRA_OFF),
    'filters-off-quantizer-matrices': FRACTAL + SVT + (
        '-svtav1-params', INTRA_OFF + ':enable-qm=1:qm-min=0:qm-max=15'),
    'filters-off-lossless': NOISY + SVT + ('-svtav1-params', 'lossless=1:keyint=1:scm=0'),
    'filters-off-superblock-128': NOISY + ('-c:v', 'libsvtav1', '-preset', '4', '-svtav1-params',
                                           INTRA_OFF + ':sb-size=128'),
    'filters-off-tiles': ('-f', 'lavfi', '-i', 'mandelbrot=size=1280x720:rate=25', '-frames:v', '2') + SVT + (
        '-svtav1-params', INTRA_OFF + ':tile-columns=2:tile-rows=2'),
    'filters-off-odd-size': ('-f', 'lavfi', '-i', 'mandelbrot=size=342x270:rate=25', '-frames:v', '3') + SVT + (
        '-svtav1-params', INTRA_OFF),
    'filters-off-tiny': ('-f', 'lavfi', '-i', 'testsrc2=size=66x34:rate=25', '-frames:v', '3') + SVT + (
        '-svtav1-params', INTRA_OFF),
    'filters-off-delta-q': NOISY + SVT + ('-svtav1-params', INTRA_OFF + ':aq-mode=1'),
    'filters-off-aom': SMALL_NOISY + ('-c:v', 'libaom-av1', '-cpu-used', '2') + AOM_INTRA_OFF,
    'filters-off-444': SMALL_NOISY + ('-pix_fmt', 'yuv444p') + AOM + AOM_INTRA_OFF,
    'filters-off-gbr': SMALL_NOISY + ('-pix_fmt', 'gbrp') + AOM + AOM_INTRA_OFF,
    'filters-off-422-10-bit': SMALL_NOISY + ('-pix_fmt', 'yuv422p10le') + AOM + AOM_INTRA_OFF,
    'filters-off-12-bit': SMALL_NOISY + ('-pix_fmt', 'yuv420p12le') + AOM + AOM_INTRA_OFF,
    'filters-off-monochrome': SMALL_NOISY + ('-pix_fmt', 'gray') + AOM + AOM_INTRA_OFF,
}
# The streams whose in-loop filters are off (gate G3), by name: each of
# their intra frames must equal the oracle's, unless it allows screen
# content tools. FILTERS_OFF are the recipes among them.
FILTERS_OFF_PREFIX = 'filters-off'
FILTERS_OFF = {name for name in RECIPES if name.startswith(FILTERS_OFF_PREFIX)}

# Native names that the oracle's trace prints with a value of its own
# derivation, under the name given: only their position and bits are
# compared.
ALIASES = {
    'increment_tile_cols_log2': 'tile_cols_log2',
    'increment_tile_rows_log2': 'tile_rows_log2',
    'tx_mode_select': 'tx_mode',
    'lr_unit_shift': 'lr_unit_shift',
    'subexp_more_bits': 'subexp_more_bits',
}
# Native names that the oracle's trace spells otherwise, with the same value.
RENAMED = {
    'tile_size_bytes_minus_1': 'tile_size_bytes_minus1',
    'delta_frame_id_minus_1': 'delta_frame_id_minus1',
}
# Native elements the oracle's trace does not print: the tile sizes, which
# it reads with the tile data.
UNTRACED = {'tile_size_minus_1'}
# Elements the specification reads one bit at a time and the oracle's trace
# prints as one element of all their bits.
JOINED = {'increment_tile_cols_log2', 'increment_tile_rows_log2', 'subexp_more_bits'}
# Elements the oracle's trace prints without their indices.
UNINDEXED = {'subexp_final_bits', 'subexp_more_bits', 'subexp_bits'}
# Elements the oracle's trace prints as the last bits of the element before.
FOLDED = {'lr_unit_extra_shift': 'lr_unit_shift'}

# The values of `frame_type` whose frames are intra frames (6.8.2).
KEY_FRAME = 0
INTRA_ONLY_FRAME = 2

TRACE_LINE = re.compile(r'^\[trace_headers @ 0x[0-9a-f]+\] (.*)$')
ELEMENT = re.compile(r'^(\d+)\s+(\S+)\s+([01]+)\s+=\s+(-?\d+)$')
FRAME = re.compile(r'^Frame \d+:\s+size (\d+)x(\d+)\s+upscaled (\d+)\s+render (\d+)x(\d+)\s+'
                   r'subsample (\d)x(\d)\s+bitdepth (\d+)\s+tiles (\d+)x(\d+)\.$')


def run(command):
    return subprocess.run(command, check=True, capture_output=True, timeout=TIMEOUT)


def oracle(directory):
    directory = pathlib.Path(directory)
    problems = list(oracle_pin.verify_bin(directory))
    if problems:
        raise SystemExit('; '.join(problems))
    return directory / 'ffmpeg', directory / 'ffprobe'


def sha256(path):
    return hashlib.sha256(pathlib.Path(path).read_bytes()).hexdigest()


def fetch(args):
    manifest = json.loads(MANIFEST.read_text())
    out = pathlib.Path(args.out)
    out.mkdir(parents=True, exist_ok=True)
    count = 0
    for vector in manifest['vectors']:
        for name, digest in ((vector['name'], vector['sha256']),
                             (vector['name'] + '.md5', vector['md5_sha256'])):
            path = out / name
            if not (path.exists() and sha256(path) == digest):
                for attempt in range(4):
                    try:
                        with urllib.request.urlopen(manifest['source'] + name, timeout=60) as response:
                            path.write_bytes(response.read())
                        break
                    except OSError:
                        if attempt == 3:
                            raise
                        time.sleep(5 * (attempt + 1))
            if sha256(path) != digest:
                raise SystemExit(f'{name}: SHA-256 differs from the manifest')
            count += 1
    print(f'{count} files match the manifest')


def generate(args):
    ffmpeg, _ = oracle(args.oracle_bin)
    out = pathlib.Path(args.out)
    out.mkdir(parents=True, exist_ok=True)
    for name, recipe in RECIPES.items():
        path = out / f'{name}.ivf'
        run([str(ffmpeg), '-hide_banner', '-nostdin', '-loglevel', 'error', '-y', *recipe,
             '-f', 'ivf', str(path)])
        print(f'{name}: {sha256(path)}')


def stream_key(stream):
    return sha256(stream)[:16]


def record_oracle(args):
    ffmpeg, ffprobe = oracle(args.oracle_bin)
    out = pathlib.Path(args.out)
    out.mkdir(parents=True, exist_ok=True)
    for stream in args.streams:
        key = stream_key(stream)
        trace = run([str(ffmpeg), '-hide_banner', '-nostdin', '-loglevel', 'debug', '-i', stream,
                     '-map', '0:v:0', '-c', 'copy', '-bsf:v', 'trace_headers', '-f', 'null', '-'])
        (out / f'{key}.trace').write_bytes(trace.stderr)
        frames = run([str(ffprobe), '-v', 'error', '-select_streams', 'v:0', '-show_entries',
                      'frame=width,height,pix_fmt', '-of', 'json', stream])
        (out / f'{key}.frames.json').write_bytes(frames.stdout)
        md5s = run([str(ffmpeg), '-hide_banner', '-nostdin', '-loglevel', 'error', *AUDIO_DECODE_INPUT, '-i', stream,
                    '-map', '0:v:0', '-fps_mode', 'passthrough', '-f', 'framemd5', '-'])
        (out / f'{key}.framemd5').write_bytes(md5s.stdout)
        if stream.endswith('.mkv'):
            # The native reader takes IVF; the packets are copied unchanged.
            run([str(ffmpeg), '-hide_banner', '-nostdin', '-loglevel', 'error', '-y', '-i', stream,
                 '-map', '0:v:0', '-c', 'copy', '-f', 'ivf', str(out / f'{key}.ivf')])


KEY_FRAME, INTRA_ONLY_FRAME = 0, 2
SELECT_SCREEN_CONTENT_TOOLS = 2


def oracle_trace(text):
    """The elements and frame summaries of every packet, after the
    extradata the demuxer traces first, and the oracle's facts of each
    summarised frame: whether it is an intra frame (`FrameIsIntra`), from a
    `frame_type` of KEY_FRAME or INTRA_ONLY_FRAME or a reduced still picture
    header, which has no `frame_type` and only key frames; and whether it
    allows screen content tools, from `allow_screen_content_tools` or the
    value the sequence header forces. A frame header copy, with no
    `frame_type` of its own, is the frame before it; a fact the headers do
    not give is None."""
    elements, frames, facts = [], [], []
    started = False
    frame_type = None
    reduced = False
    force_screen_content_tools = None
    screen = None
    for raw in text.splitlines():
        match = TRACE_LINE.match(raw)
        if not match:
            continue
        line = match.group(1).strip()
        if line.startswith('Packet:'):
            started = True
            continue
        element = ELEMENT.match(line)
        if element:
            position, name, bits, value = element.groups()
            name = name.rsplit('.', 1)[-1]
            if name == 'seq_choose_screen_content_tools':
                force_screen_content_tools = SELECT_SCREEN_CONTENT_TOOLS if int(value) else None
            elif name == 'seq_force_screen_content_tools':
                force_screen_content_tools = int(value)
            elif name == 'reduced_still_picture_header':
                reduced = int(value) == 1
            elif name == 'frame_type':
                frame_type = int(value)
            elif name == 'allow_screen_content_tools':
                screen = int(value) == 1
            if started:
                elements.append((int(position), name, bits, int(value)))
            continue
        if not started:
            continue
        frame = FRAME.match(line)
        if frame:
            # The oracle prints subsampling as the divisor and tiles as rows by columns.
            w, h, up, rw, rh, sx, sy, depth, rows, cols = (int(v) for v in frame.groups())
            frames.append((w, h, up, rw, rh, sx.bit_length() - 1, sy.bit_length() - 1, depth, cols, rows))
            if frame_type is not None or reduced:
                intra = frame_type in (None, KEY_FRAME, INTRA_ONLY_FRAME)
                if screen is None and force_screen_content_tools in (0, 1):
                    screen = force_screen_content_tools == 1
                facts.append((intra, screen))
            else:
                facts.append(facts[-1] if facts else (None, None))
            frame_type = None
            screen = None
    return elements, frames, facts


def native_output(text, delimiters=True):
    """The native reader's record; without the temporal delimiters' elements
    if not `delimiters`. Each shown frame comes with the index of the frame
    header it completes, or None when `show_existing_frame` shows it; each
    frame's samples are its state and the MD5 of final samples."""
    elements, frames, shown, tiles, samples = [], [], [], [], {}
    error = None
    unit = -1
    obu = None
    for line in text.splitlines():
        kind, _, rest = line.partition(' ')
        if kind == 'unit':
            unit += 1
        elif kind == 'obu':
            obu = rest.split(' ')[0]
        elif kind == 'element':
            if not delimiters and obu == 'temporal_delimiter':
                continue
            position, name, width, raw, value = rest.split(' ')
            width = int(width)
            bits = format(int(raw), f'0{width}b') if 0 < width <= 64 else None
            elements.append((int(position), name, bits, int(value), width))
        elif kind == 'frame':
            frames.append(tuple(int(v) for v in rest.split(' ')))
        elif kind == 'shown':
            fields = tuple(int(v) for v in rest.split(' '))
            shown.append((unit, fields, None if fields[6] else len(frames) - 1))
        elif kind == 'tiles':
            first, last, data = rest.split(' ')
            tiles.append((len(frames) - 1, int(last) - int(first) + 1, data))
        elif kind == 'samples':
            state, _, md5 = rest.partition(' ')
            samples[len(frames) - 1] = (state, md5 or None)
        elif kind == 'error':
            error = rest
    return elements, frames, shown, tiles, samples, error


def pixel_format(bit_depth, ssx, ssy, mono, matrix):
    suffix = '' if bit_depth == 8 else f'{bit_depth}le'
    if mono:
        return 'gray' + suffix
    if (ssx, ssy) == (0, 0) and matrix == 0:
        return 'gbrp' + suffix
    layout = {(1, 1): '420', (1, 0): '422', (0, 0): '444'}.get((ssx, ssy), '440')
    return f'yuv{layout}p{suffix}'


def join_runs(elements):
    """Consecutive elements of a JOINED name, and a FOLDED element with the
    one before it, as one element of their bits."""
    joined = []
    for element in elements:
        position, name, bits, value, width = element
        last = joined[-1] if joined else None
        into = name if re.sub(r'\[.*$', '', name) in JOINED else FOLDED.get(name)
        if into and last and last[1] == into and last[0] + last[4] == position:
            joined[-1] = (last[0], into, last[2] + bits, value, last[4] + width)
        else:
            joined.append(element)
    return joined


def compare_elements(native, theirs):
    """The first difference between the native elements and the oracle's,
    or None. Elements of no bits are dropped from both."""
    native = join_runs([e for e in native if e[4] > 0 and re.sub(r'\[.*$', '', e[1]) not in UNTRACED])
    theirs = [e for e in theirs if e[2]]
    for index, (mine, other) in enumerate(zip(native, theirs)):
        position, name, bits, value, _ = mine
        o_position, o_name, o_bits, o_value = other
        base = re.sub(r'\[.*$', '', name)
        alias = ALIASES.get(base)
        renamed = alias or RENAMED.get(base)
        expected_name = (renamed or base) + ('' if base in UNINDEXED else name[len(base):])
        if (position, expected_name) != (o_position, o_name) or (bits is not None and bits != o_bits) \
                or (alias is None and value != o_value):
            return (f'element {index}: native {position} {name} {bits} = {value}, '
                    f'oracle {o_position} {o_name} {o_bits} = {o_value}')
    if len(native) != len(theirs):
        return f'{len(native)} native elements, {len(theirs)} in the oracle trace'
    return None


def tile_dispositions(frames, tiles):
    """What happened to the tiles of each frame: {frame: disposition} and the
    problems found. Every frame's tile groups must cover its tile count
    (`TileCols * TileRows`) with one disposition."""
    counts, kinds, problems = {}, {}, []
    for frame, count, data in tiles:
        if not 0 <= frame < len(frames):
            problems.append(f'tile records before any frame header: {count} tiles {data}')
            continue
        counts[frame] = counts.get(frame, 0) + count
        kinds.setdefault(frame, set()).add(data)
    dispositions = {}
    for frame, f in enumerate(frames):
        want = f[8] * f[9]
        got = counts.get(frame, 0)
        kind = kinds.get(frame, set())
        if got != want:
            problems.append(f'frame {frame}: tile records for {got} of its {want} tiles')
        elif len(kind) != 1:
            problems.append(f'frame {frame}: tiles both {" and ".join(sorted(kind))}')
        else:
            dispositions[frame] = next(iter(kind))
    return dispositions, problems


def intra_dispositions(dispositions, intra):
    """The intra frames decoded, those not decoded as (frame, disposition),
    and the problems, judging each frame's disposition by whether the
    oracle's trace makes it an intra frame (`intra`, from `oracle_trace`):
    an intra frame must be decoded and an inter frame reported as one."""
    decoded, not_decoded, problems = 0, [], []
    for frame, data in sorted(dispositions.items()):
        is_intra = intra[frame] if frame < len(intra) else None
        if is_intra is None:
            problems.append(f'frame {frame}: the oracle trace gives no frame type')
        elif is_intra and data == 'decoded':
            decoded += 1
        elif is_intra:
            not_decoded.append((frame, data))
            problems.append(f'intra frame {frame} not decoded: {data}')
        elif data != 'inter-frame':
            problems.append(f'inter frame {frame} reported {data}')
    return decoded, not_decoded, problems


def shown_frames(shown):
    """The frame the oracle outputs for each temporal unit: the last one
    shown, which is the highest spatial layer, with the index of the frame
    header it completes (None for `show_existing_frame`)."""
    by_unit = {}
    for unit, frame, source in shown:
        by_unit[unit] = (frame, source)
    return [by_unit[u] for u in sorted(by_unit)]


def framemd5(text):
    """The MD5 of each frame of a `framemd5` list, in order."""
    return [line.rsplit(',', 1)[-1].strip() for line in text.splitlines() if line.strip() and not line.startswith('#')]


def picture_dispositions(dispositions, samples, outputs, oracle_md5s, filters_off, facts):
    """The number of intra frames whose samples equal the oracle's, the
    intra frames not compared with why, and the problems found, for the
    frames the oracle's `facts` (oracle_trace) make intra and whose tiles
    were decoded (intra_dispositions judges the others). `outputs` are the
    shown frames' sources (shown_frames), whose MD5s are `oracle_md5s` in
    order. Samples left unpredicted (palette or intra block copy) are listed
    only in a frame whose headers allow screen content tools; in a stream
    whose in-loop filters are off, every other intra frame must be
    compared."""
    output_of = {source: i for i, source in enumerate(outputs) if source is not None}
    equal, listed, problems = 0, [], []
    for frame, data in sorted(dispositions.items()):
        intra, screen = facts[frame] if frame < len(facts) else (None, None)
        if data != 'decoded' or not intra:
            continue
        state, md5 = samples.get(frame, (None, None))
        if state == 'final' and frame in output_of:
            i = output_of[frame]
            theirs = oracle_md5s[i] if i < len(oracle_md5s) else None
            if md5 is not None and md5 == theirs:
                equal += 1
            else:
                problems.append(f'frame {frame} (output {i}): samples MD5 {md5}, oracle {theirs}')
            continue
        if state == 'unpredicted':
            if screen:
                listed.append((frame, 'palette or intra block copy'))
            else:
                problems.append(f'frame {frame}: samples unpredicted, but the oracle\'s headers say '
                                f'screen content tools {screen}')
            continue
        reason = {'final': 'not shown', 'unfiltered': 'in-loop filters'}.get(state)
        if reason is None:
            problems.append(f'frame {frame}: tiles decoded but samples {state}')
        elif filters_off:
            problems.append(f'frame {frame}: {reason} in a stream whose in-loop filters are off')
        else:
            listed.append((frame, reason))
    return equal, listed, problems


def compare_stream(native_bin, oracle_out, stream):
    key = stream_key(stream)
    trace_text = (oracle_out / f'{key}.trace').read_text(errors='replace')
    probe = json.loads((oracle_out / f'{key}.frames.json').read_text())
    # A Matroska stream is read from its IVF copy, whose muxer adds the
    # temporal delimiters Matroska leaves out.
    remuxed = oracle_out / f'{key}.ivf'
    native_input = str(remuxed) if remuxed.exists() else stream
    result = subprocess.run([str(native_bin), native_input], capture_output=True, timeout=TIMEOUT, text=True)
    elements, frames, shown, tiles, samples, error = native_output(result.stdout, delimiters=not remuxed.exists())
    problems = []
    if result.returncode != 0 or error:
        problems.append(f'native reader refused the stream: {error or result.stderr.strip()[:200]}')
    dispositions, tile_problems = tile_dispositions(frames, tiles)
    problems += tile_problems
    o_elements, o_frames, o_facts = oracle_trace(trace_text)
    if not o_elements:
        problems.append('the oracle trace holds no elements')
    mismatch = compare_elements(elements, o_elements)
    if mismatch:
        problems.append(mismatch)
    if not o_frames:
        problems.append('the oracle trace holds no frame summaries')
    elif frames != o_frames:
        first = next((i for i, (a, b) in enumerate(zip(frames, o_frames)) if a != b),
                     min(len(frames), len(o_frames)))
        problems.append(f'frame headers: {len(frames)} native, {len(o_frames)} oracle; first difference '
                        f'at {first}: {frames[first:first + 1]} against {o_frames[first:first + 1]}')
    intra_decoded, not_decoded, type_problems = intra_dispositions(dispositions, [i for i, _ in o_facts])
    problems += type_problems
    outputs = shown_frames(shown)
    got = [(f[0], f[1], pixel_format(f[2], f[3], f[4], f[5], f[9])) for f, _ in outputs]
    expected = [(f['width'], f['height'], f['pix_fmt']) for f in probe.get('frames', [])]
    if got != expected:
        first = next((i for i, (a, b) in enumerate(zip(got, expected)) if a != b),
                     min(len(got), len(expected)))
        problems.append(f'shown frames: {len(got)} native, {len(expected)} oracle; first difference '
                        f'at {first}: {got[first:first + 1]} against {expected[first:first + 1]}')
    oracle_md5s = framemd5((oracle_out / f'{key}.framemd5').read_text())
    if len(oracle_md5s) != len(expected):
        problems.append(f'{len(oracle_md5s)} frame MD5s from the oracle, {len(expected)} frames')
    filters_off = pathlib.Path(stream).stem.startswith(FILTERS_OFF_PREFIX)
    equal, not_compared, picture_problems = picture_dispositions(
        dispositions, samples, [source for _, source in outputs], oracle_md5s, filters_off, o_facts)
    problems += picture_problems
    if filters_off and not equal:
        problems.append('no frame compared in a stream whose in-loop filters are off')
    return {
        'stream': pathlib.Path(stream).name,
        'sha256': sha256(stream),
        'elements': len([e for e in elements if e[4] > 0]),
        'frame_headers': len(frames),
        'oracle_frame_summaries': len(o_frames),
        'shown': len(got),
        'tiles_decoded': sum(count for _, count, data in tiles if data == 'decoded'),
        'intra_frames_decoded': intra_decoded,
        'intra_frames_not_decoded': not_decoded,
        'filters_off': filters_off,
        'pictures_equal': equal,
        'intra_frames_not_compared': not_compared,
        'problems': problems,
    }


def compare(args):
    oracle_out = pathlib.Path(args.oracle_out)
    results = [compare_stream(args.native, oracle_out, s) for s in args.streams]
    failed = [r for r in results if r['problems']]
    summary = {
        'streams': len(results),
        'failed': len(failed),
        'elements': sum(r['elements'] for r in results),
        'frame_headers': sum(r['frame_headers'] for r in results),
        'shown': sum(r['shown'] for r in results),
        'tiles_decoded': sum(r['tiles_decoded'] for r in results),
        'intra_frames_decoded': sum(r['intra_frames_decoded'] for r in results),
        'intra_frames_not_decoded': sum(len(r['intra_frames_not_decoded']) for r in results),
        'pictures_equal': sum(r['pictures_equal'] for r in results),
        'pictures_equal_filters_off': sum(r['pictures_equal'] for r in results if r['filters_off']),
        'intra_frames_not_compared': sum(len(r['intra_frames_not_compared']) for r in results),
        'results': results,
    }
    out = pathlib.Path(args.out)
    out.parent.mkdir(parents=True, exist_ok=True)
    out.write_text(json.dumps(summary, indent=1) + '\n')
    for r in failed:
        print(f"{r['stream']}: " + '; '.join(r['problems']))
    print(f"{len(results) - len(failed)} of {len(results)} streams agree: {summary['elements']} elements, "
          f"{summary['frame_headers']} frame headers, {summary['shown']} shown frames")
    print(f"tiles: {summary['tiles_decoded']} decoded in {summary['intra_frames_decoded']} intra frames; "
          f"{summary['intra_frames_not_decoded']} intra frames not decoded")
    for r in results:
        for frame, why in r['intra_frames_not_compared']:
            print(f"{r['stream']}: intra frame {frame} not compared: {why}")
    print(f"samples: {summary['pictures_equal']} intra frames equal the oracle's MD5 "
          f"({summary['pictures_equal_filters_off']} in streams whose in-loop filters are off); "
          f"{summary['intra_frames_not_compared']} intra frames not compared")
    no_pictures = args.require_pictures and not summary['pictures_equal_filters_off']
    return 1 if failed or not results or not summary['tiles_decoded'] or no_pictures else 0


def main():
    parser = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    sub = parser.add_subparsers(dest='command', required=True)
    f = sub.add_parser('fetch')
    f.add_argument('--out', required=True)
    g = sub.add_parser('generate')
    g.add_argument('--oracle-bin', required=True)
    g.add_argument('--out', required=True)
    o = sub.add_parser('oracle')
    o.add_argument('--oracle-bin', required=True)
    o.add_argument('--out', required=True)
    o.add_argument('streams', nargs='+')
    c = sub.add_parser('compare')
    c.add_argument('--native', required=True)
    c.add_argument('--oracle-out', required=True)
    c.add_argument('--out', required=True)
    c.add_argument('--require-pictures', action='store_true',
                   help='fail when no intra frame of a stream whose in-loop filters are off was compared')
    c.add_argument('streams', nargs='+')
    args = parser.parse_args()
    if args.command == 'fetch':
        fetch(args)
        return 0
    if args.command == 'generate':
        generate(args)
        return 0
    if args.command == 'oracle':
        record_oracle(args)
        return 0
    return compare(args)


if __name__ == '__main__':
    sys.exit(main())
