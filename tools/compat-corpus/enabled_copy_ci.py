"""Current fixture CI policy for whole MP4 and MOV copies whose kept video or
audio tracks are all disabled in the source. Never use this adapter to judge a
frozen round.

The registered oracle requires the source's flags, and ffmpeg enables the first
track of such a type. Here every track's enabled flag must be the pinned
ffmpeg's, and the copy with the source's flags is judged as every other one.
"""
from pathlib import Path
import tempfile

import copy_check
import late_copy_ci

ENABLED = 1


def enabled(path, index):
    import remux_check
    fields = remux_check.trak_fields(str(path), index)
    return None if fields is None else fields['flags'] & ENABLED


def applies(record, tools):
    detail = record.get('detail')
    if (not isinstance(detail, dict) or 'streams' not in detail or record.get('job') in ('clip', 'split', 'join')
            or record['source'].endswith(copy_check.MATROSKA)):
        return False
    kinds = {s['index']: s.get('codec_type') for s in copy_check.streams(tools['ffprobe'], record['source']) or []}
    kept = [s['stream_index'] for s in detail['streams']]
    flags = [[enabled(record['source'], i) for i in kept if kinds.get(i) == kind] for kind in ('video', 'audio')]
    return any(found and not any(found) for found in flags)


def with_enabled(data, wanted):
    """The file with the enabled flags `wanted`, by track, and no other byte
    changed."""
    data = bytearray(data)

    def boxes(at, end):
        while at + 8 <= end:
            size, header = int.from_bytes(data[at:at + 4], 'big'), 8
            if size == 1:
                size, header = int.from_bytes(data[at + 8:at + 16], 'big'), 16
            if size < header or at + size > end:
                raise ValueError('stage=enabled_copy_boxes')
            yield at + header, at + size, bytes(data[at + 4:at + 8])
            at += size

    movie = next((at, end) for at, end, kind in boxes(0, len(data)) if kind == b'moov')
    tracks = [(at, end) for at, end, kind in boxes(*movie) if kind == b'trak']
    for index, value in wanted.items():
        header = next(at for at, _, kind in boxes(*tracks[index]) if kind == b'tkhd')
        data[header + 3] = data[header + 3] & ~ENABLED | value
    return bytes(data)


def problems(record, tools, oracle):
    kept = [s['stream_index'] for s in record['detail']['streams']]
    with tempfile.TemporaryDirectory(prefix='enabled-copy-ci-') as temporary:
        name = Path(record['output']).name
        reference, restored = Path(temporary) / f'reference-{name}', Path(temporary) / name
        late_copy_ci.pinned_copy(record, tools, reference)
        ours, theirs = ([enabled(path, i) for i in range(len(kept))] for path in (record['output'], reference))
        if None in ours or None in theirs:
            return ['no readable track header']
        found = [f'stream {i} enabled: {a}, ffmpeg {b}' for i, (a, b) in enumerate(zip(ours, theirs)) if a != b]
        source = {i: enabled(record['source'], index) for i, index in enumerate(kept)}
        restored.write_bytes(with_enabled(Path(record['output']).read_bytes(), source))
        return found + oracle({**record, 'output': str(restored)}, tools)
