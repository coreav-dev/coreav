"""Current fixture CI policy for MP4 clips that `coreav ffmpeg` cuts where the
video covers less of the range than the audio does. Never use this adapter to
judge a frozen round.

The registered oracle requires a clip to start and end with its video. Here
the clip's time 0 is where it says it starts, and each stream must be shown
from there to the end of the range, as far as the source shows it: the video
after an empty edit where it starts later, the audio also after the video
ends. Everything else is judged by the registered oracle.
"""
from fractions import Fraction
import re

import copy_check
import writer_corpus

VIDEO_EDIT = re.compile(r'video edit [\d.e-]+ s, clip [\d.e-]+ s')
# The audio's edit starts as the oracle wants, and only its length differs.
AUDIO_EDIT = re.compile(r'audio edit: empty (\d+), media time (\d+), duration \d+; from the source \1, \2, \d+')
# A start that ffprobe prints rounds the source's to whole microseconds.
ROUNDED = Fraction(1, 1_000_000)


def shown(ffprobe, path):
    """When each audio or video stream of a file is shown, by its index.
    ffprobe estimates the duration of fragmented video, which has no count of
    frames, so that ends with its last picture."""
    import clip_check
    pictures = clip_check.ffprobe_json(ffprobe, '-select_streams', 'v', '-show_packets', '-show_entries',
                                       'packet=stream_index,pts,duration,flags', str(path))['packets']
    spans = {}
    for stream in clip_check.ffprobe_json(ffprobe, '-show_streams', str(path))['streams']:
        if stream.get('codec_type') in ('video', 'audio'):
            base = Fraction(stream['time_base'])
            start = int(stream['start_pts']) * base
            end = start + int(stream['duration_ts']) * base
            if 'nb_frames' not in stream:
                end = max([(int(p['pts']) + int(p['duration'])) * base for p in pictures
                           if p['stream_index'] == stream['index'] and 'D' not in p['flags']], default=end)
            spans[stream['index']] = (stream['codec_type'], start, end, base)
    return spans


def edits(path):
    """The empty edit and the edit after it of each track of a clip, or None
    for a track with more."""
    import clip_check
    found = clip_check.headers(str(path))
    clock = found['mvhd'][0]
    result = []
    for index, track in enumerate(found['traks']):
        entries = clip_check.full_edit_list(str(path), index)
        if entries is not None and clip_check.several_edits(entries[2]):
            result.append(None)
            continue
        empty, segment = clip_check.edit_span(track, clock)
        whole = Fraction(track['mdhd'][1], track['mdhd'][0])
        result.append((empty, whole if segment is None else segment, Fraction(1, clock)))
    return result


def clip_start(record):
    snapped = writer_corpus.ratio(record['detail']['start']['snapped'])
    return Fraction(snapped['num'], snapped['den'])


def ranges(record, tools):
    """What the source shows of the kept streams from the clip's start on,
    against what the clip shows: (kind, wanted start, wanted end, start, end,
    tolerance) for the video and the audio. Empty for other records."""
    detail = record.get('detail')
    if not isinstance(detail, dict) or record.get('job') != 'clip' or record['source'].endswith(copy_check.MATROSKA):
        return []
    if copy_check.input_seek_operation(record) is not None:
        return []
    kept = {s['kind']: s['stream_index'] for s in detail['streams']}
    written = edits(record['output'])
    if 'video' not in kept or None in written or len(written) != len(detail['streams']):
        return []
    source = shown(tools['ffprobe'], record['source'])
    zero = clip_start(record)
    last = detail['end'].get('requested')
    last = Fraction(last['num'], last['den']) - zero if last else None
    found = []
    for stream, (empty, length, tick) in zip(detail['streams'], written):
        kind, start, end, base = source[stream['stream_index']]
        end -= zero
        found.append((kind, max(start - zero, 0), end if last is None else min(end, last), empty, empty + length,
                      tick + base + ROUNDED))
    return found


def requested_start(record):
    requested = record['detail']['start']['requested']
    return Fraction(requested['num'], requested['den'])


def applies(record, tools):
    found = {kind: rest for kind, *rest in ranges(record, tools)}
    if 'video' not in found:
        return False
    _, _, start, end, tolerance = found['video']
    return (start > 0 or clip_start(record) > requested_start(record)
            or 'audio' in found and max(found['audio'][1], found['audio'][3]) > end + tolerance)


def at_first_stream(record, tools):
    """The record with the exact start of the source's first stream as the
    clip's, where the command's is that start rounded."""
    first = min(start for _, start, _, _ in shown(tools['ffprobe'], record['source']).values())
    if not 0 < first - clip_start(record) < ROUNDED:
        return record
    snapped = {'ticks': {'num': first.numerator, 'den': first.denominator}, 'timescale': 1}
    detail = {**record['detail'], 'start': {**record['detail']['start'], 'snapped': snapped}}
    return {**record, 'detail': detail}


def problems(record, tools, oracle):
    result = []
    if clip_start(record) > requested_start(record):
        result.append('the clip starts after the start of its range')
    for kind, start, end, ours, ours_end, tolerance in ranges(record, tools):
        if abs(ours - start) > tolerance:
            result.append(f'{kind} starts at {float(ours):.6f} s, the source {float(start):.6f} s into the range')
        if abs(ours_end - end) > tolerance:
            result.append(f'{kind} ends at {float(ours_end):.6f} s, the source {float(end):.6f} s into the range')
    return result + [message for message in oracle(at_first_stream(record, tools), tools)
                     if not VIDEO_EDIT.fullmatch(message) and not AUDIO_EDIT.fullmatch(message)]
