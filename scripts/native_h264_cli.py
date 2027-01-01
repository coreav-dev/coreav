#!/usr/bin/env python3
"""Generated CLI encoding, unchanged defaults, and exact external fallback."""
import argparse
from fractions import Fraction
import hashlib
import itertools
import random
import json
import os
from pathlib import Path
import re
import struct
import subprocess
import sys

sys.path.insert(0, str(Path(__file__).resolve().parent))
import h264_crf_conformance as crf
import h264_p_conformance as syntax
import native_h264_matroska as matroska
from oracle_audio import INPUT_ARGS as AUDIO_DECODE_INPUT
import test_oracle
import track_boxes


def run(argv, *, env=None, success=True):
    result = subprocess.run(list(map(str, argv)), capture_output=True, timeout=120, env=env)
    if success and result.returncode:
        raise ValueError(f'command failed: {argv[0]}: {result.stderr.decode(errors="replace")}')
    return result


def same(actual, expected, label):
    if actual != expected:
        raise ValueError(f'{label} differs')


def without_new_tags(actual, expected, container):
    """Two outputs and the name of what of them is compared: whole bytes, or,
    of a Matroska file whose bytes changed, all but its tags, title and track
    names, which `ffmpeg_matroska.rs` compares with FFmpeg's."""
    if container != 'mkv' or actual == expected:
        return actual, expected, 'whole bytes'
    return matroska.without_tags(actual), matroska.without_tags(expected), 'elements without tags'


def rebrand(path):
    """Gives a base binary's MP4 the compatible brands that FFmpeg lists for
    H.264, `avc1` before `mp41` and no `Opus`. A copy from Matroska listed no
    `avc1`. A list of another length moves the chunk offsets. Every other file
    stays as it is."""
    data = path.read_bytes()
    if data[4:28] != b'ftypisom\0\0\2\0isomiso2mp41':
        return
    size = track_boxes.u32(data, 0)
    if data[28:size] not in (b'', b'avc1', b'avc1Opus'):
        return
    ftyp = data[4:24] + b'avc1mp41'
    grown = len(ftyp) + 4 - size
    moved = bytearray(data)
    if grown:
        for start, end in track_boxes.children(data, (0, len(data)), b'moov'):
            for trak in track_boxes.children(data, (start, end), b'trak'):
                table = trak
                for kind in (b'mdia', b'minf', b'stbl', b'stco'):
                    table = track_boxes.child(data, table, kind)
                for at in range(table[0] + 8, table[1], 4):
                    struct.pack_into('>I', moved, at, track_boxes.u32(data, at) + grown)
    path.write_bytes(struct.pack('>I', len(ftyp) + 4) + ftyp + moved[size:])


def native_pair(candidate, baseline, command, *, env, group, label, groups, facts=None, changed=None,
                base_input=None):
    """Runs one native command with the candidate and the base binary and
    compares the MP4 files: whole bytes, or `facts` of each file that exclude
    the coded H.264 samples. With `changed`, the facts are enough only when it
    says that the encoder codes the pictures of this output differently. The
    base's file is compared with FFmpeg's brands (`rebrand`). With `base_input`,
    the base encodes that file in place of the command's first input: the same
    video from time 0, for a command whose output counts from the source's
    start. Returns whether the facts were compared."""
    output = Path(command[-1])
    base_command = command if base_input is None else [command[0], base_input, *command[2:]]
    previous = output.with_name(output.stem + '.baseline' + output.suffix)
    for executable, arguments, destination in ((candidate, command, output), (baseline, base_command, previous)):
        try:
            run([executable, '--native-h264-encoder', 'ffmpeg', *arguments[:-1], destination], env=env)
        except ValueError as error:
            raise ValueError(f'actual-base/{group}/{label}: {error}') from error
    rebrand(previous)
    if facts is not None and changed is not None and not changed(output):
        facts = None
    if facts is None:
        same(output.read_bytes(), previous.read_bytes(), f'actual-base/{group}/{label}/whole MP4 bytes')
    else:
        same(facts(output), facts(previous), f'actual-base/{group}/{label}/MP4 container facts')
    groups.setdefault(group, []).append(label)
    return facts is not None


CODED_SAMPLE_FIELDS = {'format': {'filename', 'size', 'bit_rate'},
                       'video_stream': {'profile', 'bit_rate', 'extradata_size', 'extradata_hash', 'mime_codec_string',
                                        'has_b_frames'},
                       'video_packet': {'size', 'pos', 'data_hash', 'pts', 'pts_time', 'dts', 'dts_time'},
                       'packet': {'pos'}}


def container_facts(ffprobe, path):
    """What ffprobe reports of an MP4 file without what depends on the coded
    H.264 samples: their sizes, positions and hashes, the stream's profile,
    codec string, bit rate, configuration and reorder depth, and the file's
    name, size and bit rate. The coded pictures also decide their decode
    order, so video packets give up their timestamps and the facts keep each
    video stream's sorted presentation times instead. Every other packet
    keeps its data hash."""
    info = json.loads(run([ffprobe, '-v', 'error', '-show_format', '-show_streams', '-show_packets',
                           '-show_data_hash', 'sha256', '-of', 'json', path]).stdout)
    video = {stream['index'] for stream in info['streams'] if stream.get('codec_name') == 'h264'}

    def drop(item, kind):
        return {key: value for key, value in item.items() if key not in CODED_SAMPLE_FIELDS[kind]}

    return dict(format=drop(info['format'], 'format'),
                streams=[drop(stream, 'video_stream') if stream['index'] in video else stream
                         for stream in info['streams']],
                packets=[drop(packet, 'video_packet' if packet['stream_index'] in video else 'packet')
                         for packet in info['packets']],
                presentation={index: sorted(int(packet['pts']) for packet in info['packets']
                                            if packet['stream_index'] == index) for index in sorted(video)})


MP4_CONTAINERS = {b'moov', b'trak', b'mdia', b'minf', b'stbl', b'dinf', b'edts', b'udta', b'mvex'}
VISUAL_SAMPLE_ENTRY = 78


def avc_configuration(record):
    """The fields of an AVCDecoderConfigurationRecord (ISO/IEC 14496-15
    5.3.3.1) that do not depend on the coded samples, after checking the
    rest against its own parameter sets: configurationVersion 1, the
    reserved bits, profile, compatibility and level equal to bytes 1 to 3 of
    every SPS, NAL-unit types 7 and 8, and after the PPS list nothing for
    the profiles that carry no extension, or otherwise the chroma format and
    bit depths of its SPS and no SPS extension."""
    def fail(reason):
        raise ValueError(f'avcC: {reason}')

    if len(record) < 7 or record[0] != 1:
        fail('configurationVersion is not 1')
    if record[4] & 0xFC != 0xFC or record[5] & 0xE0 != 0xE0:
        fail('reserved bits are not set')
    at, sets = 6, []
    for kind, count in ((7, record[5] & 31), (8, None)):
        if count is None:
            if at >= len(record):
                fail('missing PPS count')
            count, at = record[at], at + 1
        for _ in range(count):
            if at + 2 > len(record):
                fail('truncated parameter set length')
            size = struct.unpack_from('>H', record, at)[0]
            nal = record[at + 2:at + 2 + size]
            if len(nal) != size or not nal or nal[0] & 31 != kind:
                fail('malformed parameter set')
            if kind == 7 and (len(nal) < 4 or bytes(nal[1:4]) != bytes(record[1:4])):
                fail('profile, compatibility or level differs from its SPS')
            sets.append(nal)
            at += 2 + size
    if not any(n[0] & 31 == 7 for n in sets) or not any(n[0] & 31 == 8 for n in sets):
        fail('missing SPS or PPS')
    if bytes(record[at:]) != matroska.avc_extension(next(n for n in sets if n[0] & 31 == 7)):
        fail('bytes after the PPS list')
    return bytes(record[0:1] + record[4:5] + bytes([record[5] & 0xE0]))


def edit_without_media_time(body):
    """An `elst` body with every non-empty entry's media_time set to zero,
    or None for a single entry at rate 1 that only shifts the media, which
    a file without reordering states by leaving the edit list out."""
    body = bytearray(body)
    if len(body) < 8 or body[0] > 1:
        raise ValueError('malformed edit list')
    width = 8 if body[0] == 1 else 4
    count = struct.unpack_from('>I', body, 4)[0]
    if len(body) != 8 + count * (2 * width + 4):
        raise ValueError('malformed edit list')
    empty = b'\xff' * width
    for entry in range(count):
        at = 8 + entry * (2 * width + 4) + width
        if body[at:at + width] != empty:
            if count == 1 and body[at + width:at + width + 4] == b'\0\1\0\0':
                return None
            body[at:at + width] = bytes(width)
    return bytes(body)


def mp4_structure(data):
    """Every box of an MP4 file as (type, bytes or children), without what
    the coded H.264 samples decide: the bytes of `mdat`, the video track's
    sample sizes and `btrt`, every chunk offset, and the parameter sets and
    profile fields of `avcC`, which are checked against its own SPS instead.
    The decode order the coded pictures choose also decides the video track's
    `ctts` and its edit's media time, so both are left out, and so is an
    edit that only shifts the media. Box order, every
    other byte, and the sample and chunk counts stay."""

    def tree(start, end, video):
        nodes = []
        for kind, at, stop in track_boxes.boxes(data, start, end):
            if kind == b'trak':
                handler = track_boxes.child(data, track_boxes.child(data, (at, stop), b'mdia'), b'hdlr')
                nodes.append((kind, tree(at, stop, handler is not None and data[handler[0] + 8:handler[0] + 12] == b'vide')))
            elif kind in MP4_CONTAINERS:
                children = tree(at, stop, video)
                if not (video and kind == b'edts' and children == [(b'elst', None)]):
                    nodes.append((kind, children))
            elif kind == b'stsd':
                nodes.append((kind, bytes(data[at:at + 8]), tree(at + 8, stop, video)))
            elif kind == b'avc1' and video:
                nodes.append((kind, bytes(data[at:at + VISUAL_SAMPLE_ENTRY]),
                              tree(at + VISUAL_SAMPLE_ENTRY, stop, video)))
            elif video and kind == b'avcC':
                nodes.append((kind, avc_configuration(data[at:stop])))
            elif kind == b'mdat' or (video and kind == b'btrt'):
                nodes.append((kind, None))
            elif video and kind == b'ctts':
                continue
            elif video and kind == b'elst':
                nodes.append((kind, edit_without_media_time(data[at:stop])))
            elif kind in (b'stco', b'co64'):
                nodes.append((kind, bytes(data[at:at + 8])))
            elif video and kind == b'stsz':
                nodes.append((kind, bytes(data[at:at + 4] + data[at + 8:at + 12])))
            else:
                nodes.append((kind, bytes(data[at:stop])))
        return nodes

    return tree(0, len(data), False)


def beside_pictures(path):
    """The NAL units other than slices in the video samples of an MP4 file.
    Refuses a file with `mdat` bytes that belong to no sample."""
    data = Path(path).read_bytes()
    samples = [(track['handler'] == 'vide', at, at + size) for track in track_boxes.read_movie(path)['tracks']
               for at, size in zip(track['samples']['offsets'], track['samples']['sizes'])]
    for kind, at, stop in track_boxes.boxes(data):
        if kind != b'mdat':
            continue
        for start, end in sorted((start, end) for _, start, end in samples if at <= start < stop):
            if start > at:
                break
            at = max(at, end)
        same(at, stop, f'{Path(path).name}: end of the samples in mdat')
    units = []
    for number, (_, at, stop) in enumerate(sample for sample in samples if sample[0]):
        while at < stop:
            end = at + 4 + track_boxes.u32(data, at)
            if data[at + 4] & 31 not in (1, 5):
                units.append((number, data[at + 4:end]))
            at = end
        same(at, stop, f'{Path(path).name}: end of the NAL units of video sample {number}')
    return units


def frame_order(data):
    """The edit lists and composition offsets of an MP4 file, which
    `mp4_structure` leaves out or shortens."""
    def found(start, end):
        for kind, at, stop in track_boxes.boxes(data, start, end):
            if kind in (b'elst', b'ctts'):
                yield kind, bytes(data[at:stop])
            elif kind == b'trak' or kind in MP4_CONTAINERS:
                yield from found(at, stop)

    return list(found(0, len(data)))


def native_facts(ffprobe, path):
    """The MP4 structure, what ffprobe reports of a native file and what its
    video samples hold beside slices, without what the coded H.264 samples
    decide."""
    return dict(structure=mp4_structure(Path(path).read_bytes()), probe=container_facts(ffprobe, path),
                beside=beside_pictures(path))


def clock_facts(ffprobe, path):
    """`container_facts` with every time in seconds, for an output whose clock
    is the frame rate instead of the Matroska source's milliseconds."""
    facts = container_facts(ffprobe, path)
    clocks = {stream['index']: Fraction(stream['time_base']) for stream in facts['streams']}
    for item in (*facts['streams'], *facts['packets']):
        for field in ('time_base', 'duration_ts', 'start_pts', 'duration' if 'stream_index' in item else ''):
            item.pop(field, None)
    facts['presentation'] = {index: [time * clocks[index] for time in times]
                             for index, times in facts['presentation'].items()}
    return facts


def oracle_clock(tools, command, output):
    """Requires the MP4 clock, frame times and rates that the pinned FFmpeg
    gives the same command."""
    reference = output.with_name(output.stem + '.oracle' + output.suffix)
    run([tools.ffmpeg, '-v', 'error', *command[:-1], reference])
    actual, expected = (container_facts(tools.ffprobe, path) for path in (output, reference))
    same(actual['presentation'], expected['presentation'], f'{output.name}/oracle presentation clock')
    for field in ('time_base', 'r_frame_rate', 'avg_frame_rate', 'duration'):
        same(actual['streams'][0][field], expected['streams'][0][field], f'{output.name}/oracle {field}')


def unshaped_facts(ffprobe, path):
    """The facts of a file that a corrected pixel shape leaves alone: what
    ffprobe reports, with the times and bytes of every packet, an MP4 file's
    boxes, and which parts a Matroska file has, such as its index. The shape is left out, which `container_shape` gives, and
    so is what the length of the parameter sets decides."""
    info = json.loads(run([ffprobe, '-v', 'error', '-show_format', '-show_streams', '-show_packets',
                           '-show_data_hash', 'sha256', '-of', 'json', path]).stdout)
    for field in ('filename', 'size', 'bit_rate'):
        info['format'].pop(field, None)
    for stream in info['streams']:
        if stream.get('codec_name') == 'h264':
            for field in ('sample_aspect_ratio', 'display_aspect_ratio', 'extradata_size', 'extradata_hash'):
                stream.pop(field, None)
    for packet in info['packets']:
        packet.pop('pos', None)

    def unshaped(nodes, video=False):
        kept = []
        for kind, *rest in nodes:
            if kind == b'trak':
                video = is_video(rest[0])
            if kind == b'pasp':
                continue
            if kind == b'tkhd' and video:
                rest = [rest[0][:-8]]
            kept.append((kind, *(unshaped(part, video) if isinstance(part, list) else part for part in rest)))
        return kept

    structure = None
    if Path(path).suffix == '.mp4':
        structure = unshaped(mp4_structure(Path(path).read_bytes()))
    elif Path(path).suffix == '.mkv':
        structure = matroska.parts(Path(path).read_bytes())
    return dict(probe=info, structure=structure)


def is_video(track):
    return any(child[0] == b'vmhd' for mdia in track if mdia[0] == b'mdia'
               for minf in mdia[1] if minf[0] == b'minf' for child in minf[1])


def container_shape(path):
    """What the container itself states: an MP4 file's `pasp` ratio and the
    track's presentation size in 1/65536 pixels (ISO/IEC 14496-12 12.1.4 and
    8.3.2), a Matroska file's display size and its unit."""
    data = Path(path).read_bytes()
    if Path(path).suffix == '.mkv':
        return matroska.display(data)
    if Path(path).suffix != '.mp4':
        return None
    moov, = [node[1] for node in mp4_structure(data) if node[0] == b'moov']
    track, = [node[1] for node in moov if node[0] == b'trak' and is_video(node[1])]
    header, = [node[1] for node in track if node[0] == b'tkhd']
    aspect = entry_aspect(data)
    return dict(pasp=aspect and Fraction(*struct.unpack_from('>II', data, aspect[0])),
                size=struct.unpack('>II', header[-8:]))


def same_container_shape(actual, expected):
    """Whether two files state the same shape. FFmpeg may round the width of
    the track up, by 1/65536 pixel."""
    if not isinstance(actual, dict) or not isinstance(expected, dict):
        return actual == expected
    return (actual['pasp'] == expected['pasp'] and actual['size'][1] == expected['size'][1]
            and abs(actual['size'][0] - expected['size'][0]) <= 1)


def stated(ffmpeg, ffprobe, root, path):
    """The video's decoded pictures with their times, its H.264 stream with a
    pixel shape of 1:1 put in, and the pixel shapes that the stream and the
    container state."""
    copy = [ffmpeg, '-v', 'error', '-y', '-i', path, '-map', '0:v', '-c', 'copy']
    elementary, square = root / 'reshaped.h264', root / 'reshaped-square.h264'
    run([*copy, elementary])
    # The first filter keeps the parameter sets, which are outside the packets.
    run([*copy, '-bsf:v', 'h264_mp4toannexb,h264_metadata=sample_aspect_ratio=1/1', square])
    shape = run([ffprobe, '-v', 'error', '-select_streams', 'v', '-show_entries',
                 'stream=sample_aspect_ratio', '-of', 'csv=p=0', elementary]).stdout.decode().strip()
    rows = run([ffmpeg, '-v', 'error', '-xerror', *AUDIO_DECODE_INPUT, '-i', path, '-map', '0:v',
                '-fps_mode', 'passthrough', '-f', 'framemd5', '-']).stdout.splitlines()
    pictures = [row for row in rows if not row.startswith(b'#')]
    return dict(kept=(pictures, square.read_bytes()), shape=shape, container=container_shape(path))


def reshaped(ffmpeg, ffprobe, root, current, previous, options):
    """Whether two encodes differ in the stated pixel shape alone. The stream
    states that of the pinned FFmpeg's encode, and the container that or the
    base's."""
    oracle = root / f'reshaped{current.suffix}'
    run([ffmpeg, '-nostdin', '-v', 'error', '-y', *options, oracle])
    now, before, expected = (stated(ffmpeg, ffprobe, root, path) for path in (current, previous, oracle))
    return (now['kept'] == before['kept'] and now['shape'] == expected['shape']
            and (now['shape'], now['container']) != (before['shape'], before['container'])
            and any(same_container_shape(now['container'], other['container']) for other in (expected, before))
            and unshaped_facts(ffprobe, current) == unshaped_facts(ffprobe, previous))


def parameter_sets(ffmpeg, path):
    """The SPS and PPS units of an MP4 file, from its `avcC` and in-band."""
    return annexb_units(run([ffmpeg, '-v', 'error', '-i', path, '-map', '0:v', '-c', 'copy', '-bsf:v',
                             'h264_mp4toannexb,filter_units=pass_types=7-8', '-f', 'h264', '-']).stdout)


def with_flipped_frame_rate_flag(ffmpeg, path):
    """The file with `fixed_frame_rate_flag` flipped in its SPS, and no other
    bit. FFmpeg states where the flag stands in the unit without emulation
    prevention bytes."""
    trace = run([ffmpeg, '-v', 'info', '-i', path, '-map', '0:v', '-c', 'copy', '-frames:v', '1',
                 '-bsf:v', 'trace_headers', '-f', 'null', '-']).stderr
    bit = int(next(row for row in trace.splitlines() if b'fixed_frame_rate_flag' in row).split(b']')[1].split()[0])
    old = next(unit for unit in parameter_sets(ffmpeg, path) if unit[0] & 31 == 7)
    kept = [at for at in range(len(old)) if not (at >= 2 and old[at - 2:at + 1] == b'\0\0\3')]
    new = bytearray(old)
    new[kept[bit // 8]] ^= 0x80 >> (bit % 8)
    return Path(path).read_bytes().replace(old, new)


def pictures_of(ffmpeg, path):
    """The hash of every decoded picture with its time."""
    rows = run([ffmpeg, '-v', 'error', '-xerror', *AUDIO_DECODE_INPUT, '-i', path, '-map', '0:v',
                '-fps_mode', 'passthrough', '-f', 'framemd5', '-']).stdout.splitlines()
    return [row for row in rows if not row.startswith(b'#')]


def coded_video(ffprobe, path):
    """The hashes of a file's coded video, and what it does not decide."""
    info = json.loads(run([ffprobe, '-v', 'error', '-show_streams', '-show_format', '-show_packets',
                           '-show_data_hash', 'md5', '-of', 'json', path]).stdout)
    data = Path(path).read_bytes()
    rest = len(data) - sum(int(packet['size']) for packet in info['packets'])
    video = {stream['index'] for stream in info['streams'] if stream['codec_type'] == 'video'}
    coded = [stream['extradata_hash'] for stream in info['streams'] if stream['index'] in video]
    for packet in info['packets']:
        packet.pop('pos', None)
        if packet['stream_index'] in video:
            coded.append((packet.pop('size'), packet.pop('data_hash')))
    for part, names in ((info['format'], ('filename', 'size', 'bit_rate')),
                        *((stream, ('bit_rate',)) for stream in info['streams'])):
        for name in names:
            part.pop(name, None)
    structure = mp4_structure(data) if Path(path).suffix == '.mp4' else matroska.without_coded_video(data)
    return coded, info, structure, rest


def respent(ffmpeg, ffprobe, root, current, previous, options):
    """Whether a `-b:v` encode to MP4 has the pinned FFmpeg's coded video,
    every byte of its `avcC` record and packets, where the base's has other
    pictures. The rest is the base's: times, keyframes, stream facts, the
    audio, every box that the coded samples do not decide, and to the byte the
    size of all but the packets. So are the `avcC` record and every SPS and
    PPS: the encoder here is the pinned FFmpeg, and for it `-b:v` is meant to
    change no field of them. Only the x264 program's sets change, which a test
    in crates/coreav-cli/tests/transcode.rs compares field by field."""
    if '-b:v' not in options or current.suffix != '.mp4':
        return False
    oracle = root / f'respent{current.suffix}'
    run([ffmpeg, '-nostdin', '-v', 'error', '-y', *options, oracle])
    now, before = (pictures_of(ffmpeg, path) for path in (current, previous))
    if not now or now == before:
        return False
    (coded, *kept), (_, *base), (wanted, *_) = (coded_video(ffprobe, path) for path in (current, previous, oracle))
    return (coded == wanted and kept == base
            and parameter_sets(ffmpeg, current) == parameter_sets(ffmpeg, previous))


# What libx264 derives from the frame rate in an SPS: the level, the limits
# that the level sets, and the VUI's timing.
RATE_FIELDS = {b'level_idc', b'num_units_in_tick', b'time_scale',
               b'log2_max_mv_length_horizontal', b'log2_max_mv_length_vertical'}


def rateless_sets(ffmpeg, path):
    """Every field of a file's SPS and PPS, from the codec's header and
    in-band, but for `RATE_FIELDS`."""
    trace = run([ffmpeg, '-v', 'info', '-i', path, '-map', '0:v', '-c', 'copy', '-bsf:v',
                 'h264_mp4toannexb,filter_units=pass_types=7-8,trace_headers', '-f', 'null', '-']).stderr
    rows = (row.split(b'] ', 1)[1].split() for row in trace.splitlines()
            if row.startswith(b'[trace_headers') and b' = ' in row)
    # A field that ends elsewhere moves the ones behind it and the padding.
    fields = [row[1:] for row in rows if row[1] not in RATE_FIELDS | {b'rbsp_alignment_zero_bit'}]
    if not fields:
        raise ValueError(f'no parameter sets read from {path}')
    return fields


def retimed(ffmpeg, ffprobe, root, current, previous, options):
    """Whether an encode without `-b:v` was told the source's frame rate where
    the base left the encoder to find one from the times. The coded video is
    the pinned FFmpeg's, every byte of its header and packets, and the base's
    header is not. The parameter sets differ from the base's in `RATE_FIELDS`
    alone. The rest is the base's, as for `respent`: in Matroska, every element
    but the coded bytes, where a position may change with them if it points to
    the same element, and in MP4 the edit lists and composition offsets too."""
    if '-b:v' in options or current.suffix not in ('.mp4', '.mkv'):
        return False
    oracle = root / f'retimed{current.suffix}'
    run([ffmpeg, '-nostdin', '-v', 'error', '-y', *options, oracle])

    def facts(path):
        coded, info, structure, rest = coded_video(ffprobe, path)
        order = frame_order(Path(path).read_bytes()) if path.suffix == '.mp4' else None
        for stream in info['streams']:
            if stream['codec_type'] == 'video':
                rest -= stream.pop('extradata_size')
                for name in ('extradata_hash', 'level', 'mime_codec_string'):
                    stream.pop(name, None)
        return coded, (info, structure, order, rest)

    (coded, kept), (old, base), (wanted, _) = map(facts, (current, previous, oracle))
    return (coded == wanted and coded[0] != old[0] and kept == base
            and rateless_sets(ffmpeg, current) == rateless_sets(ffmpeg, previous))


def paced(ffmpeg, root, current, previous, options):
    """Whether a copy or a libx264 encode to Matroska states a frame duration
    for its video where the base states none. It is the pinned FFmpeg's, to the nanosecond, every
    block lasts as long as the base's, and all else but the tags is the
    base's too, as for `without_tags`."""
    pairs = list(zip(options, options[1:]))
    if current.suffix != '.mkv' or ('-c', 'copy') not in pairs and ('-c:v', 'libx264') not in pairs:
        return False
    oracle = root / 'paced.mkv'
    run([ffmpeg, '-nostdin', '-v', 'error', '-y', *options, oracle])
    data, base, wanted = (path.read_bytes() for path in (current, previous, oracle))
    stated = matroska.frame_duration(data)
    return (stated != 0 and stated == matroska.frame_duration(wanted) and matroska.frame_duration(base) == 0
            and matroska.without_frame_duration(data) == matroska.without_frame_duration(base))


def rate_argument(command):
    """The driver's rate argument for a native command: its -qp, its -crf,
    or the native default CRF 23."""
    command = [str(part) for part in command]
    for option, prefix in (('-qp', ''), ('-crf', 'crf:')):
        if option in command:
            return prefix + command[command.index(option) + 1]
    return 'crf:23'


def coded_pictures(units):
    """The picture parameter sets and slices of a stream: everything the
    pictures decode from except the SPS, whose VUI the driver does not set."""
    return [n for n in units if n[0] & 31 in (1, 5, 8)]


def cavlc_slices(stream):
    """The slices of an Annex B stream that refer to a CAVLC picture
    parameter set, 1 or 3."""
    count = 0
    for unit in annexb_units(stream):
        if unit[0] & 31 in (1, 5):
            r = syntax.rbsp(syntax.cabac.strip_zero_words(unit)[0])
            r.ue(), r.ue()
            count += r.ue() in (1, 3)
    return count


def output_positions(units):
    """The output position of each picture of a native Annex B
    stream, in decoding order, from its picture order count (clause 8.2.1):
    pictures before an IDR picture come before it, and pictures between two
    IDR pictures are output in order of their counts."""
    sps = next(n for n in units if n[0] & 31 == 7)
    r = syntax.rbsp(sps)
    profile = r.u(24) >> 16
    r.ue()
    if profile == 100:
        same((r.ue(), r.ue(), r.ue(), r.u(1), r.u(1)), (1, 0, 0, 0, 0), '8-bit 4:2:0 without scaling matrices')
    frame_num_bits = r.ue() + 4
    poc_type = r.ue()
    lsb_bits = r.ue() + 4 if poc_type == 0 else 0
    counts, periods = [], []
    msb = previous = 0
    for nal in units:
        if nal[0] & 31 not in (1, 5):
            continue
        idr = nal[0] & 31 == 5
        r = syntax.rbsp(syntax.cabac.strip_zero_words(nal)[0])
        r.ue(), r.ue(), r.ue()
        r.u(frame_num_bits)
        if idr:
            r.ue()
            msb = previous = 0
            periods.append(len(counts))
        if poc_type == 0:
            lsb, half = r.u(lsb_bits), 1 << (lsb_bits - 1)
            if lsb < previous and previous - lsb >= half:
                current = msb + 2 * half
            elif lsb > previous and lsb - previous > half:
                current = msb - 2 * half
            else:
                current = msb
            if nal[0] & 0x60:
                msb, previous = current, lsb
            counts.append(current + lsb)
        else:
            counts.append(len(counts) - periods[-1])
    positions = []
    for start, end in zip(periods, periods[1:] + [len(counts)]):
        period = counts[start:end]
        ranks = sorted(range(len(period)), key=period.__getitem__)
        if len(set(period)) != len(period):
            raise ValueError('repeated picture order count')
        rank = {index: start + order for order, index in enumerate(ranks)}
        positions.extend(rank[index] for index in range(len(period)))
    return positions


def driver_stream(driver, ffmpeg, ffprobe, command, output, cache):
    """The stream and the reconstruction of an encoder driver on the decoded
    source of a native command, at the command's rate and with as many
    pictures as its output holds, with deblocking and the native IDR interval
    of 250."""
    command = [str(part) for part in command]
    source = Path(command[command.index('-i') + 1])
    stream, = json.loads(run([ffprobe, '-v', 'error', '-select_streams', 'v:0', '-show_entries',
                              'stream=width,height', '-count_packets', '-show_entries', 'stream=nb_read_packets',
                              '-of', 'json', output]).stdout)['streams']
    width, height, frames = stream['width'], stream['height'], int(stream['nb_read_packets'])
    key = (driver, source, rate_argument(command), width, height, frames)
    if key not in cache:
        prefix = output.with_name(f'driver-{hashlib.sha256(repr(key).encode()).hexdigest()[:16]}')
        raw = prefix.with_suffix('.source.yuv')
        run([ffmpeg, '-v', 'error', '-y', '-i', source, '-map', '0:v:0', '-an', '-fps_mode', 'passthrough',
             '-frames:v', frames, '-pix_fmt', 'yuv420p', '-f', 'rawvideo', raw])
        same(raw.stat().st_size, frames * width * height * 3 // 2, f'{output.name}: decoded source pictures')
        reference, reconstruction = prefix.with_suffix('.h264'), prefix.with_suffix('.recon.yuv')
        run([driver, width, height, key[2], frames, raw, reference, reconstruction,
             prefix.with_suffix('.own.yuv'), 'true', 250])
        cache[key] = (reference.read_bytes(), reconstruction)
    return cache[key]


def same_head_pictures(driver, ffmpeg, ffprobe, command, output, cache):
    """The coded pictures of a native MP4 against the same head's encoder
    driver (`driver_stream`). Each sample's presentation time must be the one
    at the output position its picture order count gives. Returns the driver's
    reconstruction."""
    stream, reconstruction = driver_stream(driver, ffmpeg, ffprobe, command, output, cache)
    pictures = coded_pictures(annexb_units(stream))
    elementary = output.with_name(f'{output.name}.stored.h264')
    run([ffmpeg, '-v', 'error', '-y', '-i', output, '-map', '0:v:0', '-c:v', 'copy', '-an',
         '-bsf:v', 'h264_mp4toannexb', '-f', 'h264', elementary])
    stored = coded_pictures(annexb_units(elementary.read_bytes()))
    same([n for n in stored if n[0] & 31 != 8], [n for n in pictures if n[0] & 31 != 8],
         f'{output.name}: same-head coded slices')
    same(sorted(set(n for n in stored if n[0] & 31 == 8)), sorted(set(n for n in pictures if n[0] & 31 == 8)),
         f'{output.name}: same-head picture parameter sets')
    presentation_bound(ffprobe, output, elementary)
    return reconstruction


def presentation_bound(ffprobe, output, elementary):
    """Requires each video packet of `output`, in decoding order, to carry
    the presentation time at the output position of its picture in the
    Annex B `elementary` stream, and returns the times in output order."""
    times = [int(packet['pts']) for packet in json.loads(run(
        [ffprobe, '-v', 'error', '-select_streams', 'v:0', '-show_entries', 'packet=pts', '-of', 'json',
         output]).stdout)['packets']]
    presented = sorted(times)
    same(times, [presented[k] for k in output_positions(annexb_units(elementary.read_bytes()))],
         f'{output.name}: presentation time of each coded picture')
    return presented


def noise_pictures(width, height, frames):
    generator = random.Random(15)
    return bytes(generator.randrange(256) for _ in range(width * height * 3 // 2 * frames))


def moving_pictures(width, height, frames):
    """Random 4x4 blocks that move 3 luma samples left and 1 up, and 2
    and 1 chroma samples, from each picture to the next."""
    generator = random.Random(15)
    out = bytearray()
    planes = [(w, h, step, [[generator.randrange(256) for _ in range((w + step * frames) // 4 + 1)]
                            for _ in range((h + frames) // 4 + 1)])
              for w, h, step in ((width, height, 3), (width // 2, height // 2, 2), (width // 2, height // 2, 2))]
    for frame in range(frames):
        for w, h, step, blocks in planes:
            out += bytes(blocks[(y + frame) // 4][(x + step * frame) // 4] for y in range(h) for x in range(w))
    return bytes(out)


CONTAINER_QUALITIES = (('crf', 10), ('crf', 23), ('crf', 51), ('qp', 10), ('qp', 28), ('qp', 51))


def driver_quality(mode, quality):
    return f'crf:{quality}' if mode == 'crf' else str(quality)


def encoder_output_changed(candidate, baseline, root):
    """Whether the candidate's encoder driver codes fixed sequences
    differently from the base's: the smooth sequence of the container cases
    at each of their qualities, and, at a fixed QP and a CRF, noise, whose
    motion reaches the partitioned modes the smooth sequence leaves unused,
    and moving blocks, where the choice between close motion candidates
    decides the stream."""
    root.mkdir()
    sequences = (('source', 18, 34, 4, crf.pictures(18, 34, 4), CONTAINER_QUALITIES),
                 ('noise', 48, 32, 6, noise_pictures(48, 32, 6), (('qp', 28), ('crf', 23))),
                 ('moving', 64, 48, 16, moving_pictures(64, 48, 16), (('qp', 20), ('crf', 23))))
    changed = False
    for name, width, height, frames, pictures, qualities in sequences:
        raw = root / f'{name}.yuv'
        raw.write_bytes(pictures)
        for mode, value in qualities:
            quality = driver_quality(mode, value)
            streams = []
            for side, driver in (('candidate', candidate), ('base', baseline)):
                prefix = root / f'{name}-{side}-{quality.replace(":", "-")}'
                run([driver, width, height, quality, frames, raw, prefix.with_suffix('.h264'),
                     prefix.with_suffix('.recon.yuv'), prefix.with_suffix('.own.yuv'), 'true', 250])
                streams.append(prefix.with_suffix('.h264').read_bytes())
            changed |= streams[0] != streams[1]
    return changed


def byte_groups(groups):
    return {name: dict(count=len(labels), cases=labels) for name, labels in groups.items()}


def deterministic_fallback(ffmpeg, directory):
    directory.mkdir(parents=True, exist_ok=True)
    path = directory / 'ffmpeg'
    path.write_text(f'#!{sys.executable}\nimport os, sys\n'
                    f'os.execv({str(ffmpeg)!r}, [{str(ffmpeg)!r}, *sys.argv[1:-1], '
                    '"-fflags", "+bitexact", sys.argv[-1]])\n')
    path.chmod(0o755)
    return path


def require_fallback_success(status, contents, label):
    if status != 0 or contents == b'preserved destination':
        raise ValueError(f'fallback/{label}/expected successful oracle output replacing destination')


def oracle_rates(stream, rate, common):
    reported = {field: Fraction(stream[field]) for field in ('r_frame_rate', 'avg_frame_rate')}
    interpretation = 'nominal-frame-rate'
    for field, value in reported.items():
        if common:
            same(value, rate, f'oracle common-rate {field}')
        if (not common and field == 'r_frame_rate' and rate == Fraction(29, 7)
                and value == Fraction(58, 7) and reported['avg_frame_rate'] == rate):
            interpretation = 'known-29/7-sps-field-clock'
            continue
        if value <= 0 or abs(1 / value - 1 / rate) > Fraction(1, 1_000_000_000):
            raise ValueError(f'oracle {field} nominal period exceeds one-nanosecond bound')
    return dict(oracle_r_frame_rate=stream['r_frame_rate'],
                oracle_avg_frame_rate=stream['avg_frame_rate'], oracle_rate_interpretation=interpretation)


def unchanged_outputs(args, root, source_path, environment, fallback_environment, *, commands=None,
                      skip=(), reshaped=None, paced=None):
    """Compares outputs with those of the base binaries, as `without_new_tags`
    has them. `reshaped` says whether only the pixel shape was corrected,
    `paced` whether only the video's frame duration was added."""
    if commands is None:
        commands = [('default-copy', ['-c', 'copy']),
                    ('external', ['-an', '-c:v', 'libx264', '-crf', '23'])]
    groups = {}
    for container in ('mp4', 'mkv'):
        for label, command in commands:
            for mode, candidate, baseline in (
                ('unselected', args.candidate, args.baseline_external),
                ('default', args.default_candidate, args.baseline_default),
            ):
                if (container, mode) in skip:
                    continue
                previous = root / f'{label}-{mode}-base.{container}'
                current = root / f'{label}-{mode}.{container}'
                selected_environment = fallback_environment if container == 'mkv' else environment
                for binary, output in ((baseline, previous), (candidate, current)):
                    run([binary, 'ffmpeg', '-i', source_path, *command, output], env=selected_environment)
                rebrand(previous)
                actual, expected, compared = without_new_tags(current.read_bytes(), previous.read_bytes(), container)
                options = ['-i', source_path, *command]
                if actual == expected or not any(
                        change and change(current, previous, options) for change in (reshaped, paced)):
                    same(actual, expected, f'actual-base/{container}/{label}/{mode}/{compared}')
                groups.setdefault(f'{container}-{mode}', []).append(label)
    return groups


def edited_opus_matroska(args, ffmpeg, ffprobe, root, source_path, command, environment):
    expected, facts = opus_source_pcm(source_path, root / 'opus-source-edit-reference', ffmpeg, ffprobe)
    output = root / 'opus-source-edit-unselected.mkv'
    run([args.candidate, 'ffmpeg', '-i', source_path, *command, output], env=environment)
    try:
        matroska.compare_opus_pcm(oracle_audio_pcm(ffmpeg, output, output.with_suffix('.opus.f32le')),
                                  expected, facts)
    except ValueError as error:
        raise ValueError(f'ordinary-matroska/opus-source-edit/unselected: {error}') from error
    return dict(mode='unselected', declared_samples=facts['declared_samples'],
                start_samples=facts['start_samples'], pre_skip=facts['pre_skip'])


def copied_audio_sources(root, ffmpeg, video30, video25):
    sources = []
    for label, container, encoder, rate, offset in [
        ('audio-copy', 'mp4', 'aac', 30, '0'),
        ('audio-mp4-mp3', 'mp4', 'libmp3lame', 30, '0'),
        ('audio-mp4-opus', 'mp4', 'libopus', 30, '0'),
        ('audio-mkv-aac', 'mkv', 'aac', 25, '0'),
        ('audio-mkv-opus', 'mkv', 'libopus', 25, '0'),
        ('audio-offset', 'mp4', 'aac', 30, '0.04'),
        ('video-offset', 'mp4', 'aac', 30, '-0.04'),
    ]:
        path = root / f'{label}-source.{container}'
        run([ffmpeg, '-v', 'error', '-i', video25 if rate == 25 else video30, '-itsoffset', offset,
             '-f', 'lavfi', '-i', 'sine=frequency=997:sample_rate=48000:duration=0.16',
             '-map', '0:v:0', '-map', '1:a:0', '-c:v', 'copy', '-c:a', encoder,
             '-avoid_negative_ts', 'make_non_negative', path])
        sources.append((label, path, Fraction(rate)))
    return sources


def oracle_audio_pcm(ffmpeg, source, output, *, input_options=()):
    run([ffmpeg, '-v', 'error', '-xerror', *input_options, *AUDIO_DECODE_INPUT, '-i', source,
         '-map', '0:a:0', '-vn', '-c:a', 'pcm_f32le', '-f', 'f32le', output])
    return output.read_bytes()


def opus_source_pcm(source, prefix, ffmpeg, ffprobe):
    original = source.read_bytes()
    if source.suffix == '.mp4':
        facts = matroska.opus_mp4_source(source)
        decoder_input = prefix.with_suffix('.oracle-only.mp4')
        decoder_input.write_bytes(facts.pop('clone'))
        input_options = ['-ignore_editlist', '1']
        method = 'original-mp4-edit-over-zero-preskip-unedited-decode'
    else:
        facts = matroska.opus_matroska_source(original)
        decoder_input, input_options = source, []
        method = 'original-matroska-declared-presentation'
        readback = json.loads(run([ffprobe, '-v', 'error', '-select_streams', 'a:0',
                                   '-show_streams', '-show_packets', '-of', 'json', source]).stdout)
        stream, = readback['streams']
        same(len(readback['packets']), len(facts['packet_sha256']), 'source Opus: complete oracle packet readback')
        facts['reported_pts'] = [str(Fraction(packet['pts']) * Fraction(stream['time_base']))
                                 for packet in readback['packets']]
    decoded = prefix.with_suffix('.source.f32le')
    pcm = oracle_audio_pcm(ffmpeg, decoder_input, decoded, input_options=input_options)
    facts['oracle_decoded_samples'] = len(pcm) // (facts['channels'] * 4)
    expected = matroska.opus_presentation_slice(pcm, facts) if source.suffix == '.mp4' else pcm
    matroska.compare_opus_pcm(expected, expected, facts)
    same(source.read_bytes(), original, 'source Opus: original input bytes remain unchanged')
    facts['reference_method'] = method
    facts['expected_pcm_sha256'] = hashlib.sha256(expected).hexdigest()
    return expected, facts


def annexb_units(data):
    parts = re.split(rb'\x00\x00\x00?\x01', data)
    if parts.pop(0) or not parts or any(not part for part in parts):
        raise ValueError('invalid Annex B delimiters')
    return [part.rstrip(b'\0') for part in parts]


def entry_aspect(data):
    parent = (0, len(data))
    for kind in (b'moov', b'trak', b'mdia', b'minf', b'stbl', b'stsd', b'avc1'):
        parent = track_boxes.child(data, parent, kind)
        if parent is None:
            raise ValueError('missing generated video sample entry')
        if kind == b'stsd':
            parent = (parent[0] + 8, parent[1])
        elif kind == b'avc1':
            parent = (parent[0] + 78, parent[1])
    return track_boxes.child(data, parent, b'pasp')


def terminal_duration(data, ticks):
    parents = []
    parent = (0, len(data))
    for kind in (b'moov', b'trak', b'mdia', b'minf', b'stbl'):
        parent = track_boxes.child(data, parent, kind)
        if parent is None:
            raise ValueError('missing generated sample table parent')
        start, end = parent
        same(struct.unpack_from('>I', data, start - 8)[0], end - start + 8, 'generated 32-bit parent')
        parents.append(parent)
    same(parents[0][1], len(data), 'generated movie follows media')
    table = track_boxes.child(data, parent, b'stts')
    if table is None or table[1] - table[0] != 16:
        raise ValueError('expected one generated duration run')
    start, end = table
    same(struct.unpack_from('>I', data, start - 8)[0], end - start + 8, 'generated 32-bit duration box')
    version, entries, count, delta = struct.unpack_from('>IIII', data, start)
    same((version, entries), (0, 1), 'generated duration header')
    if not count or not delta:
        raise ValueError('empty generated duration run')
    changed = bytearray(data)
    if count == 1:
        struct.pack_into('>I', changed, start + 12, ticks)
    else:
        changed[start:end] = struct.pack('>IIIIII', 0, 2, count - 1, delta, 1, ticks)
        struct.pack_into('>I', changed, start - 8, end - start + 16)
        for parent_start, parent_end in parents:
            struct.pack_into('>I', changed, parent_start - 8, parent_end - parent_start + 16)
    return bytes(changed)


def media_clock(data, timescale, delta):
    """`data`, a generated one-track MP4 with one duration run, with its
    media timescale and sample duration replaced."""
    media = None
    for kind in (b'moov', b'trak', b'mdia'):
        media = track_boxes.child(data, media or (0, len(data)), kind)
    header = track_boxes.child(data, media, b'mdhd')
    table = track_boxes.child(data, track_boxes.child(data, track_boxes.child(data, media, b'minf'), b'stbl'), b'stts')
    if header is None or table is None or table[1] - table[0] != 16:
        raise ValueError('expected a generated media header and one duration run')
    changed = bytearray(data)
    count = struct.unpack_from('>I', data, table[0] + 8)[0]
    if data[header[0]] == 1:
        struct.pack_into('>IQ', changed, header[0] + 20, timescale, count * delta)
    else:
        struct.pack_into('>II', changed, header[0] + 12, timescale, count * delta)
    struct.pack_into('>I', changed, table[0] + 12, delta)
    return bytes(changed)


def sps_metadata(nal):
    r = syntax.rbsp(nal)
    same(r.u(24), 0x640033, 'native SPS profile constraints and level')
    same(r.ue(), 0, 'seq_parameter_set_id')
    same((r.ue(), r.ue(), r.ue(), r.u(1), r.u(1)), (1, 0, 0, 0, 0), '8-bit 4:2:0 without scaling matrices')
    same([r.ue() for _ in range(4)], [0, 0, syntax.POC_LSB_BITS - 4, syntax.reference_frames(2)], 'native SPS fixed fields with output order')
    same(r.u(1), 0, 'frame number gaps')
    r.ue()
    r.ue()
    same((r.u(1), r.u(1)), (1, 1), 'progressive SPS')
    if r.u(1):
        for _ in range(4):
            r.ue()
    same(r.u(1), 1, 'VUI presence')
    aspect = None
    if r.u(1):
        code = r.u(8)
        ratios = ((1, 1), (12, 11), (10, 11), (16, 11), (40, 33), (24, 11),
                  (20, 11), (32, 11), (80, 33), (18, 11), (15, 11), (64, 33),
                  (160, 99), (4, 3), (3, 2), (2, 1))
        if code == 255:
            width, height = r.u(16), r.u(16)
            if not width or not height:
                raise ValueError('zero SPS sample aspect')
            aspect = Fraction(width, height)
        elif 1 <= code <= len(ratios):
            aspect = Fraction(*ratios[code - 1])
        else:
            raise ValueError('unsupported SPS aspect code')
    same((r.u(1), r.u(1), r.u(3), r.u(1), r.u(1)), (0, 1, 5, 0, 1), 'video signal')
    same([r.u(8) for _ in range(3)], [1, 1, 1], 'BT.709 colour')
    same((r.u(1), r.ue(), r.ue()), (1, 0, 0), 'chroma location')
    same(r.u(1), 1, 'VUI timing presence')
    tick, scale = r.u(32), r.u(32)
    same(r.u(1), 1, 'fixed frame rate')
    same([r.u(1) for _ in range(3)], [0] * 3, 'HRD')
    same((r.u(1), r.u(1), *(r.ue() for _ in range(6))), (1, 1, 0, 0, 13, 11, 2, syntax.reference_frames(2)),
         'reorder and buffering restriction')
    r.finish()
    if not tick or not scale:
        raise ValueError('zero VUI clock')
    return Fraction(scale, 2 * tick), aspect


def matroska_matrix(args, tools, root, source, native, native_only, source_path,
                    legacy_sources, gop_source):
    cases = []
    for index, (rate, sar) in enumerate([
        ('25', None), ('30', '1/1'), ('24000/1001', '12/11'), ('30000/1001', '16/15'),
        ('25/2', '4/3'), ('1000/33', '40/33'), ('60000/1001', '17/13'),
        ('29/7', '65535/65534'), ('1000', None),
    ]):
        extra = ('-vf', f'setsar={sar}:max=65535') if sar else ()
        path = source(f'mkv-rate-{index}', rate=rate, extra=extra)
        for mode, quality in (('crf', 23), ('qp', 28)):
            cases.append((f'rate-{index}-{mode}', path, Fraction(rate), Fraction(sar or 1),
                          18, 34, 4, ['-an', f'-{mode}', quality], index < 4))
    for mode, quality in [('crf', 10), ('crf', 23), ('crf', 51), ('qp', 10), ('qp', 28), ('qp', 51)]:
        cases.append((f'quality-{mode}-{quality}', source_path, Fraction(30), Fraction(1),
                      18, 34, 4, ['-an', f'-{mode}', quality], True))
    for label, path in legacy_sources:
        cases.append((f'legacy-{label}', path, Fraction(30), Fraction(1), 18, 34,
                      1 if label == 'one-zero-duration' else 4, ['-an'], True))
    for rate, sar in [('30000/1001', '16/15'), ('25', '17/13')]:
        path = source(f'mkv-single-{len(cases)}', rate=rate, frames=1,
                      extra=('-vf', f'setsar={sar}:max=65535'))
        cases.append((f'single-{len(cases)}', path, Fraction(rate), Fraction(sar),
                      18, 34, 1, ['-an'], True))
    cases.append(('gop-251', gop_source, Fraction(30), Fraction(1), 16, 16, 251, ['-an'], True))

    mkv_source = root / 'admitted-input.mkv'
    video25 = source('admitted-input-25', rate='25')
    run([tools.ffmpeg, '-v', 'error', '-i', video25, '-c', 'copy', '-fflags', '+bitexact', mkv_source])
    origin = source('source-origin', extra=('-output_ts_offset', '2'))
    on_time = {origin: source_path}
    audio_sources = copied_audio_sources(root, tools.ffmpeg, source_path, video25)
    opus_sources = {path: opus_source_pcm(path, root / f'original-{label}', tools.ffmpeg, tools.ffprobe)
                    for label, path, _ in audio_sources if label.endswith('-opus')}
    axes = [
        ('matroska-input', mkv_source, Fraction(25), ['-an']),
        ('source-origin', origin, Fraction(30), ['-an', '-fps_mode', 'passthrough']),
        ('mapped-video', source_path, Fraction(30), ['-map', '0:v:0', '-an']),
        ('remove-readd-map', source_path, Fraction(30), ['-map', '0', '-map', '-0:v', '-map', '0:v:0', '-an']),
        ('explicit-pixel-format', source_path, Fraction(30), ['-an', '-pix_fmt', 'yuv420p']),
    ]
    for label, path, rate in audio_sources:
        axes.append((label, path, rate, ['-c:a', 'copy', '-fps_mode', 'passthrough']))
    axes.append(('mapped-audio-copy', audio_sources[0][1], Fraction(30),
                 ['-map', '0:v:0', '-map', '0:a:0', '-c:a', 'copy', '-fps_mode', 'passthrough']))
    own_clock = {mkv_source: lambda path: dict(clock_facts(tools.ffprobe, path), beside=beside_pictures(path))}
    for label, path, rate, extra in axes:
        command = ['-i', path, '-c:v:0', 'libx264', *extra, root / f'axis-{label}.mp4']
        native(command, 'source-audio-selection', label, own_clock.get(path), on_time.get(path))
        if path in own_clock:
            oracle_clock(tools, command, command[-1])
        cases.append((f'axis-{label}', path, rate, Fraction(1), 18, 34, 4, extra, True))

    def probe(path, selection='v:0', hashes=False):
        return json.loads(run([tools.ffprobe, '-v', 'error', '-select_streams', selection,
                               '-show_streams', '-show_packets',
                               *(['-show_data_hash', 'sha256'] if hashes else []),
                               '-of', 'json', path]).stdout)

    rows = []
    for label, path, rate, sar, width, height, frames, extra, common in cases:
        identity = None
        opus_reference = opus_sources.get(path)
        for threads in ('1', '2', '8', '0', 'auto'):
            case = f'matroska/{label}/threads-{threads}'
            peer = root / f'mkv-{label}-{threads}.mp4'
            command = ['-i', path, '-c:v', 'libx264', *extra, '-threads', threads]
            native([*command, peer], 'matroska-peer', f'{label}-threads-{threads}', own_clock.get(path),
                   on_time.get(path))
            output = peer.with_suffix('.mkv')
            try:
                run([args.candidate, '--native-h264-encoder', 'ffmpeg', *command, output], env=native_only)
                contents = output.read_bytes()
                if identity is not None:
                    same(contents, identity, 'complete thread-independent Matroska bytes')
                identity = contents
                info = probe(peer)
                stream, = info['streams']
                times = [Fraction(p['pts']) * Fraction(stream['time_base']) for p in info['packets']]
                same(len(times), frames, 'same-head MP4 frame count')
                same([time - min(times) for time in sorted(times)], [Fraction(i) / rate for i in range(frames)],
                     'same-head MP4 exact cadence')
                independent = matroska.validate(contents, rate=rate, sar=sar, width=width, height=height,
                                                times=times, sps_reader=sps_metadata, mp4=matroska.mp4_video(peer))
                same([i for i, p in enumerate(independent['packets']) if p['key']],
                     list(range(0, frames, 250)), '250-picture keyframe interval')
                stored = probe(output)
                stored_stream, = stored['streams']
                same(len(stored['packets']), frames, 'oracle Matroska frame count')
                same(Fraction(stored_stream['sample_aspect_ratio'].replace(':', '/')), sar,
                     'oracle Matroska sample aspect')
                same(Fraction(stored_stream['display_aspect_ratio'].replace(':', '/')),
                     Fraction(width, height) * sar, 'oracle Matroska display aspect')
                same([Fraction(p['pts']) * Fraction(stored_stream['time_base']) for p in stored['packets']],
                     [Fraction(p['pts'], 1000) for p in independent['packets']], 'oracle and EBML presentation clock')
                readback = oracle_rates(stored_stream, rate, common)
                if threads == '1':
                    decoded = []
                    for container in (peer, output):
                        destination = container.with_suffix(container.suffix + '.decoded.yuv')
                        run([tools.ffmpeg, '-v', 'error', '-xerror', '-i', container, '-an',
                             '-pix_fmt', 'yuv420p', '-fps_mode', 'passthrough', '-f', 'rawvideo', destination])
                        decoded.append(destination.read_bytes())
                    same(*decoded, 'same-head full pinned-decoder reconstruction')
                    same(len(decoded[0]), frames * width * height * 3 // 2, 'complete decoded picture bytes')
                    own = output.with_suffix('.own.yuv')
                    run([args.candidate, 'ffmpeg', '-i', output, '-an', '-c:v', 'rawvideo',
                         '-pix_fmt', 'yuv420p', '-f', 'rawvideo', own], env=native_only)
                    constant = output.with_suffix('.constant.yuv')
                    run([tools.ffmpeg, '-v', 'error', '-xerror', '-i', output, '-an',
                         '-pix_fmt', 'yuv420p', '-f', 'rawvideo', constant])
                    same(own.read_bytes(), constant.read_bytes(), 'native Matroska decode at the constant rate')
                    lossless = output.with_suffix('.own.mkv')
                    run([args.candidate, 'ffmpeg', '-i', output, '-an', '-c:v', 'ffv1',
                         '-fps_mode', 'passthrough', lossless], env=native_only)
                    every = run([tools.ffmpeg, '-v', 'error', '-xerror', '-i', lossless, '-pix_fmt', 'yuv420p',
                                 '-fps_mode', 'passthrough', '-f', 'rawvideo', '-'])
                    same(every.stdout, decoded[0], 'complete native Matroska decoder reconstruction')
                    audio = [probe(container, 'a:0', True) for container in (peer, output)]
                    same([p['data_hash'] for p in audio[0]['packets']],
                         [p['data_hash'] for p in audio[1]['packets']], 'copied audio complete packet bytes')
                    if audio[0]['packets']:
                        clocks = [[Fraction(p['pts']) * Fraction(info['streams'][0]['time_base'])
                                   for p in info['packets']] for info in audio]
                        if opus_reference and path.suffix == '.mkv':
                            matroska.compare_opus_matroska_timeline(matroska.opus_matroska_source(contents),
                                                                  clocks[1], opus_reference[1])
                        else:
                            expected_clocks = opus_reference[1]['clocks'] if opus_reference else clocks[0]
                            same(clocks[1], [Fraction(matroska.round_timestamp(t * 1000), 1000) for t in expected_clocks],
                                 'copied audio original-source rounded PTS' if opus_reference else 'copied audio absolute rounded PTS')
                    if opus_reference:
                        expected_pcm, facts = opus_reference
                        same([p['data_hash'].split(':', 1)[1] for p in audio[1]['packets']],
                             facts['packet_sha256'], 'copied Opus complete original-source packet bytes')
                        actual_pcm = output.with_suffix('.opus.f32le')
                        matroska.compare_opus_pcm(oracle_audio_pcm(tools.ffmpeg, output, actual_pcm), expected_pcm, facts)
                opus_proof = {}
                if opus_reference:
                    facts = opus_reference[1]
                    opus_proof['source_opus_pcm'] = {key: value for key, value in facts.items() if key != 'clocks'}
                    opus_proof['source_opus_pcm']['verification'] = 'direct-decode' if threads == '1' else 'complete-thread-byte-identity'
                rows.append(dict(case=label, threads=threads, frames=frames, rate=str(rate), sar=str(sar),
                                 default_duration_ns=independent['duration'], common_rate=common, **readback, **opus_proof))
            except (ValueError, KeyError, StopIteration) as error:
                raise ValueError(f'{case}: {error}') from error
    return rows


def presented_packets(ffprobe, path):
    packets = json.loads(run([ffprobe, '-v', 'error', '-select_streams', 'v:0', '-show_entries',
                              'packet=pts,pts_time,dts_time,duration_time,flags', '-of', 'json', path]).stdout)['packets']
    return sorted(packets, key=lambda p: int(p['pts']))


def presented_keyframes(ffprobe, path):
    return [i for i, p in enumerate(presented_packets(ffprobe, path)) if 'K' in p['flags']]


def packet_times(ffprobe, path, decode):
    """The packets' times in presentation order, with their decode times too if `decode`."""
    fields = ('pts_time', 'duration_time', *(['dts_time'] if decode else []))
    return [[p.get(field) for field in fields] for p in presented_packets(ffprobe, path)]


def libx264_keyframes(candidate, tools, source_path, root, native_only):
    """`-g` commands key the same presented pictures as the pinned FFmpeg's
    libx264 given the same command: with the native encoder, run without any
    external program, and with the external encoder, run without a whole-command
    fallback. The native encoder leaves `-g 0` to the external one. The flat
    source leaves libx264 no scene cut. The packets' times are the pinned
    FFmpeg's too, and so are the decode times of the external encoder with `-g`."""
    external_only = {**native_only, 'COREAV_FFMPEG': str(tools.ffmpeg)}
    rows = []
    for gop in (None, '0', '1', '2', '3', '12', '250', '300'):
        extra = [] if gop is None else ['-g', gop]
        oracle = root / f'gop-{gop}-libx264.mp4'
        run([tools.ffmpeg, '-v', 'error', '-y', '-i', source_path, '-an', '-c:v', 'libx264', *extra, oracle])
        expected = presented_keyframes(tools.ffprobe, oracle)
        for encoder, selection, env in (
            ('native', ['--native-h264-encoder'], external_only if gop == '0' else native_only),
            ('external', [], external_only),
        ):
            output = root / f'gop-{gop}-{encoder}.mp4'
            run([candidate, *selection, 'ffmpeg', '-y', '-i', source_path, '-an', '-c:v', 'libx264',
                 *extra, output], env=env)
            same(presented_keyframes(tools.ffprobe, output), expected, f'-g {gop} {encoder} keyframes against libx264')
            decode = gop is not None and (encoder == 'external' or gop == '0')
            same(packet_times(tools.ffprobe, output, decode), packet_times(tools.ffprobe, oracle, decode),
                 f'-g {gop} {encoder} packet times against libx264')
            decoded = root / f'gop-{gop}-{encoder}-decoded.yuv'
            run([tools.ffmpeg, '-v', 'error', '-xerror', '-i', output, '-an', '-f', 'rawvideo', decoded])
            same(decoded.stat().st_size, 251 * 384, f'-g {gop} {encoder} complete decode')
        rows.append(dict(gop=gop, keyframes=expected))
    return rows


def verify(args):
    tools = test_oracle.require(args.ffmpeg, args.ffmpeg.with_name('ffprobe'))
    root = args.output.resolve()
    root.mkdir(parents=True, exist_ok=False)
    environment = {**os.environ, 'COREAV_X264': '/nonexistent/native-cli-x264',
                   'COREAV_FFMPEG': str(tools.ffmpeg), 'COREAV_FALLBACK': str(tools.ffmpeg),
                   'COREAV_STRICT_SAFE': '0'}
    native_only = {**environment, 'COREAV_FFMPEG': '/nonexistent/native-cli-ffmpeg',
                   'COREAV_FALLBACK': '/nonexistent/native-cli-fallback',
                   'PATH': '/nonexistent/native-cli-path'}
    baseline_groups = {}
    encoder_changed = encoder_output_changed(args.driver, args.baseline_driver, root / 'encoder-identity')
    facts = (lambda path: native_facts(tools.ffprobe, path)) if encoder_changed else None
    anchors, base_streams, fact_cases = {}, {}, {}

    reshapes = []

    def reshape(current, previous, options):
        found = reshaped(tools.ffmpeg, tools.ffprobe, root, current, previous, options)
        if found:
            reshapes.append(current.name)
        return found

    paces = []

    def pace(current, previous, options):
        found = paced(tools.ffmpeg, root, current, previous, options)
        if found:
            paces.append(current.name)
            flagged = root / f'flagged-{current.name}'
            flagged.write_bytes(matroska.with_other_frame_duration(current.read_bytes()))
            same(paced(tools.ffmpeg, root, flagged, previous, options), False, 'another frame duration')
        return found

    respends = []

    def respend(current, previous, options):
        found = respent(tools.ffmpeg, tools.ffprobe, root, current, previous, options)
        if found:
            respends.append(current.name)
            flagged = root / f'flagged-{current.name}'
            flagged.write_bytes(with_flipped_frame_rate_flag(tools.ffmpeg, current))
            same(respent(tools.ffmpeg, tools.ffprobe, root, flagged, previous, options), False,
                 'one changed bit in the parameter sets')
        return found

    def pictures_changed(command, output):
        streams = [driver_stream(driver, tools.ffmpeg, tools.ffprobe, command, output, cache)[0]
                   for driver, cache in ((args.driver, anchors), (args.baseline_driver, base_streams))]
        return streams[0] != streams[1]

    retimes = []

    def retime(current, previous, options):
        found = retimed(tools.ffmpeg, tools.ffprobe, root, current, previous, options)
        if found:
            retimes.append(current.name)
            flagged = root / f'flagged-{current.name}'
            flagged.write_bytes(with_flipped_frame_rate_flag(tools.ffmpeg, current))
            same(retimed(tools.ffmpeg, tools.ffprobe, root, flagged, previous, options), False,
                 'one changed bit in the parameter sets')
            if current.suffix == '.mkv':
                flagged.write_bytes(matroska.with_broken_index(current.read_bytes()))
                try:
                    accepted = retimed(tools.ffmpeg, tools.ffprobe, root, flagged, previous, options)
                except ValueError:
                    accepted = False
                same(accepted, False, 'an index that points nowhere')
        return found

    def native(command, group, label, clock=None, base_input=None):
        if native_pair(args.candidate, args.baseline_native, command, env=native_only,
                       group=group, label=label, groups=baseline_groups, facts=clock or facts,
                       changed=None if clock else lambda output: pictures_changed(command, output),
                       base_input=base_input):
            fact_cases.setdefault(group, []).append(label)
        if encoder_changed:
            same_head_pictures(args.driver, tools.ffmpeg, tools.ffprobe, command, Path(command[-1]), anchors)

    def source(name, width=18, height=34, rate='30', extra=(), frames=4, raw=None, qp=18):
        path = root / f'{name}.mp4'
        if raw is None:
            raw = root / f'{name}.yuv'
            raw.write_bytes(crf.pictures(width, height, frames))
        run([tools.ffmpeg, '-v', 'error', '-f', 'rawvideo', '-pix_fmt', 'yuv420p',
             '-s', f'{width}x{height}', '-r', rate, '-i', raw, '-frames:v', frames,
             '-an', '-c:v', 'libx264', '-preset', 'ultrafast', '-qp', qp, '-bf', 0,
             '-color_primaries', 'bt709', '-color_trc', 'bt709', '-colorspace', 'bt709',
             '-x264-params', 'colorprim=bt709:transfer=bt709:colormatrix=bt709',
             *extra, path])
        return path

    source_path = source('source')
    source_info = json.loads(run([tools.ffprobe, '-v', 'error', '-show_streams', '-of', 'json', source_path]).stdout)['streams'][0]
    same([source_info.get(key) for key in ('color_space', 'color_transfer', 'color_primaries')],
         ['bt709'] * 3, 'generated BT.709 source metadata')
    fallback_environment = {**environment, 'COREAV_FALLBACK': str(deterministic_fallback(
        tools.ffmpeg, root / 'deterministic-fallback'))}
    unchanged_groups = unchanged_outputs(args, root, source_path, environment, fallback_environment,
                                         reshaped=reshape, paced=pace)
    raw = root / 'decoded-source.yuv'
    run([tools.ffmpeg, '-v', 'error', '-i', source_path, '-an', '-pix_fmt', 'yuv420p', '-f', 'rawvideo', raw])
    rows = []
    for mode, quality in CONTAINER_QUALITIES:
        reference = root / f'reference-{mode}-{quality}'
        reference.mkdir()
        expected = reference / 'reconstruction.yuv'
        run([args.driver, 18, 34, driver_quality(mode, quality), 4,
             raw, reference / 'stream.h264', expected, reference / 'own.yuv', 'true', 250])
        container = 'mp4'
        identity = None
        for threads in ('1', '2', '8', '0', 'auto'):
            output = root / f'native-{mode}-{quality}-{threads}.{container}'
            command = ['-i', source_path, '-an', '-c:v', 'libx264', f'-{mode}', quality,
                       '-threads', threads, output]
            native(command, 'quality-and-threads', f'{mode}-{quality}-threads-{threads}')
            if identity is None:
                identity = output.read_bytes()
            else:
                same(output.read_bytes(), identity, 'thread-independent complete output')
            if threads != '1':
                continue
            info = json.loads(run([tools.ffprobe, '-v', 'error', '-show_streams',
                                   '-show_packets', '-of', 'json', output]).stdout)
            stream, = info['streams']
            same((stream['profile'], stream['width'], stream['height'], stream['pix_fmt']),
                 ('High', 18, 34, 'yuv420p'), 'native output properties')
            same(stream['r_frame_rate'], '30/1', 'native output rate')
            same(len(info['packets']), 4, 'stored picture count')
            times = sorted(Fraction(p['pts']) * Fraction(stream['time_base']) for p in info['packets'])
            for index, time in enumerate(times):
                if abs(time - Fraction(index, 30)) > Fraction(1, 1000):
                    raise ValueError('stored presentation time differs')
            decoded = root / f'decoded-{mode}-{quality}.{container}.yuv'
            run([tools.ffmpeg, '-v', 'error', '-xerror', '-i', output, '-an', '-f', 'rawvideo', decoded])
            same(decoded.read_bytes(), expected.read_bytes(), 'pinned decoder reconstruction')
            own = root / f'own-{mode}-{quality}.{container}.yuv'
            run([args.candidate, 'ffmpeg', '-i', output, '-an', '-c:v', 'rawvideo',
                 '-pix_fmt', 'yuv420p', '-f', 'rawvideo', own], env=native_only)
            same(own.read_bytes(), expected.read_bytes(), 'CoreAV decoder reconstruction')
            elementary = root / f'syntax-{mode}-{quality}.{container}.h264'
            run([tools.ffmpeg, '-v', 'error', '-i', output, '-c:v', 'copy', '-an',
                 '-bsf:v', 'h264_mp4toannexb', '-f', 'h264', elementary])
            units = annexb_units(elementary.read_bytes())
            sps = next(n for n in units if n[0] & 31 == 7)
            pps = {}
            for n in units:
                if n[0] & 31 == 8:
                    same(pps.setdefault(syntax.rbsp(n).ue(), n), n, 'one picture parameter set per id')
            pictures = [n for n in units if n[0] & 31 in (1, 5)]

            def unit(picture):
                return [sps, *(pps[k] for k in sorted(pps)), picture] if picture[0] & 31 == 5 else [picture]

            repeated = b''.join(b'\0\0\0\1' + n for picture in pictures for n in unit(picture))
            qps, b_qps = ((crf.expected_qps(raw.read_bytes(), 18, 34, 4, quality, 250, 0),
                           {offset: crf.expected_qps(raw.read_bytes(), 18, 34, 4, quality, 250, offset)
                            for offset in (syntax.B_QP_OFFSET, syntax.MIDDLE_QP_OFFSET, syntax.OUTER_QP_OFFSET)})
                          if mode == 'crf' else (None, None))
            syntax.inspect(repeated, 18, 34, quality, 4, True, 120, picture_qps=qps, b_picture_qps=b_qps,
                           b_pictures=syntax.B_PICTURES)
            rows.append(dict(mode=mode, quality=quality, container=container, frames=4))

    noise = root / 'cavlc-fallback.yuv'
    noise.write_bytes(noise_pictures(48, 32, 6))
    noise_source = source('cavlc-fallback', 48, 32, frames=6, raw=noise, qp=1)
    decoded_noise = root / 'cavlc-fallback-decoded.yuv'
    run([tools.ffmpeg, '-v', 'error', '-i', noise_source, '-map', '0:v:0', '-an', '-pix_fmt', 'yuv420p',
         '-f', 'rawvideo', decoded_noise])
    fallback_crf = fallback_slices = None
    for quality in range(10, 31):
        prefix = root / f'cavlc-fallback-scan-{quality}'
        scan = run([args.driver, 48, 32, f'crf:{quality}', 6, decoded_noise, prefix.with_suffix('.h264'),
                    prefix.with_suffix('.recon.yuv'), prefix.with_suffix('.own.yuv'), 'true', 250], success=False)
        if scan.returncode == 0:
            fallback_slices = cavlc_slices(prefix.with_suffix('.h264').read_bytes())
            if fallback_slices:
                fallback_crf = quality
                break
    if fallback_crf is None:
        raise ValueError('no CRF from 10 to 30 codes the noise source with a CAVLC fallback picture')
    for container in ('mp4', 'mkv'):
        output = root / f'cavlc-fallback-native.{container}'
        command = ['-i', noise_source, '-an', '-c:v', 'libx264', '-crf', fallback_crf, output]
        if container == 'mp4':
            native(command, 'cavlc-fallback', f'crf-{fallback_crf}')
        else:
            run([args.candidate, '--native-h264-encoder', 'ffmpeg', *command], env=native_only)
        expected = same_head_pictures(args.driver, tools.ffmpeg, tools.ffprobe, command, output, anchors)
        decoded = output.with_name(f'{output.name}.decoded.yuv')
        run([tools.ffmpeg, '-v', 'error', '-xerror', '-i', output, '-an', '-f', 'rawvideo', decoded])
        same(decoded.read_bytes(), expected.read_bytes(), f'{output.name}: pinned decoder reconstruction')
        same(cavlc_slices(output.with_name(f'{output.name}.stored.h264').read_bytes()), fallback_slices,
             f'{output.name}: stored CAVLC fallback slices')

    capped = root / 'size-cap.yuv'
    capped.write_bytes(bytes(116 + value % 25 for value in random.Random(16).randbytes(1920 * 1080 * 3 // 2)))
    capped_source = source('size-cap', 1920, 1080, frames=1, raw=capped, qp=1)
    decoded_capped = root / 'size-cap-decoded.yuv'
    run([tools.ffmpeg, '-v', 'error', '-i', capped_source, '-map', '0:v:0', '-an', '-pix_fmt', 'yuv420p',
         '-f', 'rawvideo', decoded_capped])
    size_cap = {}
    for mode in ('qp', 'crf'):
        for quality in range(10, 31):
            prefix = root / f'size-cap-scan-{mode}-{quality}'
            if run([args.baseline_driver, 1920, 1080, f'crf:{quality}' if mode == 'crf' else quality, 1, decoded_capped,
                    prefix.with_suffix('.h264'), prefix.with_suffix('.recon.yuv'), prefix.with_suffix('.own.yuv'),
                    'true', 250], success=False).returncode == 0:
                size_cap[mode] = quality
                break
        if size_cap.get(mode, 10) == 10:
            raise ValueError(f'no {mode} from 11 to 30 is the finest at which the base codes the 1080p noise')
        native(['-i', capped_source, '-an', '-c:v', 'libx264', f'-{mode}', size_cap[mode],
                root / f'size-cap-{mode}.mp4'], 'size-cap', f'{mode}-{size_cap[mode]}')

    metadata_rows = []
    for index, (rate, sar, frames) in enumerate([
        ('24/1', '1/1', 4), ('25/1', '4/3', 4), ('24000/1001', '12/11', 4),
        ('30000/1001', '16/15', 4), ('60000/1001', '17/13', 4),
        ('25/2', '65535/65534', 4), ('1000/33', '40/33', 4), ('30/1', '4/3', 4),
        ('30000/1001', '16/15', 1),
        ('25/1', '17/13', 1),
    ]):
        rate, sar = Fraction(rate), Fraction(sar)
        path = source(f'metadata-{index}', rate=str(rate), frames=frames, extra=('-vf', f'setsar={sar}:max=65535'))
        decoded_source = root / f'metadata-source-{index}.yuv'
        run([tools.ffmpeg, '-v', 'error', '-i', path, '-an', '-f', 'rawvideo', decoded_source])
        for mode, quality in [('crf', 23), ('qp', 28)]:
            prefix = root / f'metadata-{index}-{mode}'
            reference = prefix.with_suffix('.reference.h264')
            reconstruction = prefix.with_suffix('.reference.yuv')
            run([args.driver, 18, 34, f'crf:{quality}' if mode == 'crf' else quality, frames,
                 decoded_source, reference, reconstruction, prefix.with_suffix('.reference-own.yuv'),
                 'true', 250, rate.numerator, rate.denominator, 0 if sar == 1 else sar.numerator, sar.denominator])
            identity = None
            for threads in ('1', '2', '8', '0', 'auto'):
                output = root / f'metadata-{index}-{mode}-{threads}.mp4'
                native(['-i', path, '-an', '-c:v', 'libx264', f'-{mode}', quality,
                        '-threads', threads, output], 'metadata-and-threads', f'{index}-{mode}-threads-{threads}')
                if identity is not None:
                    same(output.read_bytes(), identity, 'metadata thread-independent complete output')
                    continue
                identity = output.read_bytes()
                info = json.loads(run([tools.ffprobe, '-v', 'error', '-show_streams', '-show_packets',
                                       '-of', 'json', output]).stdout)
                stream, = info['streams']
                for field in ('r_frame_rate', 'avg_frame_rate'):
                    same(Fraction(stream[field]), rate, field)
                same(Fraction(stream['sample_aspect_ratio'].replace(':', '/')), sar, 'declared SAR')
                same(Fraction(stream['display_aspect_ratio'].replace(':', '/')), sar * Fraction(18, 34), 'DAR')
                same(sorted(Fraction(p['pts']) * Fraction(stream['time_base']) for p in info['packets']),
                     [Fraction(i) / rate for i in range(frames)], 'exact presentation clock')
                same(Fraction(info['packets'][-1]['duration']) * Fraction(stream['time_base']), 1 / rate, 'last duration')
                pasp = entry_aspect(identity)
                if pasp is None or pasp[1] - pasp[0] != 8:
                    raise ValueError('missing or malformed declared pasp')
                same(Fraction(*struct.unpack_from('>II', identity, pasp[0])), sar, 'independent MP4 pasp')
                elementary = output.with_suffix('.h264')
                run([tools.ffmpeg, '-v', 'error', '-i', output, '-c:v', 'copy', '-an',
                     '-bsf:v', 'h264_mp4toannexb', '-f', 'h264', elementary])
                units = annexb_units(elementary.read_bytes())
                same(sps_metadata(next(n for n in units if n[0] & 31 == 7)),
                     (rate, None if sar == 1 else sar), 'independent SPS metadata')
                reference_units = annexb_units(reference.read_bytes())
                same([n for n in units if n[0] & 31 in (7, 8)],
                     list(itertools.takewhile(lambda n: n[0] & 31 in (7, 8), reference_units)),
                     'fresh same-head parameter sets')
                same([n for n in units if n[0] & 31 in (1, 5)],
                     [n for n in reference_units if n[0] & 31 in (1, 5)], 'fresh same-head coded pictures')
                for executable, name in ((tools.ffmpeg, 'oracle'), (args.candidate, 'coreav')):
                    decoded = output.with_suffix(f'.{name}.yuv')
                    command = [executable, '-v', 'error', '-xerror', '-i', output, '-an', '-f', 'rawvideo', decoded] if name == 'oracle' else [executable, 'ffmpeg', '-i', output, '-an', '-c:v', 'rawvideo', '-pix_fmt', 'yuv420p', '-f', 'rawvideo', decoded]
                    run(command, env=native_only)
                    same(decoded.read_bytes(), reconstruction.read_bytes(), f'{name} metadata reconstruction')
            metadata_rows.append(dict(rate=str(rate), sar=str(sar), mode=mode, frames=frames))

    square = source('square-declaration', extra=('-vf', 'setsar=1'))
    square_bytes = square.read_bytes()
    pasp = entry_aspect(square_bytes)
    if pasp is None:
        raise ValueError('missing square source declaration')
    legacy_sources = [('absent', source_path), ('square', square)]
    unspecified = root / 'unspecified-aspect.mp4'
    data = bytearray(square_bytes)
    struct.pack_into('>II', data, pasp[0], 0, 1)
    unspecified.write_bytes(data)
    legacy_sources.append(('unspecified', unspecified))
    one_clock = source('legacy-one-clock', frames=1, extra=('-video_track_timescale', '30'))
    one_zero = root / 'legacy-one-zero.mp4'
    one_zero.write_bytes(terminal_duration(one_clock.read_bytes(), 0))
    final_zero = root / 'legacy-final-zero.mp4'
    final_zero.write_bytes(terminal_duration(source_path.read_bytes(), 0))
    legacy_sources.extend([('one-zero-duration', one_zero), ('final-zero-duration', final_zero)])
    for label, path in legacy_sources:
        native(['-i', path, '-an', '-c:v', 'libx264', root / f'legacy-{label}.mp4'], 'legacy', label)

    flat = root / 'gop.yuv'
    flat.write_bytes(bytes([128]) * (384 * 251))
    gop_source = source('gop', width=16, height=16, frames=251, raw=flat)
    gop_output = root / 'gop-native.mp4'
    native(['-i', gop_source, '-an', '-c:v', 'libx264', gop_output], 'gop', '251-pictures')
    gop_packets = json.loads(run([tools.ffprobe, '-v', 'error', '-show_packets', '-of', 'json', gop_output]).stdout)['packets']
    same(len(gop_packets), 251, 'default-quality GOP picture count')
    same([i for i,p in enumerate(gop_packets) if 'K' in p['flags']], [0, 250], 'native IDR interval')
    gop_decoded = root / 'gop-decoded.yuv'
    run([tools.ffmpeg, '-v', 'error', '-xerror', '-i', gop_output, '-an', '-f', 'rawvideo', gop_decoded])
    same(gop_decoded.stat().st_size, 251 * 384, 'complete GOP decode')
    gop_rows = libx264_keyframes(args.candidate, tools, gop_source, root, native_only)

    fallback_cases = []
    fallback_results = []
    newly = []

    def newly_native(binary, selected, source_path, extra, container):
        """Whether `binary` hands to FFmpeg a command that the candidate runs itself."""
        codes = []
        for program in (binary, args.candidate):
            command = [program, *(['--native-h264-encoder'] if selected else []), 'ffmpeg', '-y', '-i', source_path,
                       '-an', '-c:v', 'libx264', *extra, root / f'newly-native.{container}']
            codes.append(run(command, env={**environment, 'COREAV_FALLBACK': 'none'}, success=False).returncode)
        return codes == [4, 0]

    def pictures(path):
        return run([tools.ffmpeg, '-v', 'error', '-xerror', '-i', path, '-an', '-f', 'rawvideo', '-']).stdout

    def compare(source_path, extra, label, container='mp4'):
        comparison_environment = fallback_environment if container in ('mkv', 'webm') else environment
        if container in ('mkv', 'webm'):
            destination = root / f'excluded-{label}.{container}'
            destination.write_bytes(b'preserved destination')
            before = {path.name for path in root.iterdir()}
            result = run([args.candidate, '--native-h264-encoder', 'ffmpeg', '-y', '-i', source_path,
                          '-an', '-c:v', 'libx264', *extra, destination], env=native_only, success=False)
            if result.returncode == 0:
                raise ValueError(f'excluded/{label}/native-only unexpectedly succeeded')
            same(destination.read_bytes(), b'preserved destination', f'excluded/{label}/destination preservation')
            same({path.name for path in root.iterdir()}, before, f'excluded/{label}/staging cleanup')
        outputs = []
        statuses = []
        for selected in (False, True):
            output = root / f'fallback-{label}-{selected}.{container}'
            output.write_bytes(b'preserved destination')
            command = [args.candidate, *(['--native-h264-encoder'] if selected else []),
                       'ffmpeg', '-y', '-i', source_path, '-an', '-c:v', 'libx264', *extra, output]
            result = run(command, env=comparison_environment, success=False)
            statuses.append(result.returncode)
            outputs.append(output.read_bytes())
        same(statuses[1], statuses[0], f'fallback/{label}/exit status')
        same(outputs[1], outputs[0], f'complete fallback bytes ({label})')
        required_success = label in ('unsupported-matroska-option', 'matroska-high-rate', 'matroska-rounded-collision')
        if required_success:
            for mode, status, contents in zip(('unselected', 'selected'), statuses, outputs):
                require_fallback_success(status, contents, f'{label}/{mode}')
        receipt = dict(case=label, container=container, candidate_unselected=statuses[0],
                       candidate_selected=statuses[1], output_replaced=outputs[0] != b'preserved destination')
        for name, binary, selected in [('external-base', args.baseline_external, False),
                                       ('native-base', args.baseline_native, True)]:
            output = root / f'fallback-{label}-{name}.{container}'
            output.write_bytes(b'preserved destination')
            result = run([binary, *(['--native-h264-encoder'] if selected else []), 'ffmpeg',
                          '-y', '-i', source_path, '-an', '-c:v', 'libx264', *extra, output],
                         env=comparison_environment, success=False)
            same(result.returncode, statuses[0], f'actual-base/fallback/{label}/{name}/status')
            rebrand(output)
            actual, expected, compared = without_new_tags(outputs[0], output.read_bytes(), container)
            if actual != expected and newly_native(binary, selected, source_path, extra, container):
                same(pictures(root / f'fallback-{label}-{selected}.{container}'), pictures(output),
                     f'actual-base/fallback/{label}/{name}/pictures')
                newly.append(f'{label}/{name}')
            elif actual == expected or not any(
                    corrected(root / f'fallback-{label}-{selected}.{container}', output,
                              ['-i', source_path, '-an', '-c:v', 'libx264', *extra])
                    for corrected in (reshape, respend, retime)):
                same(actual, expected, f'actual-base/fallback/{label}/{name}/{compared}')
            if required_success:
                require_fallback_success(result.returncode, output.read_bytes(), f'{label}/{name}')
            receipt[name] = result.returncode
        fallback_cases.append(label)
        fallback_results.append(receipt)

    options = [('-profile:v', 'high'), ('-profile:v', 'baseline'), ('-bf', '2'),
               ('-b:v', '100k'), ('-maxrate', '100k', '-bufsize', '200k'),
               ('-preset', 'fast'), ('-pix_fmt', 'yuv420p10le'), ('-pix_fmt', 'yuv444p'),
               ('-crf', '9'), ('-crf', '23.5'), ('-qp', '9'), ('-qp', '23.5'),
               ('-crf', '23', '-qp', '24'), ('-tune', 'film'), ('-g', '-1'), ('-g', '12.5'),
               ('-g:v', '12'), ('-g', '12', '-keyint_min', '12'), ('-g', '0', '-bf', '2'),
               ('-x264-params', 'cabac=1'), ('-vf', 'scale=32:32'), ('-s', '32x32')]
    for index, extra in enumerate(options):
        compare(source_path, extra, f'option-{index}')
    compare(source_path, ('-map', '0:v:0?'), 'optional-map')
    compare(source_path, ('-bf', '2'), 'unsupported-matroska-option', 'mkv')
    compare(source_path, (), 'webm', 'webm')
    high_rate = source('high-rate', rate='1001')
    compare(high_rate, (), 'matroska-high-rate', 'mkv')
    collision = source('rounded-collision', rate='2000', frames=4)
    compare(collision, (), 'matroska-rounded-collision', 'mkv')
    for name, parameters in [('small', dict(width=14, height=16)),
                             ('wide', dict(width=1922, height=16, frames=1)),
                             ('tall', dict(width=16, height=1082, frames=1)),
                             ('4k', dict(width=3840, height=2160, frames=1)),
                             ('depth10', dict(extra=('-pix_fmt', 'yuv420p10le'))),
                             ('chroma444', dict(extra=('-pix_fmt', 'yuv444p'))),
                             ('hdr', dict(extra=('-x264-params', 'colorprim=bt709:transfer=smpte2084:colormatrix=bt709'))),
                             ('interlace', dict(width=32, height=32, extra=('-flags', '+ildct+ilme', '-x264-params', 'tff=1')))]:
        compare(source(name, **parameters), (), name)

    variable = source('variable-rate', extra=('-vf', 'setpts=if(gte(N\\,2)\\,N+1\\,N)/30/TB',
                                              '-fps_mode', 'passthrough'))
    compare(variable, ('-fps_mode', 'passthrough'), 'variable-rate')
    compare(variable, (), 'variable-native-clock')
    compare(variable, (), 'matroska-variable-clock', 'mkv')
    rounded = source('rounded-clock', rate='30000/1001', extra=('-video_track_timescale', '1000'))
    rounded_command = ['-i', rounded, '-an', '-c:v', 'libx264', root / 'rounded-clock-native.mp4']
    run([args.candidate, '--native-h264-encoder', 'ffmpeg', *rounded_command], env=native_only)
    oracle_clock(tools, rounded_command, rounded_command[-1])
    for label, timescale, reordered in (('wide-clock', 1_200_000_000, False), ('signed-clock', 600_000_000, False),
                                        ('four-gap-clock', 300_000_000, False), ('five-gap-clock', 250_000_000, False),
                                        ('narrow-clock', 200_000_000, True)):
        generated = source(label + '-source', rate='1/2', extra=('-use_editlist', '0', '-video_track_timescale', '1000000000'))
        clock = root / f'{label}.mp4'
        clock.write_bytes(media_clock(generated.read_bytes(), timescale, 2 * timescale))
        output = root / f'{label}-native.mp4'
        run([args.candidate, '--native-h264-encoder', 'ffmpeg', '-i', clock, '-an', '-c:v', 'libx264', output],
            env=native_only)
        elementary = root / f'{label}-native.h264'
        run([tools.ffmpeg, '-v', 'error', '-i', output, '-c:v', 'copy', '-an', '-bsf:v', 'h264_mp4toannexb',
             '-f', 'h264', elementary])
        same(presentation_bound(tools.ffprobe, output, elementary), [2 * timescale * i for i in range(4)],
             f'{label} presentation times')
        same(output_positions(annexb_units(elementary.read_bytes())) != list(range(4)), reordered,
             f'{label} reordering')
        decoded = run([tools.ffmpeg, '-v', 'error', '-xerror', '-i', output, '-f', 'rawvideo', '-']).stdout
        own = run([args.candidate, 'ffmpeg', '-i', output, '-an', '-c:v', 'rawvideo', '-pix_fmt', 'yuv420p',
                   '-f', 'rawvideo', '-'], env=native_only).stdout
        same(len(decoded), 4 * 18 * 34 * 3 // 2, f'{label} decoded pictures')
        same(own, decoded, f'{label} CoreAV decoder against the pinned decoder')
    for label, parameters in [
        ('zero-duration-new-rate', dict(rate='25', frames=1, extra=('-video_track_timescale', '25'))),
        ('zero-duration-new-aspect', dict(frames=1, extra=('-video_track_timescale', '30', '-vf', 'setsar=4/3'))),
    ]:
        original = source(label + '-source', **parameters)
        path = root / f'{label}.mp4'
        path.write_bytes(terminal_duration(original.read_bytes(), 0))
        output = root / f'{label}-native-only.mp4'
        rejected = run([args.candidate, '--native-h264-encoder', 'ffmpeg', '-i', path,
                        '-an', '-c:v', 'libx264', output], env=native_only, success=False)
        same(rejected.returncode, 4, 'new metadata cannot inherit the legacy zero-duration default')
        if output.exists() or b'no encoder program' not in rejected.stderr:
            raise ValueError('zero-duration control failed outside the existing encoder fallback')
        compare(path, (), label)
    last_unequal = root / 'unequal-final-duration.mp4'
    last_unequal.write_bytes(terminal_duration(source_path.read_bytes(), 1024))
    compare(last_unequal, (), 'unequal-final-duration')
    large = source('large-square-declaration', width=1920, height=1080, frames=1, extra=('-vf', 'setsar=1')).read_bytes()
    for label, original, sar in [('unsupported-aspect', square_bytes, (65536, 65535)),
                                 ('display-overflow', large, (35, 1))]:
        data = bytearray(original)
        struct.pack_into('>II', data, entry_aspect(original)[0], *sar)
        path = root / f'{label}.mp4'
        path.write_bytes(data)
        compare(path, (), label)

    state = 17
    dense = bytearray()
    for _ in range(384):
        state ^= state << 13 & 0xffffffff
        state ^= state >> 17
        state ^= state << 5 & 0xffffffff
        dense.append(state & 255)
    mixed = root / 'late-limit.yuv'
    mixed.write_bytes(bytes([128]) * (384 * 250) + dense)
    late = source('late-limit', width=16, height=16, frames=251, raw=mixed, extra=('-qp', '1'))
    decoded_late = root / 'late-decoded.yuv'
    run([tools.ffmpeg, '-v', 'error', '-i', late, '-f', 'rawvideo', decoded_late])
    late_reference = root / 'late-reconstruction.yuv'
    rejected = run([args.driver, 16, 16, 10, 251, decoded_late, root / 'late.h264', late_reference,
                    root / 'late-own.yuv', 'true', 250], success=False)
    if rejected.returncode == 0 or late_reference.stat().st_size != 384 * 250 or b'MacroblockLimit' not in rejected.stderr:
        raise ValueError('late fixture did not hit the native coding limit after 250 pictures')
    first_only = root / 'first-only.mp4'
    run([tools.ffmpeg, '-v', 'error', '-i', late, '-frames:v', 1, '-c:v', 'copy', first_only])
    run([args.candidate, '--native-h264-encoder', 'ffmpeg', '-i', first_only,
         '-an', '-c:v', 'libx264', '-qp', 10, root / 'first-native.mp4'], env=native_only)
    destination = root / 'late-preserved.mp4'
    destination.write_bytes(b'preserved destination')
    before = {path.name for path in root.iterdir()}
    rejected = run([args.candidate, '--native-h264-encoder', 'ffmpeg', '-y', '-i', late,
                    '-an', '-c:v', 'libx264', '-qp', 10, destination], env=native_only, success=False)
    if rejected.returncode == 0:
        raise ValueError('native-only late coding limit unexpectedly succeeded')
    same(destination.read_bytes(), b'preserved destination', 'late-refusal destination preservation')
    same({path.name for path in root.iterdir()}, before, 'late-refusal staging cleanup')
    compare(late, ('-qp', '10'), 'late-coding-limit')

    matroska_rows = matroska_matrix(args, tools, root, source, native, native_only,
                                    source_path, legacy_sources, gop_source)
    opus_edit_source = root / 'audio-mp4-opus-source.mp4'
    opus_edit_command = ['-c:v', 'libx264', '-c:a', 'copy', '-fps_mode', 'passthrough']
    for group, labels in unchanged_outputs(
        args, root, opus_edit_source, environment, fallback_environment,
        commands=[('opus-source-edit', opus_edit_command)], skip={('mkv', 'unselected')}, reshaped=reshape,
    ).items():
        unchanged_groups[group].extend(labels)
    ordinary_opus_edit = edited_opus_matroska(args, tools.ffmpeg, tools.ffprobe, root, opus_edit_source,
                                              opus_edit_command, fallback_environment)
    summary = dict(native=rows, metadata=metadata_rows, legacy_native_cases=len(legacy_sources),
                   legacy_native_shapes=[label for label, _ in legacy_sources], gop_frames=251,
                   gop_keyframes=gop_rows,
                   fallback_cases=fallback_cases, default_bytes_unchanged=True,
                   fallback_results=fallback_results,
                   baseline_revision=args.baseline_revision,
                   encoder_output_changed=encoder_changed,
                   same_head_picture_references=len(anchors),
                   cavlc_fallback=dict(crf=fallback_crf, slices=fallback_slices), size_cap=size_cap,
                   actual_base_mp4=byte_groups(baseline_groups),
                   actual_base_mp4_container_facts=byte_groups(fact_cases),
                   actual_base_default_unselected_external_whole_bytes=byte_groups(unchanged_groups),
                   actual_base_fallback_whole_bytes=dict(count=len(fallback_cases) * 2 - len(newly), cases=fallback_cases),
                   actual_base_fallback_newly_native=newly,
                   actual_base_reshaped=reshapes, actual_base_paced=paces,
                   actual_base_respent=respends, actual_base_retimed=retimes,
                   matroska_fallback_oracle_output_flags=['-fflags', '+bitexact'],
                   matroska_fallback_oracle_contexts=['excluded-controls', 'default-unselected-external-byte-comparisons'],
                   source_opus_pcm=dict(cases=sum('source_opus_pcm' in row for row in matroska_rows),
                                        direct_decodes=sum(row.get('source_opus_pcm', {}).get('verification') == 'direct-decode'
                                                           for row in matroska_rows)),
                   native_matroska=matroska_rows,
                   ordinary_matroska_opus_edit=ordinary_opus_edit)
    (root / 'summary.json').write_text(json.dumps(summary, indent=2) + '\n')
    print(f'native CLI: {sum(map(len, baseline_groups.values()))} actual-base MP4 cases, '
          f'{sum(map(len, fact_cases.values()))} of them by container facts, '
          f'{sum(map(len, unchanged_groups.values()))} default/unselected/external byte cases, '
          f'{len(matroska_rows)} native Matroska cases; named groups in summary.json')


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    for name in ('candidate', 'default-candidate', 'baseline-default', 'baseline-external', 'baseline-native', 'driver',
                 'baseline-driver', 'ffmpeg', 'output'):
        parser.add_argument('--' + name, type=Path, required=True)
    parser.add_argument('--baseline-revision', required=True)
    args = parser.parse_args()
    if not re.fullmatch('[0-9a-f]{40}', args.baseline_revision):
        parser.error('--baseline-revision must be the full SHA of the checkout used to build the baseline binaries')
    for name in ('candidate', 'default_candidate', 'baseline_default', 'baseline_external', 'baseline_native', 'driver',
                 'baseline_driver', 'ffmpeg'):
        setattr(args, name, getattr(args, name).resolve())
    verify(args)


if __name__ == '__main__':
    main()
