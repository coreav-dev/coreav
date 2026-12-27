"""Current fixture CI policy for MP4 clips that `coreav ffmpeg` cuts where the
video covers less of the range than the audio does. Never use this adapter to
judge a frozen round.

The registered oracle requires a clip to start and end with its video. Here
the clip's time 0 is where it says it starts, and each stream must be shown
from there to the end of the range, as far as the source shows it: the video
after an empty edit where it starts later, the audio also after the video
ends. Where the range starts inside the audio and before the video, the audio
starts with the first packet that starts in the range. Each edit may be up
to half a tick of its stream away from that, for audio half a sample.

The packets shown in the range must also be those of the pinned ffmpeg's
clip, at the same times to one tick. Three differences are allowed: a clip
that starts at the keyframe before the range has what comes before it, no
packet starts after the end of the range, and priming that is not shown is
kept where the clip has the audio's start. Everything else is judged by the
registered oracle.
"""
from fractions import Fraction
from pathlib import Path
import re
import subprocess
import tempfile

import copy_check
import writer_corpus
from oracle_audio import INPUT_ARGS as AUDIO_DECODE_INPUT

VIDEO_EDIT = re.compile(r'video edit [\d.e-]+ s, clip [\d.e-]+ s')
# The audio's edit starts as the oracle wants, and only its length differs.
AUDIO_EDIT = re.compile(r'audio edit: empty (\d+), media time (\d+), duration \d+; from the source \1, \2, \d+')
# The first packet has no packet before it to decode with, in ffmpeg's clip too.
AUDIO_START = re.compile(r"audio: \d+ output samples differ from the source's at sample [\d.]+ \(within one sample\)")
# A start that ffprobe prints rounds the source's to whole microseconds.
ROUNDED = Fraction(1, 1_000_000)


def times(ffprobe, path, stream, zero=Fraction(0)):
    """When the packets of a stream, given as ffprobe selects it, are shown,
    in order, how many more are not shown, and the length of a tick."""
    import clip_check
    found = clip_check.ffprobe_json(ffprobe, '-select_streams', str(stream), '-show_packets', '-show_entries',
                                    'packet=pts,flags:stream=time_base', str(path))
    if not found['streams']:
        return [], 0, Fraction(0)
    base = Fraction(found['streams'][0]['time_base'])
    visible = sorted(int(p['pts']) * base + zero for p in found['packets'] if 'D' not in p['flags'])
    return visible, len(found['packets']) - len(visible), base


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
        result.append((empty, whole if segment is None else segment))
    return result


def clip_start(record):
    snapped = writer_corpus.ratio(record['detail']['start']['snapped'])
    return Fraction(snapped['num'], snapped['den'])


def starts_whole(record, tools):
    """Whether the clip's audio starts with the first packet that starts in
    the range: the range starts inside the audio and before the video."""
    detail, zero = record['detail'], clip_start(record)
    source = shown(tools['ffprobe'], record['source'])
    start = {source[s['stream_index']][0]: source[s['stream_index']][1] for s in detail['streams']}
    return 'audio' in start and start['audio'] < zero - ROUNDED and start['video'] > zero


def ranges(record, tools):
    """What the source shows of the kept streams from the clip's start on,
    against what the clip shows: (kind, wanted start, wanted end, start, end,
    half a tick) for the video and the audio. Empty for other records."""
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
    whole = starts_whole(record, tools)
    for stream, (empty, length) in zip(detail['streams'], written):
        kind, start, end, base = source[stream['stream_index']]
        start, end = max(start - zero, 0), end - zero
        if kind == 'audio' and whole:
            packets = times(tools['ffprobe'], record['source'], stream['stream_index'], -zero)[0]
            start = max(min((at for at in packets if at >= -ROUNDED), default=start), 0)
        found.append((kind, start, end if last is None else min(end, last), empty, empty + length, base / 2))
    return found


def against_ffmpeg(record, tools):
    """The packets shown in the range against those of the clip that the
    pinned ffmpeg makes with the same command, and how the audio sounds where
    both start with the same packet. Nothing where ffmpeg fails."""
    import clip_check
    zero, requested = clip_start(record), requested_start(record)
    result = []
    with tempfile.TemporaryDirectory(prefix='clip-range-ci-') as temporary:
        theirs = str(Path(temporary) / Path(record['output']).name)
        args = [{'INPUT': record['source'], 'OUTPUT': theirs}.get(a, a) for a in record['args']]
        if subprocess.run([tools['ffmpeg'], '-nostdin', '-v', 'error', *args], capture_output=True, check=False,
                          timeout=copy_check.TIMEOUT).returncode != 0:
            return []
        for kind, _, end, _, _, half in ranges(record, tools):
            ours, hidden, _ = times(tools['ffprobe'], record['output'], f'{kind[0]}:0', zero)
            wanted, _, base = times(tools['ffprobe'], theirs, f'{kind[0]}:0', requested)
            if kind == 'video' and not wanted:
                continue
            tick = base + ROUNDED
            whole = kind == 'audio' and starts_whole(record, tools)
            first = wanted[0] if kind == 'video' else zero - 1 if whole else requested
            ours, wanted = ([at for at in packets if first - tick <= at < zero + end - half]
                            for packets in (ours, wanted))
            if len(ours) != len(wanted):
                result.append(f'{kind}: {len(ours)} packets shown in the range, {len(wanted)} in ffmpeg\'s clip')
            elif any(abs(a - b) > tick for a, b in zip(ours, wanted)):
                result.append(f'{kind}: packets at {float(ours[0]):.6f} to {float(ours[-1]):.6f} s, '
                              f'in ffmpeg\'s clip at {float(wanted[0]):.6f} to {float(wanted[-1]):.6f} s')
            if whole:
                if hidden:
                    result.append(f'audio: {hidden} packets before the range')
                sound = [clip_check.run([tools['ffmpeg'], '-v', 'error', *AUDIO_DECODE_INPUT, '-i', path,
                                         '-map', '0:a:0', '-f', 'f32le', '-']) for path in (record['output'], theirs)]
                if not sound[0] or not sound[1].startswith(sound[0]):
                    result.append('audio: decodes to other samples than ffmpeg\'s clip')
    return result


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
    allowed = [VIDEO_EDIT, AUDIO_EDIT] + [AUDIO_START] * starts_whole(record, tools)
    return result + against_ffmpeg(record, tools) + [
        message for message in oracle(at_first_stream(record, tools), tools)
        if not any(pattern.fullmatch(message) for pattern in allowed)]
