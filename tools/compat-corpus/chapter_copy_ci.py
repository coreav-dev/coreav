"""Current fixture CI policy for whole MP4, MOV and M4A copies of a file with
chapters. Never use this adapter to judge a frozen round.

The registered oracle takes the text track that holds the chapters of an ffmpeg
copy for a stream too many. Here that track must be the pinned ffmpeg's, and
the copy without it is judged as every other one. The timecode tracks, which
come after it, have been judged and taken out before.
"""
import json
from pathlib import Path
import subprocess
import tempfile

import copy_check
import late_copy_ci
import timecode_copy_ci

# ffmpeg's track has a bit rate box and no language of its own.
OTHER = ('extradata_size', 'extradata_hash')
MEDIA = ['mdia', 'minf']
# The size of the sample entry, which that box is part of.
ENTRY_SIZE = slice(8, 12)


def chapters(ffprobe, path):
    done = subprocess.run([ffprobe, '-v', 'error', '-of', 'json', '-show_chapters', str(path)], capture_output=True,
                          timeout=copy_check.TIMEOUT, check=True)
    return [(c['start_time'], c['end_time'], c.get('tags')) for c in json.loads(done.stdout)['chapters']]


def applies(record, tools):
    if (record.get('status') != 'written' or record.get('job') not in ('remux', 'extract-audio')
            or record['source'].endswith(copy_check.MATROSKA)):
        return False
    args = record['args']
    return ('-map_metadata', '-1') not in zip(args, args[1:]) and bool(chapters(tools['ffprobe'], record['source']))


def tracks(ffprobe, path):
    """The text tracks as ffprobe prints them, but for what ffmpeg writes otherwise."""
    import remux_check
    found = [s for s in remux_check.ffprobe(ffprobe, str(path))['streams'] if s.get('codec_tag_string') == 'text']
    return [{k: {n: v for n, v in value.items() if n != 'language'} if k == 'tags' else value
             for k, value in s.items() if k not in OTHER} for s in found]


def samples(path, position):
    """The sizes and the bytes of a track's samples, which lie in one piece."""
    import remux_check
    sizes, offsets = (remux_check.trak_box(str(path), position, [*MEDIA, 'stbl', kind]) for kind in ('stsz', 'stco'))
    size, count = (int.from_bytes(sizes[at:at + 4], 'big') for at in (4, 8))
    total = size * count or sum(int.from_bytes(sizes[at:at + 4], 'big') for at in range(12, len(sizes), 4))
    start = int.from_bytes(offsets[8:12], 'big')
    return sizes, Path(path).read_bytes()[start:start + total]


def header_problems(output, reference, position):
    import remux_check
    ours, theirs = (remux_check.trak_fields(str(path), position) for path in (output, reference))
    if not ours or not theirs:
        return [f'stream {position}: no readable track header']
    entries, headers = ([remux_check.trak_box(str(path), position, [*MEDIA, *names]) for path in (output, reference)]
                        for names in (['stbl', 'stsd'], ['gmhd']))
    entries = [bytes(entry[:ENTRY_SIZE.start] + entry[ENTRY_SIZE.stop:][:len(entries[0]) - ENTRY_SIZE.stop]) for entry in entries]
    found = [f'chapter track {name}: {a}, ffmpeg {b}' for name, (a, b) in (
        *((key, (ours[key], theirs[key])) for key in timecode_copy_ci.HEADER),
        ('media header', headers), ('sample entry', entries),
        ('samples', [samples(path, position) for path in (output, reference)]),
        ('references', [timecode_copy_ci.references(path, 'chap') for path in (output, reference)])) if a != b]
    clock = (remux_check.movie_header(str(output)) or (0, 0))[0]
    timescale, duration = remux_check.media_header(str(output), position)[:2]
    length = -(-duration * clock // timescale)
    if ours['edits'] != [[length, 0, 1 << 16]] or ours['duration'] != length:
        found.append(f"chapter track edit list: {ours['edits']} in a track of {ours['duration']}, its media lasts {length}")
    return found


def problems(record, tools, oracle):
    with tempfile.TemporaryDirectory(prefix='chapter-copy-ci-') as temporary:
        name = Path(record['output']).name
        reference, rest = Path(temporary) / f'reference-{name}', Path(temporary) / name
        late_copy_ci.pinned_copy(record, tools, reference)
        reference.write_bytes(timecode_copy_ci.without_timecode(reference.read_bytes()))
        output = record['output']
        found = []
        for key, read in (('tracks', tracks), ('times and titles', chapters)):
            ours, theirs = (read(tools['ffprobe'], path) for path in (output, reference))
            if ours != theirs:
                found.append(f'chapter {key}: {ours}, ffmpeg {theirs}')
        ours = tracks(tools['ffprobe'], output)
        if len(ours) != 1:
            found.append(f'{len(ours)} chapter tracks')
        elif not found:
            found = header_problems(output, reference, ours[0]['index'])
        rest.write_bytes(timecode_copy_ci.without_tracks(Path(output).read_bytes(), b'text', b'chap'))
        return found + oracle({**record, 'output': str(rest)}, tools)
