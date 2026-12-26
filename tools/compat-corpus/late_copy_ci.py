"""Current fixture CI policy for whole copies and audio extractions of MP4 and
MOV files that start after time 0. Never use this adapter to judge a frozen
round.

The registered oracle requires the source's own times, and ffmpeg subtracts
the file's start from them. Everything but the times is judged by that oracle;
the times must be those of the pinned ffmpeg's copy.
"""
from pathlib import Path
import re
import subprocess
import tempfile

import copy_check

TIMING = re.compile(r'stream:\d+:(packet:\d+|start_pts)|box:\d+:(edits|duration)|mediainfo:\d+:(Duration|FrameCount)')
# The extraction oracle's messages, where the packet and frame counts agree.
EXTRACT_TIMING = re.compile(r'stream start_(pts|time): .*|packets differ at .* \((\d+) source, \2 output packets\)'
                            r'|framemd5 differs \((\d+) source, \3 output frames\)|MediaInfo (Duration|FrameCount): .*')
STREAM_TIMES = ('start_pts', 'duration_ts', 'time_base', 'nb_frames')
FORMAT_TIMES = ('start_time', 'duration')
# MediaInfo counts the frames a track's duration has room for, its empty edit included.
MEDIAINFO_TIMES = ('Duration', 'FrameCount')


def applies(record, tools):
    detail, job = record.get('detail'), record.get('job')
    if not isinstance(detail, dict) or job in ('clip', 'split', 'join'):
        return False
    return (('streams' in detail or job == 'extract-audio' and 'stream' in detail)
            and not record['source'].endswith(copy_check.MATROSKA)
            and copy_check.start_time(tools['ffprobe'], record['source']) > 0)


def pinned_copy(record, tools, target, options=()):
    args = []
    for a in record['args']:
        args += [record.get('input', record['source'])] if a == 'INPUT' else [*options, str(target)] if a == 'OUTPUT' else [a]
    done = subprocess.run([tools['ffmpeg'], '-nostdin', '-v', 'error', *args], capture_output=True,
                          timeout=copy_check.TIMEOUT, check=False)
    if done.returncode != 0 or not target.is_file():
        raise ValueError('stage=late_copy_reference')


def time_problems(output, reference, tools):
    import remux_check
    ours, theirs = (remux_check.ffprobe(tools['ffprobe'], str(path)) for path in (output, reference))
    if len(ours['streams']) != len(theirs['streams']) or not theirs['streams']:
        return [f"streams: {len(ours['streams'])}, ffmpeg {len(theirs['streams'])}"]
    found = [f"format {key}: {ours['format'].get(key)}, ffmpeg {theirs['format'].get(key)}"
             for key in FORMAT_TIMES if ours['format'].get(key) != theirs['format'].get(key)]
    for i, (a, b) in enumerate(zip(ours['streams'], theirs['streams'])):
        found += [f'stream {i} {key}: {a.get(key)}, ffmpeg {b.get(key)}'
                  for key in STREAM_TIMES if a.get(key) != b.get(key)]
        lines = [remux_check.framemd5(tools['ffmpeg'], str(path), i) for path in (reference, output)]
        found += [p['message'] for p in remux_check.compare_framemd5(i, *lines, extradata=False)[0]]
    found += edit_problems(output, reference)
    if tools['mediainfo']:
        ours, theirs = ([[t.get(k) for k in MEDIAINFO_TIMES] for t in remux_check.mediainfo_tracks(tools['mediainfo'], str(path))]
                        for path in (output, reference))
        if ours != theirs:
            found.append(f'MediaInfo durations and frame counts: {ours}, ffmpeg {theirs}')
    return found


def edit_problems(output, reference):
    """The edit lists and track durations against the reference's: media times
    and rates exactly, lengths within one tick of each file's movie clock."""
    import remux_check
    clocks = [(remux_check.movie_header(str(path)) or (0, 0))[0] for path in (output, reference)]
    if not all(clocks):
        return ['no readable movie header']

    def near(a, b):
        return abs(a * clocks[1] - b * clocks[0]) <= sum(clocks)

    found = []
    for i in range(remux_check.trak_count(str(reference))):
        ours, theirs = (remux_check.trak_fields(str(path), i) for path in (output, reference))
        if not ours or not theirs:
            return [f'stream {i}: no readable track header']
        a, b = ours['edits'] or [], theirs['edits'] or []
        if [e[1:] for e in a] != [e[1:] for e in b] or not all(near(x[0], y[0]) for x, y in zip(a, b)):
            found.append(f'stream {i} edit list: {a} at {clocks[0]}, ffmpeg {b} at {clocks[1]}')
        if not near(ours['duration'], theirs['duration']):
            found.append(f"stream {i} track duration: {ours['duration']} at {clocks[0]}, "
                         f"ffmpeg {theirs['duration']} at {clocks[1]}")
    return found


def registered(record, tools):
    """The problems the registered oracle finds, and those of them that are not
    about times."""
    import extract_check
    import remux_check
    item = copy_check.entry(record, None, copy_check.streams(tools['ffprobe'], record['source']) or [])
    programs = tools['ffprobe'], tools['ffmpeg'], tools['mediainfo']
    if 'stream_index' in item:
        found = extract_check.check(item, *programs)[0]
        return found, [message for message in found if not EXTRACT_TIMING.fullmatch(message)]
    found = remux_check.check(item, *programs)[0]
    return found, [p['message'] for p in found if not TIMING.fullmatch(p['field'])]


def problems(record, tools):
    found, result = registered(record, tools)
    if len(result) == len(found):
        result.append('the copy of a late file keeps its times')
    with tempfile.TemporaryDirectory(prefix='late-copy-ci-') as temporary:
        reference = Path(temporary) / Path(record['output']).name
        # timecode_copy_ci judges a timecode track and takes it out of the output first.
        pinned_copy(record, tools, reference, ('-write_tmcd', '0'))
        return result + time_problems(record['output'], reference, tools)
