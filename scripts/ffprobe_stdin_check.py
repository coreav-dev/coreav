#!/usr/bin/env python3
"""Check ffprobe output and replay for generated media on standard input."""

import argparse
import fcntl
import hashlib
import json
import os
from pathlib import Path
import re
import resource
import selectors
import signal
import socket
import struct
import subprocess
import sys
import tempfile
import threading
import time

sys.path.insert(0, str(Path(__file__).resolve().parent))
from input_summary_check import Oracle, CheckFailure as OracleFailure, extract_summary


class CheckFailure(Exception):
    pass


def run(argv, data=None, *, env=None, stdin=None):
    source = {'input': data} if stdin is None else {'stdin': stdin}
    try:
        return subprocess.run(list(map(str, argv)), capture_output=True, timeout=30, env=env,
                              **source)
    except subprocess.TimeoutExpired:
        raise CheckFailure('child-timeout') from None
    except OSError:
        raise CheckFailure('child-spawn') from None


JSON = ('-v', 'error', '-of', 'json', '-show_format', '-show_streams')
SECTIONS = (
    JSON,
    ('-of', 'json', '-show_format', '-show_streams'),
    ('-v', 'error', '-of', 'json=compact=1', '-show_format', '-show_streams'),
    ('-v', 'error', '-show_format', '-show_streams', '-show_chapters', '-show_programs'),
    ('-v', 'quiet', '-of', 'csv=p=0', '-show_entries', 'format=duration'),
    ('-v', 'error', '-select_streams', 'v:0', '-of', 'default=nw=1',
     '-show_entries', 'stream=width,height,pix_fmt,r_frame_rate:format=size,bit_rate'),
    ('-v', 'error', '-f', 'mov,mp4,m4a,3gp,3g2,mj2', '-of', 'json', '-show_format'),
    ('-v', 'error', '-pretty', '-of', 'flat', '-show_format', '-show_streams', '-show_error'),
)
SUMMARIES = ((), ('-v', 'warning'))
SPELLINGS = ('pipe:0', 'pipe:', '-')
UNREAD_CONFIGURATION = re.compile(rb'is_avc"?(?:=|: )"?false')


def boxes(data):
    at = 0
    while at < len(data):
        size, = struct.unpack('>I', data[at:at + 4])
        yield data[at + 4:at + 8], data[at:at + size]
        at += size


def apart(data, distance):
    """Moves the movie box of a file that ends in it further from the samples."""
    return b''.join((struct.pack('>I4s', distance, b'free') + bytes(distance - 8)
                     if kind == b'moov' else b'') + box for kind, box in boxes(data))


def rearranged(data, order, gap=0):
    """Stores the chunks of a moov-first file by `order`, `gap` bytes after the first.

    `order` takes whether a chunk is audio and its number in its track.
    """
    kinds = dict(boxes(data))
    movie, chunks, at = bytearray(kinds[b'moov']), [], 0
    while (at := movie.find(b'trak', at + 1)) >= 0:
        def table(kind):
            start = movie.index(kind, at) + 8
            return start + 4, struct.unpack_from('>I', movie, start)[0]
        audio = movie[movie.index(b'hdlr', at) + 12:][:4] == b'soun'
        sizes_at, count = movie.index(b'stsz', at) + 16, struct.unpack_from(
            '>I', movie, movie.index(b'stsz', at) + 12)[0]
        sizes = struct.unpack_from('>%dI' % count, movie, sizes_at)
        runs_at, runs = table(b'stsc')
        runs = [struct.unpack_from('>3I', movie, runs_at + 12 * n) for n in range(runs)]
        offsets_at, offsets = table(b'stco')
        sample = 0
        for chunk in range(offsets):
            held = [run[1] for run in runs if run[0] <= chunk + 1][-1]
            size = sum(sizes[sample:sample + held])
            sample += held
            where = offsets_at + 4 * chunk
            start, = struct.unpack_from('>I', movie, where)
            chunks.append((order(audio, chunk), start, where, data[start:start + size]))
    head = b''.join(box for kind, box in boxes(data) if kind == b'ftyp')
    payload, base = b'', len(head) + len(movie) + 8
    for _, _, where, chunk in sorted(chunks):
        struct.pack_into('>I', movie, where, base + len(payload))
        payload += chunk
        if where == min(chunks)[2]:
            payload += bytes(gap)
    return head + bytes(movie) + struct.pack('>I4s', len(payload) + 8, b'mdat') + payload


def media_later(data):
    """Puts a media box without samples in front of the one that has them."""
    movie, extra = bytearray(dict(boxes(data))[b'moov']), struct.pack('>I4s', 108, b'mdat') + bytes(100)
    at = 0
    while (at := movie.find(b'stco', at + 1)) >= 0:
        for entry in range(at + 12, at + 12 + 4 * struct.unpack_from('>I', movie, at + 8)[0], 4):
            struct.pack_into('>I', movie, entry,
                             struct.unpack_from('>I', movie, entry)[0] + len(extra))
    return b''.join(bytes(movie) if kind == b'moov' else extra + box if kind == b'mdat' else box
                    for kind, box in boxes(data))


def media_at(data):
    """Where the media of a file with one media box begins."""
    at = 0
    for kind, box in boxes(data):
        at += 8
        if kind == b'mdat':
            return at
        at += len(box) - 8
    raise CheckFailure('fixture-buffer-contrast')


def same_summary(native, reference, name):
    if native.returncode or reference.returncode or native.stdout or reference.stdout:
        raise CheckFailure('native-' + name)
    if b'Input #0' not in reference.stderr:
        return native.stderr == reference.stderr
    return native.stderr == extract_summary(reference.stderr, name)


def errors(result):
    """The errors on standard error, without the addresses `ffprobe` logs."""
    lines = re.sub(rb' @ 0x[0-9a-f]+\]', b']', result.stderr).splitlines()
    return [line for line in lines if line.endswith(b': partial file')], len(lines)


def media(oracle, root):
    """Every case: its name, bytes, and whether sections and summaries are native."""
    size = ['-f', 'lavfi', '-i']
    video = [*size, 'testsrc2=s=128x96:r=10:d=0.4']
    sound = [*size, 'sine=frequency=709:sample_rate=48000:duration=0.4']
    x264 = ['-c:v', 'libx264', '-threads:v', '1', '-pix_fmt', 'yuv420p']
    codecs = [*x264, '-c:a', 'aac']
    front = ['-movflags', '+faststart']
    large = [*size, 'testsrc2=s=1280x720:r=30:d=6', *size, 'sine=sample_rate=48000:duration=6',
             *x264, '-preset', 'ultrafast', '-b:v', '12M', '-minrate', '12M', '-maxrate', '12M',
             '-bufsize', '1M', '-nal-hrd', 'cbr', '-c:a', 'aac']
    registered = [*size, 'testsrc2=size=64x48:rate=10:duration=2',
                  *size, 'sine=frequency=440:sample_rate=48000:duration=2',
                  '-c:v', 'libx264', '-pix_fmt', 'yuv420p', '-c:a', 'aac']
    subtitle = root / 'subtitle.srt'
    subtitle.write_text('1\n00:00:00,000 --> 00:00:00,300\ntext\n')
    made = {}
    for name, suffix, options in (
        ('faststart', 'mp4', [*video, *sound, *codecs, *front]),
        ('faststart-large', 'mp4', [*size, 'testsrc2=s=320x240:r=30:d=1', '-c:v', 'libx264',
                                    '-threads:v', '1', '-crf', '8', *front]),
        ('faststart-mixed', 'mp4', [*size, 'testsrc2=s=320x240:r=30:d=1.5', *size,
                                    'sine=sample_rate=48000:duration=1.5', *codecs, '-crf', '8',
                                    *front]),
        ('faststart-long', 'mp4', [*large, *front]),
        ('tail-moov', 'mp4', [*video, *sound, *codecs]),
        ('tail-registered', 'mp4', registered),
        ('tail-long', 'mp4', large),
        ('tail-colour', 'mp4', [*video, *x264, '-colorspace', 'bt709', '-color_range', 'tv',
                                '-color_primaries', 'bt709', '-color_trc', 'bt709']),
        ('tail-colr', 'mp4', [*video, *x264, '-colorspace', 'bt709', '-color_primaries', 'bt709',
                              '-color_trc', 'bt709', '-movflags', '+write_colr']),
        ('tail-cadence', 'mp4', [*size, 'testsrc2=s=128x96:r=25:d=2', '-vf',
                                 "select='not(mod(n,7))+not(mod(n,5))'", '-fps_mode', 'vfr',
                                 *x264]),
        ('tail-interlaced', 'mp4', [*video, *x264, '-flags', '+ildct+ilme']),
        ('faststart-interlaced', 'mp4', [*video, *x264, '-flags', '+ildct+ilme', *front]),
        ('tail-audio', 'm4a', [*sound, '-c:a', 'aac']),
        ('tail-ac3', 'mp4', [*video, *sound, *x264, '-c:a', 'ac3']),
        ('faststart-prores', 'mov', [*size, 'testsrc2=s=1280x720:r=10:d=0.4', *sound,
                                     '-c:v', 'prores', '-c:a', 'pcm_s16le', *front]),
        ('faststart-subtitle', 'mp4', [*video, '-i', subtitle, *x264, '-c:s', 'mov_text', *front]),
        ('tail-timecode', 'mov', [*video, *x264, '-timecode', '01:02:03:04']),
        ('fragmented', 'mp4', [*video, *sound, *codecs, '-movflags', 'frag_keyframe+empty_moov']),
        ('matroska', 'mkv', [*video, *sound, *codecs]),
        ('transport', 'ts', [*video, *sound, *codecs]),
    ):
        path = root / (name + '.' + suffix)
        done = run([oracle.ffmpeg, '-nostdin', '-v', 'error', '-y', *options, path])
        if done.returncode or not path.is_file():
            raise CheckFailure('fixture-generation')
        made[name] = path.read_bytes()
    kinds = [kind for kind, _ in boxes(made['tail-moov'])]
    if len(made['faststart-large']) <= 65536 or len(made['faststart-long']) <= 6_100_000 \
            or len(made['tail-long']) <= 6_100_000 or kinds.index(b'mdat') > kinds.index(b'moov') \
            or max(len(made['tail-moov']), len(made['tail-registered'])) > 32768:
        raise CheckFailure('fixture-buffer-contrast')
    malformed = bytearray(made['faststart'])
    child = malformed.index(b'moov') + 4
    malformed[child:child + 4] = b'\xff\xff\xff\xff'
    far = 200_000
    explicit, implicit = b'\x11\x88\x56\xe5\x00', b'\x11\x88\x00\x00\x00'
    if made['tail-registered'].count(explicit) != 1 or b'colr' not in made['tail-colr']:
        raise CheckFailure('fixture-buffer-contrast')
    cases = [
        ('faststart', made['faststart'], True, True),
        ('faststart-large', made['faststart-large'], True, True),
        ('faststart-long', made['faststart-long'], True, True),
        ('faststart-trailing', made['faststart-long'] + b'not a box', True, True),
        ('tail-moov', made['tail-moov'], True, True),
        ('tail-registered', made['tail-registered'], True, True),
        ('tail-long', made['tail-long'], True, False),
        ('tail-far', apart(made['tail-registered'], far), True, False),
        ('tail-audio', apart(made['tail-audio'], far), True, False),
        ('tail-cadence', apart(made['tail-cadence'], far), True, False),
        ('tail-colour', apart(made['tail-colour'], far), True, False),
        ('tail-band', apart(made['tail-moov'], 40_000), False, False),
        ('tail-ac3', apart(made['tail-ac3'], far), False, False),
        ('tail-interlaced', made['tail-interlaced'], False, False),
        ('tail-timecode', made['tail-timecode'], False, False),
        ('tail-colr', apart(made['tail-colr'], far), False, False),
        ('tail-implicit', apart(made['tail-registered'].replace(explicit, implicit), far),
         False, False),
        ('audio-last', rearranged(made['faststart-long'], lambda audio, _: audio), False, False),
        ('audio-late', rearranged(made['faststart-long'], lambda audio, chunk: audio and chunk > 0),
         False, False),
        ('audio-far', rearranged(made['faststart-long'], lambda *_: 0, 1_200_000), False, False),
        ('truncated-prores',
         made['faststart-prores'][:media_at(made['faststart-prores']) + 20_000], False, False),
        ('fragmented', made['fragmented'], False, False),
        ('matroska', made['matroska'], False, False),
        ('transport', made['transport'], False, False),
        ('empty', b'', False, False),
        ('truncated', made['faststart'][:64], False, False),
        ('truncated-long', made['faststart-long'][:1_500_000], True, True),
        ('truncated-first', made['faststart-long'][:media_at(made['faststart-long']) + 100],
         False, False),
        ('truncated-tail', made['tail-moov'][:-100], False, False),
        ('malformed-movie', bytes(malformed), False, False),
    ]
    return cases


def refer(oracle, command, data):
    """The reference's answer, its H.264 decoder having read the configuration.

    Without samples it prints `is_avc` before or after its decoder thread has
    set it, so the same command gives either value from run to run.
    """
    for _ in range(20):
        result = run([oracle.ffprobe, '-hide_banner', *command], data)
        if not UNREAD_CONFIGURATION.search(result.stdout):
            return result
    raise CheckFailure('reference-unstable')


def check_case(coreav, oracle, case, env, fallback_env):
    name, data, sections, summaries = case
    for spelling in SPELLINGS:
        for options, native in [*((options, sections) for options in SECTIONS),
                                *((options, summaries) for options in SUMMARIES)]:
            command = [*options, '-i', spelling]
            reference = refer(oracle, command, data) if native else None
            result = run([coreav, 'ffprobe', *command], data, env=env)
            if native and options in SUMMARIES:
                if not same_summary(result, reference, name):
                    raise CheckFailure('native-' + name)
            elif native:
                stated, lines = errors(result)
                quiet = 'quiet' in options
                if reference.returncode or result.returncode or lines != len(stated) \
                        or stated != errors(reference)[0] or bool(stated) == (summaries or quiet) \
                        or not result.stdout or result.stdout != reference.stdout:
                    raise CheckFailure('native-' + name)
            elif result.returncode != 4 or result.stdout or b'Input #' in result.stderr:
                raise CheckFailure('refusal-' + name)
            if options == JSON and native:
                facts = json.loads(result.stdout)['format']
                expected = ('fd:', '0') if spelling == '-' else (spelling, None)
                if (facts['filename'], facts.get('size')) != expected or 'bit_rate' in facts:
                    raise CheckFailure('logical-pipe-facts')
        if not sections:
            command = [*JSON, '-i', spelling]
            reference = run([oracle.ffprobe, '-hide_banner', *command], data)
            fallback = run([coreav, 'ffprobe', *command], data, env=fallback_env)
            notice, separator, diagnostics = fallback.stderr.partition(b'\n')
            if fallback.returncode != reference.returncode or not separator \
                    or not notice.startswith(b'coreav: ran ') \
                    or name != 'tail-band' and fallback.stdout != reference.stdout \
                    or bool(diagnostics) != bool(reference.stderr) and name != 'tail-band':
                raise CheckFailure('replay-' + name)


def check_redirect(coreav, oracle, path, env):
    """A file as standard input is seekable under the name `-` only."""
    for spelling in ('-', 'pipe:0'):
        for options in (JSON, ()):
            command = [*options, '-i', spelling]
            with path.open('rb') as source:
                reference = run([oracle.ffprobe, '-hide_banner', *command], stdin=source)
            with path.open('rb') as source:
                result = run([coreav, 'ffprobe', *command], env=env, stdin=source)
            if not options and spelling == 'pipe:0':
                continue
            if options and (result.returncode or result.stdout != reference.stdout) \
                    or not options and not same_summary(result, reference, 'redirect'):
                raise CheckFailure('redirect')


def check_undecided(coreav, oracle, path, env, fallback_env):
    """A redirected file reaches the fallback from where it was, unread."""
    command = [*SECTIONS[3], '-i', '-']
    for start in (0, 100):
        with path.open('rb') as source:
            source.seek(start)
            reference = run([oracle.ffprobe, '-hide_banner', *command], stdin=source)
        with path.open('rb') as source:
            source.seek(start)
            fallback = run([coreav, 'ffprobe', *command], env=fallback_env, stdin=source)
        if (fallback.returncode, fallback.stdout) != (reference.returncode, reference.stdout) \
                or not fallback.stderr.startswith(b'coreav: ran '):
            raise CheckFailure('redirect')
    if run([coreav, 'ffprobe', *SECTIONS[3], '-i', 'pipe:0'], path.read_bytes(),
           env=env).returncode != 4:
        raise CheckFailure('redirect')
    with path.open('rb') as source:
        source.seek(100)
        if run([coreav, 'ffprobe', *JSON, '-i', '-'], env=env, stdin=source).returncode != 4:
            raise CheckFailure('redirect')


def check_live(coreav, oracle, data, env, sent, options=JSON):
    """The answer comes while the producer keeps the pipe open."""
    child = subprocess.Popen([str(coreav), 'ffprobe', *options, '-i', 'pipe:0'],
                             stdin=subprocess.PIPE, stdout=subprocess.PIPE,
                             stderr=subprocess.PIPE, env=env)

    def produce():
        try:
            child.stdin.write(data[:sent])
            child.stdin.flush()
        except BrokenPipeError:
            pass
    producer = threading.Thread(target=produce, daemon=True)
    producer.start()
    try:
        try:
            child.wait(timeout=20)
        except subprocess.TimeoutExpired:
            raise CheckFailure('live-native') from None
        reference = refer(oracle, [*options, '-i', 'pipe:0'], data)
        if child.returncode or child.stdout.read() != reference.stdout:
            raise CheckFailure('live-native')
    finally:
        if child.poll() is None:
            child.kill()
        producer.join(5)
        try:
            child.communicate()
        except (BrokenPipeError, ValueError):
            pass


def check_later(coreav, oracle, data, env, fallback_env):
    """Samples that are not in the first media box."""
    data = media_later(data)
    for options in SECTIONS:
        command = [*options, '-i', 'pipe:0']
        reference = refer(oracle, command, data)
        result = run([coreav, 'ffprobe', *command], data, env=env)
        whole = result.returncode == 0 and result.stdout == reference.stdout
        if not reference.stdout or not whole and (result.returncode != 4 or result.stdout) \
                or run([coreav, 'ffprobe', *command], data, env=fallback_env).stdout \
                != reference.stdout:
            raise CheckFailure('media-later')


def check_order(coreav, oracle, data, env, fallback_env):
    """Chunks stored backwards change what `ffprobe` reads before it answers.

    The tracks stay within the two seconds that they may be apart.
    """
    data = rearranged(data, lambda audio, chunk: (-chunk, audio))
    command = [*SECTIONS[3], '-i', 'pipe:0']
    refused = run([coreav, 'ffprobe', *command], data, env=env)
    fallback = run([coreav, 'ffprobe', *command], data, env=fallback_env)
    reference = run([oracle.ffprobe, '-hide_banner', *command], data)
    if len(data) <= 32768 or refused.returncode != 4 or refused.stdout or reference.returncode \
            or (fallback.returncode, fallback.stdout) != (0, reference.stdout):
        raise CheckFailure('stored-order')


def check_no_name(coreav, root, env):
    """The copy of the input has no name, so nothing can leave it behind."""
    child = subprocess.Popen([str(coreav), 'ffprobe', *JSON, '-i', 'pipe:0'],
                             stdin=subprocess.PIPE, stdout=subprocess.PIPE,
                             stderr=subprocess.PIPE, env=env)
    try:
        child.stdin.write(struct.pack('>I4s', 0x3fffff00, b'mdat') + bytes(4 << 20))
        child.stdin.flush()
        if child.poll() is not None or list(root.glob('coreav-encoded-stdin-*')):
            raise CheckFailure('input-cleanup')
        child.kill()
        child.communicate()
        if list(root.glob('coreav-encoded-stdin-*')):
            raise CheckFailure('input-cleanup')
    finally:
        if child.poll() is None:
            child.kill()
            child.communicate()


def nonblocking(argv, pieces, env=None):
    """Runs a command whose standard input has nothing to read at first."""
    source, sink = os.pipe()
    fcntl.fcntl(source, fcntl.F_SETFL, os.O_NONBLOCK)
    child = subprocess.Popen(list(map(str, argv)), stdin=source, stdout=subprocess.PIPE,
                             stderr=subprocess.PIPE, env=env)
    os.close(source)
    with os.fdopen(sink, 'wb', buffering=0) as pipe:
        try:
            for piece in pieces:
                time.sleep(0.5)
                pipe.write(piece)
        except BrokenPipeError:
            pass
    try:
        output, _ = child.communicate(timeout=30)
    except subprocess.TimeoutExpired:
        child.kill()
        child.communicate()
        raise CheckFailure('child-timeout') from None
    return child.returncode, output


def check_nonblocking(coreav, oracle, data, root, env):
    command = [*SECTIONS[3], '-i', 'pipe:0']
    reference = refer(oracle, command, data)
    if nonblocking([coreav, 'ffprobe', *command], (data[:1000], data[1000:]), env) \
            != (0, reference.stdout):
        raise CheckFailure('non-blocking')
    relay = hashing_relay(root / 'non-blocking')
    parts = (b'not media' * 3000,) * 3
    code, output = nonblocking([coreav, 'ffprobe', *command], parts,
                               {key: value for key, value in env.items()
                                if key != 'COREAV_STRICT_SAFE'} | {'COREAV_FALLBACK': str(relay)})
    if code or output.decode().strip() != hashlib.sha256(b''.join(parts)).hexdigest():
        raise CheckFailure('non-blocking')


def hashing_relay(relay):
    """A fallback that prints the digest of its input."""
    relay.mkdir()
    program = relay / 'ffprobe'
    program.write_text('#!/usr/bin/env python3\n'
                       'import hashlib, sys\n'
                       'print(hashlib.sha256(sys.stdin.buffer.read()).hexdigest())\n')
    program.chmod(0o700)
    return relay


def check_full_disk(coreav, data, root, env):
    """The fallback gets every byte when the copy of the input cannot grow."""
    def limit():
        signal.signal(signal.SIGXFSZ, signal.SIG_IGN)
        resource.setrlimit(resource.RLIMIT_FSIZE, (1_000_000, 1_000_000))
    relay = hashing_relay(root / 'full-disk')
    for spelling in ('pipe:0', '-'):
        result = subprocess.run([str(coreav), 'ffprobe', *JSON, '-i', spelling], input=data,
                                capture_output=True, timeout=30, preexec_fn=limit,
                                env={**env, 'COREAV_FALLBACK': str(relay)})
        if result.returncode or result.stdout.decode().strip() != hashlib.sha256(data).hexdigest():
            raise CheckFailure('full-disk')


def check_socket(coreav, oracle, data, env):
    results = []
    for argv, child_env in (([coreav, 'ffprobe'], env), ([oracle.ffprobe], None)):
        ours, theirs = socket.socketpair()
        with ours, theirs:
            child = subprocess.Popen([*map(str, argv), *JSON, '-i', '-'], stdin=theirs,
                                     stdout=subprocess.PIPE, stderr=subprocess.PIPE, env=child_env)
            theirs.close()
            ours.sendall(data)
            ours.shutdown(socket.SHUT_WR)
            results.append((child.communicate(timeout=30)[0], child.returncode))
    if results[0] != results[1] or results[0][1]:
        raise CheckFailure('socket')


def check(coreav, oracle, root):
    env = {**os.environ, 'COREAV_STRICT_SAFE': '1', 'TMPDIR': str(root)}
    fallback_env = {**env, 'COREAV_FALLBACK': str(oracle.directory)}
    fallback_env.pop('COREAV_STRICT_SAFE', None)
    args = list(JSON)
    cases = media(oracle, root)
    for case in cases:
        check_case(coreav, oracle, case, env, fallback_env)
        if list(root.glob('coreav-encoded-stdin-*')):
            raise CheckFailure('input-cleanup')
    contents = {name: data for name, data, _, _ in cases}
    check_redirect(coreav, oracle, root / 'tail-long.mp4', env)
    check_redirect(coreav, oracle, root / 'faststart.mp4', env)
    check_undecided(coreav, oracle, root / 'faststart-interlaced.mp4', env, fallback_env)
    check_socket(coreav, oracle, contents['tail-moov'], env)
    command = [*JSON, '-i', 'pipe:0']
    for name in ('faststart-subtitle.mp4', 'faststart-prores.mov'):
        data = (root / name).read_bytes()
        result = run([coreav, 'ffprobe', *command], data, env=env)
        if result.returncode or result.stdout != refer(oracle, command, data).stdout:
            raise CheckFailure('native-document')
    check_live(coreav, oracle, contents['tail-long'], env, None)
    long = contents['faststart-long']
    check_live(coreav, oracle, long, env, media_at(long) + 200_000)
    for options in SECTIONS[3:6]:
        check_live(coreav, oracle, contents['faststart'], env, None, options)
        check_live(coreav, oracle, contents['faststart-large'], env, None, options)
    check_order(coreav, oracle, (root / 'faststart-mixed.mp4').read_bytes(), env, fallback_env)
    check_later(coreav, oracle, contents['faststart'], env, fallback_env)
    check_no_name(coreav, root, env)
    check_nonblocking(coreav, oracle, contents['faststart-large'], root, env)
    for options in (
        [*args, '-show_packets', '-i', 'pipe:0'],
        [*args, '-show_frames', '-i', '-'],
        [*args, '-count_frames', '-i', 'pipe:0'],
        [*args, '-read_intervals', '%+#1', '-i', 'pipe:0'],
        [*args, '-i', 'pipe:1'],
        ['-v', 'debug', *args[2:], '-i', 'pipe:0'],
    ):
        child = subprocess.Popen([str(coreav), 'ffprobe', *options], stdin=subprocess.PIPE,
                                 stdout=subprocess.PIPE, stderr=subprocess.PIPE, env=env)
        try:
            try:
                child.wait(timeout=5)
            except subprocess.TimeoutExpired:
                raise CheckFailure('shape-before-stdin') from None
            output, diagnostics = child.communicate()
        finally:
            if child.poll() is None:
                child.kill()
                child.communicate()
        if child.returncode != 4 or output or b'Input #' in diagnostics:
            raise CheckFailure('shape-before-stdin')
    bad_temp = root / 'not-a-directory'
    bad_temp.write_bytes(b'preserve')
    failed = run([coreav, 'ffprobe', *args, '-i', 'pipe:0'], contents['faststart'],
                 env={**env, 'TMPDIR': str(bad_temp)})
    if failed.returncode == 0 or failed.stdout or bad_temp.read_bytes() != b'preserve':
        raise CheckFailure('temporary-file-failure')
    source = os.open(root, os.O_RDONLY | os.O_DIRECTORY)
    try:
        failed = subprocess.run([str(coreav), 'ffprobe', *args, '-i', 'pipe:0'], stdin=source,
                                capture_output=True, timeout=30, env=env)
    finally:
        os.close(source)
    if failed.returncode != 3 or failed.stdout \
            or not failed.stderr.startswith(b'coreav ffprobe: could not acquire encoded stdin:') \
            or list(root.glob('coreav-encoded-stdin-*')):
        raise CheckFailure('input-read-failure')
    source = os.open(root / 'faststart.mp4', os.O_WRONLY)
    try:
        failed = run([coreav, 'ffprobe', *args, '-i', '-'], env=fallback_env, stdin=source)
    finally:
        os.close(source)
    if (failed.returncode, failed.stdout, failed.stderr) != (
            3, b'', b'coreav ffprobe: could not read standard input\n'):
        raise CheckFailure('input-read-failure')
    for name, forced in (('faststart.mp4', 'mov,mp4,m4a,3gp,3g2,mj2'),
                         ('matroska.mkv', 'matroska,webm'), ('transport.ts', 'mpegts')):
        for options in ((), ('-f', forced)):
            command = ['-v', 'error', '-of', 'json', '-show_format', *options, '-i', root / name]
            reference = run([oracle.ffprobe, '-hide_banner', *command])
            result = run([coreav, 'ffprobe', *command], env=env)
            if reference.returncode or reference.stderr or result.returncode or result.stderr \
                    or result.stdout != reference.stdout:
                raise CheckFailure('local-file-regression')
    local = root / 'faststart.mp4'
    reference = run([oracle.ffprobe, '-hide_banner', *args, '-i', local])
    result = run([coreav, 'ffprobe', *args, '-i', local], env=env)
    if reference.returncode or reference.stderr or result.returncode or result.stderr \
            or result.stdout != reference.stdout:
        raise CheckFailure('local-file-regression')
    check_full_disk(coreav, contents['tail-long'], root, fallback_env)
    relay = root / 'live-fallback'
    relay.mkdir()
    executable = relay / 'ffprobe'
    executable.write_text('#!/usr/bin/env python3\n'
                          'import hashlib, json, sys\n'
                          'print("READY", flush=True)\n'
                          'data = sys.stdin.buffer.read()\n'
                          'print(json.dumps([sys.argv[1:], len(data), hashlib.sha256(data).hexdigest()]), flush=True)\n'
                          'sys.exit(37)\n')
    executable.chmod(0o700)
    for data in (b'not media', b'\x00\x00\x00\x08ftyp\x00\x00\x00\x08moov'
                 + b'\x80\x00\x00\x00mdat' + bytes(1_048_576 - 24)):
        child = subprocess.Popen([str(coreav), 'ffprobe', *args, '-i', 'pipe:0'],
                                 stdin=subprocess.PIPE, stdout=subprocess.PIPE,
                                 stderr=subprocess.PIPE,
                                 env={**fallback_env, 'COREAV_FALLBACK': str(relay)})
        try:
            child.stdin.write(data)
            child.stdin.flush()
            with selectors.DefaultSelector() as ready:
                ready.register(child.stdout, selectors.EVENT_READ)
                if not ready.select(5) or child.stdout.readline() != b'READY\n':
                    raise CheckFailure('live-fallback-start')
            tail = b'live remainder\x00\xff'
            output, diagnostics = child.communicate(tail, timeout=5)
            if child.returncode != 37 or json.loads(output) != [
                    ['-hide_banner', *args, '-i', 'pipe:0'], len(data + tail),
                    hashlib.sha256(data + tail).hexdigest()] \
                    or not diagnostics.startswith(b'coreav: ran '):
                raise CheckFailure('live-fallback-replay')
        finally:
            if child.poll() is None:
                child.kill()
                child.communicate()
    executable.write_text('#!/usr/bin/env python3\n'
                          'import sys\n'
                          'sys.exit(29)\n')
    child = subprocess.Popen([str(coreav), 'ffprobe', *args, '-i', 'pipe:0'],
                             stdin=subprocess.PIPE, stdout=subprocess.PIPE,
                             stderr=subprocess.PIPE,
                             env={**fallback_env, 'COREAV_FALLBACK': str(relay)})
    try:
        child.stdin.write(b'not media')
        child.stdin.flush()
        child.wait(timeout=5)
        if child.returncode != 29 or child.stdout.read():
            raise CheckFailure('live-fallback-early-exit')
    finally:
        if child.poll() is None:
            child.kill()
        child.communicate()
    if list(root.glob('coreav-encoded-stdin-*')):
        raise CheckFailure('input-cleanup')
    print('PASS generated media on standard input and complete replay')


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('--coreav', type=Path, required=True)
    parser.add_argument('--oracle-dir', type=Path, required=True)
    parser.add_argument('--directory', type=Path, required=True)
    args = parser.parse_args()
    try:
        oracle = Oracle(args.oracle_dir)
        args.directory.mkdir(parents=True, exist_ok=True)
        with tempfile.TemporaryDirectory(prefix='ffprobe-stdin-', dir=args.directory) as owned:
            check(args.coreav.resolve(), oracle, Path(owned))
    except CheckFailure as error:
        known = {'fixture-generation', 'fixture-buffer-contrast', 'logical-pipe-facts',
                 'input-cleanup', 'shape-before-stdin', 'temporary-file-failure', 'local-file-regression',
                 'input-read-failure', 'child-timeout', 'child-spawn',
                 'live-fallback-start', 'live-fallback-replay', 'live-fallback-early-exit',
                 'live-native', 'redirect', 'socket', 'full-disk',
                 'stored-order', 'media-later', 'native-document', 'non-blocking', 'reference-unstable'}
        known.update(category + '-' + name for category in ('native', 'refusal', 'replay')
                     for name in ('faststart', 'faststart-large', 'faststart-long',
                                  'faststart-trailing', 'tail-moov', 'tail-registered', 'tail-long',
                                  'tail-far', 'tail-audio', 'tail-cadence', 'tail-colour', 'tail-band', 'tail-ac3',
                                  'tail-interlaced', 'tail-timecode', 'tail-colr',
                                  'tail-implicit', 'audio-last', 'audio-late', 'audio-far', 'fragmented',
                                  'matroska', 'transport', 'empty', 'truncated', 'truncated-long', 'truncated-first',
                                  'truncated-prores',
                                  'truncated-tail', 'malformed-movie'))
        label = str(error)
        print('FAIL ' + (label if label in known else 'structured-stdin-check'), file=sys.stderr)
        return 1
    except OracleFailure:
        print('FAIL oracle-qualification', file=sys.stderr)
        return 1
    except (OSError, ValueError, subprocess.SubprocessError):
        print('FAIL structured-stdin-check', file=sys.stderr)
        return 1
    return 0


if __name__ == '__main__':
    sys.exit(main())
