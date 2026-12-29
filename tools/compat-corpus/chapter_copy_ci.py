"""Current fixture CI policy for MP4, MOV and M4A copies and cuts of a file
with chapters. Never use this adapter to judge a frozen round.

The registered oracle takes the text track that holds the chapters of an ffmpeg
copy for a stream too many. Here that track must be the pinned ffmpeg's, and
the copy without it is judged as every other one. The timecode tracks, which
come after it, have been judged and taken out before.

Where a map selects the source's chapter track, ffmpeg can write the last
chapter once more into a data track, so the reference has no data streams. A
cut that starts at the keyframe before the range counts its chapters from
there: they start and end that much later than ffmpeg's, but for the first
one, which starts at 0. ffmpeg writes no video where the range has no keyframe,
so its chapter track can be an earlier one.

ffprobe reads the Nero list only where no track has the chapters, so the lists
are compared by themselves. A copy that is no cut has none where the source has
none; ffmpeg always writes one.
"""
from fractions import Fraction
import json
from pathlib import Path
import subprocess
import tempfile

import clip_range_ci
import copy_check
import late_copy_ci
import timecode_copy_ci

# ffmpeg's track has a bit rate box and no language of its own.
OTHER = ('extradata_size', 'extradata_hash')
MEDIA = ['mdia', 'minf']
# The size of the sample entry, which that box is part of.
ENTRY_SIZE = slice(8, 12)
# ffprobe prints whole microseconds, and each time is rounded to a tick before.
ROUNDED = Fraction(1, 10_000)


def chapters(ffprobe, path):
    done = subprocess.run([ffprobe, '-v', 'error', '-of', 'json', '-show_chapters', str(path)], capture_output=True,
                          timeout=copy_check.TIMEOUT, check=True)
    return [(c['start_time'], c['end_time'], c.get('tags')) for c in json.loads(done.stdout)['chapters']]


def applies(record, tools):
    if (record.get('status') != 'written' or record.get('job') not in ('remux', 'extract-audio', 'clip')
            or record['source'].endswith(copy_check.MATROSKA)):
        return False
    args = record['args']
    return ('-map_metadata', '-1') not in zip(args, args[1:]) and bool(chapters(tools['ffprobe'], record['source']))


def selection(record, tools, registered):
    """The registered check of the selected streams. Where a map selects the
    source's chapter track, the output has a new one instead, which the summary
    does not list: every other stream must be the one ffmpeg selects."""
    difference = registered(record, tools['ffmpeg'])
    if difference in (None, 'ffmpeg fails') or not applies(record, tools):
        return difference
    data = [s for s in copy_check.streams(tools['ffprobe'], record['source']) or [] if s.get('codec_type') == 'data']
    if not data or any(s.get('codec_tag_string') not in ('text', 'tx3g') for s in data):
        return difference
    at = record['args'].index('OUTPUT')
    return registered({**record, 'args': [*record['args'][:at], '-dn', *record['args'][at:]]}, tools['ffmpeg'])


def tracks(ffprobe, path):
    """The text tracks as ffprobe prints them, but for what ffmpeg writes otherwise."""
    import remux_check
    found = [s for s in remux_check.ffprobe(ffprobe, str(path))['streams'] if s.get('codec_tag_string') == 'text']
    return [{k: {n: v for n, v in value.items() if n != 'language'} if k == 'tags' else value
             for k, value in s.items() if k not in OTHER} for s in found]


def nero_list(path):
    """The start in seconds and the title of each chapter in the movie's Nero
    list, after its version, flags and reserved bytes. None without a list."""
    data = Path(path).read_bytes()
    at, end = 0, len(data)
    for name in (b'moov', b'udta', b'chpl'):
        found = next(((start, stop) for start, stop, kind in timecode_copy_ci.boxes(data, at, end) if kind == name), None)
        if not found:
            return None
        at, end = found[0] + 8, found[1]
    header, count, at, listed = data[at:at + 8], data[at + 8], at + 9, []
    for _ in range(count):
        size = int.from_bytes(data[at + 8:at + 9], 'big')
        listed.append((Fraction(int.from_bytes(data[at:at + 8], 'big'), 10**7), data[at + 9:at + 9 + size]))
        at += 9 + size
    return header, listed if at == end else [*listed, (Fraction(0), data[at:end])]


def nero_problems(ours, theirs, lead, required):
    if ours is None and (theirs is None or not required):
        return []
    fields, starts = zip(*((nero and (nero[0], [title for _, title in nero[1]]),
                            [start for start, _ in nero[1]] if nero else []) for nero in (ours, theirs)))
    if fields[0] != fields[1]:
        return [f'Nero list: {ours}, ffmpeg {theirs}']
    return [f'Nero list start {n}: {float(a)}, ffmpeg {float(b)} and {float(lead):.6f} s before the range'
            for n, (a, b) in enumerate(zip(*starts)) if abs(a - (b + lead if n or b else 0)) > ROUNDED]


def samples(path, position):
    """The sizes and the bytes of a track's samples, which lie in one piece."""
    import remux_check
    sizes, offsets = (remux_check.trak_box(str(path), position, [*MEDIA, 'stbl', kind]) for kind in ('stsz', 'stco'))
    size, count = (int.from_bytes(sizes[at:at + 4], 'big') for at in (4, 8))
    total = size * count or sum(int.from_bytes(sizes[at:at + 4], 'big') for at in range(12, len(sizes), 4))
    start = int.from_bytes(offsets[8:12], 'big')
    return sizes, Path(path).read_bytes()[start:start + total]


def header_problems(output, reference, position, other):
    import remux_check
    places = (output, position), (reference, other)
    ours, theirs = (remux_check.trak_fields(str(path), at) for path, at in places)
    if not ours or not theirs:
        return [f'stream {position}: no readable track header']
    entries, headers = ([remux_check.trak_box(str(path), at, [*MEDIA, *names]) for path, at in places]
                        for names in (['stbl', 'stsd'], ['gmhd']))
    entries = [bytes(entry[:ENTRY_SIZE.start] + entry[ENTRY_SIZE.stop:][:len(entries[0]) - ENTRY_SIZE.stop]) for entry in entries]
    references = timecode_copy_ci.references(output, 'chap')
    wanted = timecode_copy_ci.references(reference, 'chap') if position == other else [[position]] * position + [[]]
    found = [f'chapter track {name}: {a}, ffmpeg {b}' for name, (a, b) in (
        *((key, (ours[key], theirs[key])) for key in timecode_copy_ci.HEADER),
        ('media header', headers), ('sample entry', entries),
        ('samples', [samples(path, at) for path, at in places]), ('references', (references, wanted))) if a != b]
    clock = (remux_check.movie_header(str(output)) or (0, 0))[0]
    timescale, duration = remux_check.media_header(str(output), position)[:2]
    length = -(-duration * clock // timescale)
    if ours['edits'] != [[length, 0, 1 << 16]] or ours['duration'] != length:
        found.append(f"chapter track edit list: {ours['edits']} in a track of {ours['duration']}, its media lasts {length}")
    return found


def lead(record):
    """How long before the range a cut starts."""
    if record['job'] != 'clip':
        return Fraction(0)
    return clip_range_ci.requested_start(record) - clip_range_ci.clip_start(record)


def moved_problems(ours, theirs, lead):
    if [title for *_, title in ours] != [title for *_, title in theirs]:
        return [f'chapter titles: {ours}, ffmpeg {theirs}']
    return [f'chapter {n} {key}: {a[at]}, ffmpeg {b[at]} and {float(lead):.6f} s before the range'
            for n, (a, b) in enumerate(zip(ours, theirs)) for at, key in enumerate(('start', 'end'))
            if abs(Fraction(a[at]) - (Fraction(b[at]) + lead if n + at else 0)) > ROUNDED]


def problems(record, tools, oracle):
    with tempfile.TemporaryDirectory(prefix='chapter-copy-ci-') as temporary:
        name = Path(record['output']).name
        reference, rest = Path(temporary) / f'reference-{name}', Path(temporary) / name
        late_copy_ci.pinned_copy(record, tools, reference, ('-dn',))
        reference.write_bytes(timecode_copy_ci.without_timecode(reference.read_bytes()))
        output = record['output']
        before = lead(record)
        found = []
        if before:
            found = moved_problems(*(chapters(tools['ffprobe'], path) for path in (output, reference)), before)
        for key, read in () if before else (('tracks', tracks), ('times and titles', chapters)):
            ours, theirs = (read(tools['ffprobe'], path) for path in (output, reference))
            if ours != theirs:
                found.append(f'chapter {key}: {ours}, ffmpeg {theirs}')
        # A cut after the last chapter has none, in ffmpeg too.
        ours, wanted = (tracks(tools['ffprobe'], path) for path in (output, reference))
        if len(ours) != min(len(wanted), 1):
            found.append(f'{len(ours)} chapter tracks')
        elif ours and not found:
            found = header_problems(output, reference, ours[0]['index'], wanted[0]['index'])
        found += nero_problems(nero_list(output), nero_list(reference), before,
                               record['job'] == 'clip' or nero_list(record['source']) is not None)
        rest.write_bytes(timecode_copy_ci.without_tracks(Path(output).read_bytes(), b'text', b'chap'))
        return found + oracle({**record, 'output': str(rest)}, tools)
