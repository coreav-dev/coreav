#!/usr/bin/env python3
"""libopus ends every packet of the native encoder in the encoder's range.

RFC 6716 5.1 calls the comparison of the range coder's final state "a powerful
tool" to find an encoder and a decoder that disagree. coreav-opus's tests
compare CoreAV's encoder with CoreAV's decoder; both run the same code between
the range coder and the synthesis, so an error in it could pass them. This
asks libopus, another decoder, about the same packets
(docs/design/opus-encoder.md, "Verification").

    COREAV_OPUS_STREAMS=DIR cargo test --release -p coreav-opus --features encoder
    python3 -I scripts/opus_final_range.py DIR

Each file of DIR is a sequence of records: a packet's length and its final
range, 32 bits each and big-endian, then the packet. The library is the
system's libopus, or the one --library names. Prints a line per stream. Exit
status 0 when every packet decodes to 20 ms in the same final range, 1
otherwise. Python standard library only.
"""

import argparse
import ctypes
import ctypes.util
import pathlib
import struct
import sys

SAMPLE_RATE = 48_000
FRAME = 960
# The public OPUS_GET_FINAL_RANGE request of opus_decoder_ctl.
GET_FINAL_RANGE = 4031


def load(name):
    """libopus, with the types of the four calls used."""
    lib = ctypes.CDLL(name)
    lib.opus_get_version_string.restype = ctypes.c_char_p
    lib.opus_decoder_create.restype = ctypes.c_void_p
    lib.opus_decoder_create.argtypes = [ctypes.c_int32, ctypes.c_int, ctypes.POINTER(ctypes.c_int)]
    lib.opus_decoder_destroy.argtypes = [ctypes.c_void_p]
    lib.opus_decoder_destroy.restype = None
    lib.opus_decode_float.argtypes = [
        ctypes.c_void_p, ctypes.c_char_p, ctypes.c_int32,
        ctypes.POINTER(ctypes.c_float), ctypes.c_int, ctypes.c_int]
    # Only the fixed arguments: the request's own is variadic.
    lib.opus_decoder_ctl.argtypes = [ctypes.c_void_p, ctypes.c_int]
    return lib


def records(data):
    """The (packet, final range) pairs of a stream."""
    at = 0
    while at < len(data):
        if len(data) - at < 8:
            raise ValueError('the stream ends inside a record')
        size, final_range = struct.unpack_from('>II', data, at)
        packet = data[at + 8:at + 8 + size]
        if len(packet) != size or not size:
            raise ValueError('the stream ends inside a packet')
        yield packet, final_range
        at += 8 + size


def check(lib, data):
    """The packets of a stream, and what is wrong with the first bad one."""
    channels = 2 if len(data) > 8 and data[8] & 4 else 1
    error = ctypes.c_int()
    decoder = lib.opus_decoder_create(SAMPLE_RATE, channels, ctypes.byref(error))
    if error.value or not decoder:
        raise RuntimeError(f'opus_decoder_create: {error.value}')
    pcm = (ctypes.c_float * (FRAME * channels))()
    count = 0
    try:
        for packet, want in records(data):
            samples = lib.opus_decode_float(decoder, packet, len(packet), pcm, FRAME, 0)
            if samples != FRAME:
                return count, f'packet {count}: opus_decode_float returned {samples}'
            got = ctypes.c_uint32()
            if lib.opus_decoder_ctl(decoder, GET_FINAL_RANGE, ctypes.byref(got)):
                return count, f'packet {count}: no final range'
            if got.value != want:
                return count, f'packet {count}: final range {got.value:#x}, not {want:#x}'
            count += 1
    finally:
        lib.opus_decoder_destroy(decoder)
    return count, None if count else 'no packets'


def main(argv=None):
    parser = argparse.ArgumentParser(description=__doc__.split('\n', 1)[0])
    parser.add_argument('streams', type=pathlib.Path)
    parser.add_argument('--library', default=ctypes.util.find_library('opus'))
    args = parser.parse_args(argv)
    if not args.library:
        parser.error('no libopus: install it or name it with --library')
    lib = load(args.library)
    print(lib.opus_get_version_string().decode())
    paths = sorted(args.streams.glob('*.opus-packets'))
    if not paths:
        parser.error(f'no streams in {args.streams}')
    total, failed = 0, 0
    for path in paths:
        count, problem = check(lib, path.read_bytes())
        total += count
        failed += problem is not None
        print(f'{path.name}: {problem or f"{count} packets"}')
    print(f'{total} packets in {len(paths)} streams agree; {failed} streams do not')
    return 1 if failed else 0


if __name__ == '__main__':
    sys.exit(main())
