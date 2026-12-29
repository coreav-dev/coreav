"""Current CI policy for the lengths of whole copies of fragmented MP4 files.
Never use this adapter to judge a frozen round.

The registered remux oracle ends the last edit of such a copy with the decode
durations, which leaves out the last frames of a stream with B-frames. Here it
ends where the frame presented last does, computed from the source's samples.
Where another frame is decoded after that one, the samples do not state how long
it is shown: the length must reach past its start and is an estimate beyond it.
The estimate here is the writer's own, so the test also compares with lengths
known from how its sources are made. Everything else is judged by the registered oracle.
"""
from pathlib import Path
import struct
import sys
from unittest import mock

sys.path.insert(0, str(Path(__file__).resolve().parents[2] / 'scripts'))
import remux_check
from remux_check import _boxes, media_header, movie_header, trak_box, trak_fields


def fragment_samples(path, stream_index):
    """(composition time, duration) of a track's samples in the fragments, in
    decoding order (ISO/IEC 14496-12 8.8)."""
    tkhd = trak_box(path, stream_index, ['tkhd'])
    track = struct.unpack_from('>I', tkhd, 20 if tkhd[0] == 1 else 12)[0]
    samples, default, dts = [], 0, 0
    with open(path, 'rb') as f:
        def body(start, end):
            f.seek(start)
            return f.read(end - start)

        for kind, start, end in list(_boxes(f, 0, f.seek(0, 2))):
            if kind == 'moov':
                for _, a, b in [x for x in _boxes(f, start, end) if x[0] == 'mvex']:
                    for trex in [body(*x[1:]) for x in _boxes(f, a, b) if x[0] == 'trex']:
                        if struct.unpack_from('>I', trex, 4)[0] == track:
                            default = struct.unpack_from('>I', trex, 12)[0]
            for _, a, b in [x for x in _boxes(f, start, end) if kind == 'moof' and x[0] == 'traf']:
                duration, mine = default, False
                for name, *place in list(_boxes(f, a, b)):
                    data = body(*place)
                    flags = int.from_bytes(data[1:4], 'big')
                    if name == 'tfhd':
                        mine = struct.unpack_from('>I', data, 4)[0] == track
                        if flags & 0x08:
                            at = 8 + 8 * bool(flags & 0x01) + 4 * bool(flags & 0x02)
                            duration = struct.unpack_from('>I', data, at)[0]
                    elif name == 'tfdt' and mine:
                        dts = struct.unpack_from('>Q' if data[0] else '>I', data, 4)[0]
                    elif name == 'trun' and mine:
                        at = 8 + 4 * bool(flags & 0x01) + 4 * bool(flags & 0x04)
                        for _ in range(struct.unpack_from('>I', data, 4)[0]):
                            stated, offset = duration, 0
                            if flags & 0x100:
                                stated = struct.unpack_from('>I', data, at)[0]
                            at += 4 * bool(flags & 0x100) + 4 * bool(flags & 0x200) + 4 * bool(flags & 0x400)
                            if flags & 0x800:
                                offset = struct.unpack_from('>i' if data[0] else '>I', data, at)[0]
                                at += 4
                            samples.append((dts + offset, stated))
                            dts += stated
    return samples


def presented_end(samples):
    """Where the frame presented last ends (8.6.1.4), an estimate where another
    is decoded after it. The file states only how long after it the next one is
    decoded: with reordered frames that is the time between two earlier frames.
    One that is longer than the last decoded sample's, by more than a tick of
    rounding, or 0, gives way to that. A shorter one is taken: of 19 frames 100
    ms apart, one of which follows after 1 ms, the last can count for 1 ms, and
    the length is 1.801 s instead of 1.900 s."""
    time, own = max(samples, key=lambda sample: sample[0])
    decoded = next((duration for _, duration in reversed(samples) if duration), 0)
    return time + (decoded if own == 0 or decoded and own > decoded + 1 else own)


def fragmented_edits(src, index, out, i):
    """The edit list a copy of a fragmented source's track must have, in the
    output's movie ticks, as (duration, media time, rate, exact): the source's
    entries with media times moved by the first decode time; a last entry of
    duration 0 lasts to the end of the frame presented last, and without an
    edit list a first decode time above 0 becomes an empty edit, then the
    media up to there. Those ends are rounded up."""
    source = trak_fields(src, index)
    s_movie, o_movie, media = movie_header(src), movie_header(out), media_header(out, i)
    samples = fragment_samples(src, index)
    if not source or not s_movie or not o_movie or not media or not samples:
        return None
    m_src, m_out, ts = s_movie[0], o_movie[0], media[0]
    if m_out % m_src:
        return [('movie timescale', m_src, m_out)]
    d0 = remux_check.first_decode_time(src, index)
    end = presented_end(samples) - d0
    entries = source['edits'] or []
    if not entries:
        if d0 == 0:
            return []
        empty = (d0 * m_out + ts // 2) // ts, -1, 0x10000, d0 * m_out % ts == 0
        return [empty, (-(-end * m_out // ts), 0, 0x10000, True)]
    expected = []
    for n, (duration, media_time, rate) in enumerate(entries):
        moved = media_time if media_time == -1 else media_time - d0
        if n == len(entries) - 1 and duration == 0 and media_time >= 0:
            expected.append((-(-(end - moved) * m_out // ts), moved, rate, True))
        else:
            expected.append((duration * (m_out // m_src), moved, rate, True))
    return expected


def problems(source, output, tools):
    """What is wrong with `output`, a copy of every stream of `source`."""
    streams = [{'stream_index': i} for i in range(remux_check.trak_count(source))]
    item = {'source': source, 'output': output, 'streams': streams, 'dropped_streams': []}
    with mock.patch.object(remux_check, 'fragmented_edits', fragmented_edits):
        found = remux_check.check(item, tools['ffprobe'], tools['ffmpeg'], None)[0]
    return [problem['message'] for problem in found]
