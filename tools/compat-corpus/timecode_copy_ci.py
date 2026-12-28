"""Current fixture CI policy for whole MP4 and MOV copies of a video with a
timecode. Never use this adapter to judge a frozen round.

The registered oracle takes the timecode track an ffmpeg copy has for a stream
too many. Here that track must be the pinned ffmpeg's, and the copy without it
is judged as every other one.
"""
import json
from pathlib import Path
import subprocess
import tempfile

import copy_check
import late_copy_ci

PARENTS = (b'moov', b'trak', b'tref')
HEADER = ('flags', 'layer', 'alternate_group', 'volume', 'matrix', 'width', 'height')


def file_timecode(ffprobe, path):
    """The timecode ffprobe prints for the file, which no stream refers to."""
    done = subprocess.run([ffprobe, '-v', 'error', '-show_entries', 'format_tags=timecode', '-of', 'csv=p=0', str(path)],
                          capture_output=True, timeout=copy_check.TIMEOUT, check=True, text=True)
    return done.stdout.strip()


def applies(record, tools):
    detail = record.get('detail')
    if (not isinstance(detail, dict) or 'streams' not in detail or record.get('job') in ('clip', 'split', 'join')
            or record['source'].endswith(copy_check.MATROSKA)):
        return False
    kept = {s['stream_index'] for s in detail['streams']}
    videos = [s for s in copy_check.streams(tools['ffprobe'], record['source']) or []
              if s['index'] in kept and s.get('codec_type') == 'video'
              and not s.get('disposition', {}).get('attached_pic')]
    return bool(videos) and (any('timecode' in s.get('tags', {}) for s in videos)
                             or bool(file_timecode(tools['ffprobe'], record['source'])))


def description(ffprobe, path):
    """Every field of the timecode tracks, their packets but for the place in
    the file, and the tags they give the other streams and the file."""
    done = subprocess.run([ffprobe, '-v', 'error', '-of', 'json', '-show_streams', '-show_format', '-show_packets',
                           '-show_data_hash', 'SHA256', str(path)], capture_output=True, timeout=copy_check.TIMEOUT,
                          check=True)
    shown = json.loads(done.stdout)
    tracks = [s for s in shown['streams'] if s.get('codec_tag_string') == 'tmcd']
    indexes = {s['index'] for s in tracks}
    return {'tracks': tracks,
            'packets': [{k: v for k, v in p.items() if k != 'pos'} for p in shown['packets']
                        if p['stream_index'] in indexes],
            'tags': [s.get('tags', {}).get('timecode') for s in shown['streams']],
            'file': shown['format'].get('tags', {}).get('timecode')}


def references(path, kind='tmcd'):
    """The references of this kind of every track, as positions of tracks."""
    import remux_check
    count = remux_check.trak_count(str(path))
    headers = [remux_check.trak_box(str(path), i, ['tkhd']) for i in range(count)]
    ids = [int.from_bytes(tkhd[at:at + 4], 'big') for tkhd in headers for at in [20 if tkhd[0] == 1 else 12]]
    found = [remux_check.trak_box(str(path), i, ['tref', kind]) or b'' for i in range(count)]
    named = [[int.from_bytes(tref[at:at + 4], 'big') for at in range(0, len(tref), 4)] for tref in found]
    return [[ids.index(n) if n in ids else None for n in names] for names in named]


def header_problems(output, reference, positions):
    """The timecode tracks' header fields against the reference's, and their
    one edit against their own media: with reordered video ffmpeg's lasts
    longer than the video's media."""
    import remux_check
    found = []
    clock = (remux_check.movie_header(str(output)) or (0, 0))[0]
    for i in positions:
        ours, theirs = (remux_check.trak_fields(str(path), i) for path in (output, reference))
        if not ours or not theirs:
            return [f'stream {i}: no readable track header']
        media = [remux_check.media_header(str(path), i) for path in (output, reference)]
        null = [remux_check.trak_box(str(path), i, ['mdia', 'minf', 'nmhd']) for path in (output, reference)]
        found += [f'timecode stream {i} {name}: {a}, ffmpeg {b}' for name, (a, b) in (
            *((key, (ours[key], theirs[key])) for key in HEADER),
            ('media header', media), ('null media header', null)) if a != b]
        timescale, duration = media[0] or (1, 0)
        length = -(-duration * clock // timescale)
        if ours['edits'] != [[length, 0, 1 << 16]] or ours['duration'] != length:
            found.append(f"timecode stream {i} edit list: {ours['edits']} in a track of {ours['duration']}, "
                         f'its media lasts {length}')
    ours, theirs = references(output), references(reference)
    if ours != theirs:
        found.append(f'timecode references: {ours}, ffmpeg {theirs}')
    return found


def without_timecode(data):
    return without_tracks(data, b'tmcd', b'tmcd')


def without_tracks(data, handler, reference):
    """The file with the tracks of this handler and the references to them as
    free space, so that no other byte moves."""
    data = bytearray(data)

    def boxes(at, end):
        while at + 8 <= end:
            size = int.from_bytes(data[at:at + 4], 'big')
            if size == 1:
                size = int.from_bytes(data[at + 8:at + 16], 'big')
            if size < 8 or at + size > end:
                raise ValueError('stage=timecode_copy_boxes')
            yield at, at + size, bytes(data[at + 4:at + 8])
            at += size

    def visit(at, end):
        for start, stop, kind in boxes(at, end):
            if kind == b'trak' and b'hdlr' in data[start:stop] and data[
                    data.index(b'hdlr', start, stop) + 12:][:4] == handler or kind == reference:
                data[start + 4:start + 8] = b'free'
            elif kind in PARENTS:
                visit(start + 8, stop)
                if kind == b'tref' and all(name == b'free' for _, _, name in boxes(start + 8, stop)):
                    data[start + 4:start + 8] = b'free'

    visit(0, len(data))
    return bytes(data)


def problems(record, tools, oracle):
    with tempfile.TemporaryDirectory(prefix='timecode-copy-ci-') as temporary:
        name = Path(record['output']).name
        reference, rest = Path(temporary) / f'reference-{name}', Path(temporary) / name
        late_copy_ci.pinned_copy(record, tools, reference)
        ours, theirs = (description(tools['ffprobe'], path) for path in (record['output'], reference))
        found = [f'timecode {key}: {ours[key]}, ffmpeg {theirs[key]}' for key in ours if ours[key] != theirs[key]]
        if not ours['tracks']:
            found.append('no timecode track')
        elif not found:
            found = header_problems(record['output'], reference, [s['index'] for s in ours['tracks']])
        rest.write_bytes(without_timecode(Path(record['output']).read_bytes()))
        return found + oracle({**record, 'output': str(rest)}, tools)
