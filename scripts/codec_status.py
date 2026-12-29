#!/usr/bin/env python3
"""Weekly codec status: reference speed against the pinned FFmpeg, the
latest correctness runs, and one codec-status JSON document
(.github/workflows/codec-status.yml).

    codec_status.py select --out FILES.json [--manifests DIR]
        Candidate inputs per class, from corpus v1 development files (never
        held out) whose codec the public evidence files already record, in
        the order sha256("coreav-codec-status:" + sha256). Names files by
        hash: keep it private.
    codec_status.py measure --files FILES.json --coreav BIN --oracle DIR --work DIR --out TIMING.json
        Probes the fetched files, takes the first eligible inputs of each
        row and times CoreAV and FFmpeg on the same host, paired: one
        warm-up each, then ROUNDS rounds in alternating order. Ratio =
        median CoreAV wall time / median FFmpeg wall time per input; a row
        reports the median over its inputs. Writes neutral labels only.
    codec_status.py runs --repo OWNER/NAME --out RUNS.json
        The newest completed main run of each correctness workflow
        (GITHUB_TOKEN).
    codec_status.py assemble --main-sha SHA --run-id ID --out STATUS.json
                             [--timing FILE] [--x264 RESULTS] [--runs FILE]
        One codec-status document: rows keyed by id, history entries.
    codec_status.py table STATUS
        The document's rows as a Markdown table (the run's step summary).
    codec_status.py merge DASHBOARD STATUS --out FILE
        Applies a codec-status document to a dashboard with the same row
        ids: replaces measured speed and compression, sets each row's latest
        correctness run, keeps the dashboard's history and appends the new
        entries. A row this run measures weekly but brought no result for
        keeps its older figures, marked stale with the reason.

Reference numbers only: nothing here judges a bar. Python 3.11 standard
library.
"""
import argparse
from datetime import datetime, timezone
import hashlib
import json
import os
from pathlib import Path
import platform
import re
import signal
import statistics
import subprocess
import sys
import threading
import time
import urllib.request

ROOT = Path(__file__).resolve().parents[1]
sys.path.insert(0, str(ROOT / 'scripts'))
from oracle_audio import INPUT_ARGS as AUDIO_DECODE_INPUT  # noqa: E402

SCHEMA = 'coreav.codec-status/1'
VIDEO_CLASSES = ROOT / 'docs/spikes/thumbnail-bench/evidence/oracle.jsonl'
AUDIO_CLASSES = {c: ROOT / f'docs/spikes/audio-decode-bench/evidence/{c}-inputs.json' for c in ('flac', 'mp3', 'opus')}
ORDER = b'coreav-codec-status:'
CANDIDATES = {'h264': 24, 'av1': 8, 'vp9': 8, 'vp8': 8, 'flac': 8, 'mp3': 8, 'opus': 8}
MANIFESTS = ('v1', 'v1-fmp4-large', 'v1-ts-audio')
SIZE_CAP = {'video': 48 << 20, 'audio': 128 << 20}
VIDEO = ('h264', 'av1', 'vp9', 'vp8')
INPUTS = 4
ROUNDS = 5
FRAMES = 120
AUDIO_SECONDS = 600
FFV1_SECONDS = 30
FFV1_PIXELS = 1920 * 1080
DERIVED_SECONDS = 60
PCM_SECONDS = 60
BUDGET_SECONDS = 50 * 60
CALL_TIMEOUT = 300
OUTPUT_SLACK = 0.01
STARTUP_CALLS = 7
NEAR_STARTUP = 10


class Row:
    def __init__(self, id, codec, direction, source, kind, arms, describe):
        self.id, self.codec, self.direction, self.source, self.kind = id, codec, direction, source, kind
        self.arms, self.describe = arms, describe


VIDEO_ARMS = ('1', 'default')
ROWS = [
    Row('h264-decode-native', 'H.264', 'decode', 'h264', 'video', VIDEO_ARMS, f'first {FRAMES} frames to raw video'),
    Row('av1-decode-dav1d', 'AV1', 'decode', 'av1', 'video', VIDEO_ARMS, f'first {FRAMES} frames to raw video'),
    Row('vp9-decode-libvpx', 'VP9', 'decode', 'vp9', 'video', VIDEO_ARMS, f'first {FRAMES} frames to raw video'),
    Row('vp8-decode-libvpx', 'VP8', 'decode', 'vp8', 'video', VIDEO_ARMS, f'first {FRAMES} frames to raw video'),
    Row('aac-decode-native', 'AAC', 'decode', 'h264', 'aac', VIDEO_ARMS, 'AAC-LC track to 16-bit WAV'),
    Row('mp3-decode-native', 'MP3', 'decode', 'mp3', 'audio', VIDEO_ARMS, 'whole track to 16-bit WAV'),
    Row('opus-decode-native', 'Opus', 'decode', 'opus', 'audio', VIDEO_ARMS, 'whole track to 16-bit WAV'),
    Row('flac-decode-native', 'FLAC', 'decode', 'flac', 'audio', VIDEO_ARMS, 'whole track to 16-bit WAV'),
    Row('pcm-decode-native', 'PCM', 'decode', 'flac', 'pcm', ('default',),
        f'16-bit WAV (first {PCM_SECONDS} s of a FLAC track) to raw s16le'),
    Row('flac-encode-native', 'FLAC', 'encode', 'flac', 'flac-encode', ('default',),
        'FLAC track re-encoded to .flac, decode included'),
    Row('ffv1-encode-native', 'FFV1', 'encode', 'h264', 'ffv1', ('default',),
        f'H.264 video up to {FFV1_SECONDS} s and 1080p to FFV1 in Matroska, decode included'),
]
AUDIO_CODECS = {'mp3': 'mp3', 'opus': 'opus', 'flac': 'flac'}
CORRECTNESS = {
    'ci-full.yml': ['h264-decode-native'],
    'h264-encoder.yml': ['h264-encode-native'],
    'hevc-conformance.yml': ['hevc-decode-native'],
    'svt-av1-native.yml': ['av1-encode-svt'],
    'vp9-corpus.yml': ['vp9-decode-libvpx'],
    'vp9-conformance.yml': ['vp9-decode-native'],
    'audio-conformance.yml': ['aac-decode-native', 'mp3-decode-native', 'opus-decode-native',
                              'flac-decode-native', 'pcm-decode-native', 'flac-encode-native'],
    'png-bmp-yuv.yml': ['images-encode-native'],
}


def rank(sha):
    return hashlib.sha256(ORDER + sha.encode()).hexdigest()


def classified():
    """(class, sha256) of every development file the public evidence names."""
    out = []
    for line in VIDEO_CLASSES.read_text(encoding='utf-8').splitlines():
        entry = json.loads(line)
        if entry.get('status') == 'ok' and entry.get('holdout') is False and entry.get('class') in CANDIDATES:
            out.append((entry['class'], entry['sha256']))
    for cls, path in AUDIO_CLASSES.items():
        for entry in json.loads(path.read_text(encoding='utf-8'))['inputs']:
            if entry.get('set') == 'corpus' and entry.get('holdout') is False and entry.get('status') == 'ok':
                out.append((cls, entry['sha256']))
    return out


def choose(pairs, manifests):
    """The candidate files: per class, the first CANDIDATES[class] in rank
    order whose entry in one of the manifests (name -> entries) is a real
    file that is not held out and is within the class's SIZE_CAP."""
    entries = {}
    for name, files in manifests.items():
        for e in files:
            if e.get('set') == 'real' and not e.get('holdout') and e['sha256'] not in entries:
                key = e['key'] if e['key'].startswith('corpus/') else f"corpus/{name}/{e['key']}"
                entries[e['sha256']] = dict(e, key=key)
    picked = []
    for cls in CANDIDATES:
        shas = sorted({sha for c, sha in pairs if c == cls}, key=rank)
        taken = 0
        for sha in shas:
            e = entries.get(sha)
            if e is None or e['size'] > SIZE_CAP['video' if cls in VIDEO else 'audio']:
                continue
            picked.append({'family': cls, 'sha256': sha, 'ext': e['ext'], 'size': e['size'], 'key': e['key']})
            taken += 1
            if taken == CANDIDATES[cls]:
                break
    return picked


def select(args):
    sys.path.insert(0, str(ROOT / 'tools/compat-corpus'))
    import round_files
    picked = choose(classified(), {name: round_files.manifest(name, args.manifests) for name in MANIFESTS})
    Path(args.out).write_text(json.dumps(picked, indent=1) + '\n', encoding='utf-8')
    counts = {}
    for e in picked:
        counts[e['family']] = counts.get(e['family'], 0) + 1
    print('candidates per class:', json.dumps(counts, sort_keys=True))


def probe(ffprobe, path):
    allowed = left(120)
    if allowed <= 0:
        return None
    try:
        done = subprocess.run([str(ffprobe), '-v', 'error', '-show_streams', '-show_format', '-of', 'json', str(path)],
                              capture_output=True, text=True, timeout=allowed, check=False)
        data = json.loads(done.stdout) if done.returncode == 0 else None
    except (subprocess.TimeoutExpired, ValueError):
        return None
    if not isinstance(data, dict):
        return None
    streams = data.get('streams', [])
    video = next((s for s in streams if s.get('codec_type') == 'video'
                  and not s.get('disposition', {}).get('attached_pic')), None)
    audio = next((s for s in streams if s.get('codec_type') == 'audio'), None)
    try:
        duration = float(data.get('format', {}).get('duration'))
    except (TypeError, ValueError):
        duration = None
    return {'video': video, 'audio': audio, 'duration': duration,
            'streams': len(streams)}


def eligible(row, facts):
    v, a, d = facts['video'], facts['audio'], facts['duration']
    if row.kind == 'video':
        return v is not None and v.get('codec_name') == row.source
    if row.kind == 'aac':
        return a is not None and a.get('codec_name') == 'aac' and a.get('profile') == 'LC'
    if row.kind in ('audio', 'pcm', 'flac-encode'):
        if a is None or a.get('codec_name') != AUDIO_CODECS[row.source] or d is None:
            return False
        if row.kind == 'flac-encode':
            return int(a.get('channels', 0)) <= 2 and d <= AUDIO_SECONDS
        if row.kind == 'pcm':
            return int(a.get('channels', 0)) <= 2
        return d <= AUDIO_SECONDS
    if row.kind == 'ffv1':
        return (v is not None and v.get('codec_name') == 'h264' and d is not None and d <= FFV1_SECONDS
                and v.get('pix_fmt') in ('yuv420p', 'yuv422p', 'yuv444p')
                and v.get('field_order', 'progressive') == 'progressive'
                and int(v.get('width', 0)) * int(v.get('height', 0)) <= FFV1_PIXELS)
    raise ValueError(row.kind)


def native(ffmpeg_command):
    """The FFmpeg command's arguments without the oracle's audio decoder
    input options, which only FFmpeg reads."""
    args, n = list(ffmpeg_command), len(AUDIO_DECODE_INPUT)
    at = next(i for i in range(len(args)) if tuple(args[i:i + n]) == AUDIO_DECODE_INPUT)
    return args[:at] + args[at + n:]


def commands(row, arm, coreav, ffmpeg, path, out):
    """(CoreAV command, FFmpeg command, output file or None) of one call:
    the same arguments for both programs, except the oracle's audio decoder
    input options and, for audio decoding, CoreAV's own decode command."""
    quiet = ['-hide_banner', '-nostdin', '-loglevel', 'error']
    one = ['-threads', '1'] if arm == '1' else []
    target = None
    if row.kind == 'video':
        ref = [str(ffmpeg), *quiet, *one, *AUDIO_DECODE_INPUT, '-i', str(path), '-map', '0:v:0', '-an', '-sn', '-dn',
               '-frames:v', str(FRAMES), *one, '-f', 'rawvideo', '-']
    elif row.kind in ('audio', 'aac'):
        threads = ['--threads', '1'] if arm == '1' else []
        ref = [str(ffmpeg), *quiet, *one, *AUDIO_DECODE_INPUT, '-i', str(path), '-map', '0:a:0', '-vn', '-sn', '-dn',
               '-f', 'wav', '-']
        return [str(coreav), 'decode-audio', *threads, str(path), '-'], ref, None
    elif row.kind == 'pcm':
        ref = [str(ffmpeg), *quiet, *AUDIO_DECODE_INPUT, '-i', str(path), '-f', 's16le', '-']
    elif row.kind == 'flac-encode':
        target = out / 'out.flac'
        ref = [str(ffmpeg), *quiet, *AUDIO_DECODE_INPUT, '-i', str(path), '-map', '0:a:0', '-vn', '-sn', '-dn',
               '-c:a', 'flac', str(target)]
    elif row.kind == 'ffv1':
        target = out / 'out.mkv'
        ref = [str(ffmpeg), *quiet, *AUDIO_DECODE_INPUT, '-i', str(path), '-map', '0:v:0', '-an', '-sn', '-dn',
               '-c:v', 'ffv1', str(target)]
    else:
        raise ValueError(row.kind)
    return [str(coreav), 'ffmpeg', *native(ref[1:])], ref, target


REASONS = (
    ('edit list', re.compile(r'edit list')),
    ('source metadata or dispositions', re.compile(r'metadata or dispositions')),
    ('partial frame trim', re.compile(r'trims a partial frame')),
    ('chroma sample location', re.compile(r'chroma sample location')),
    ('colour declaration', re.compile(r'colou?r')),
    ('scan structure', re.compile(r'interlaced|scan')),
    ('pixel format', re.compile(r'pixel format|pix_fmt')),
    ('truncated structure', re.compile(r'truncated')),
    ('codec', re.compile(r'codec')),
)


def reason(stderr):
    """One of the fixed REASONS labels for CoreAV's message, or 'other':
    never the message's own text, which can name the input."""
    text = stderr.decode('utf-8', 'replace').lower()
    return next((label for label, pattern in REASONS if pattern.search(text)), 'other')


_deadline = None


def left(cap):
    """Seconds a child may run: cap, or less when the run's budget ends sooner."""
    return cap if _deadline is None else min(cap, _deadline - time.monotonic())


def drain(stream, sink, keep):
    for chunk in iter(lambda: stream.read(1 << 20), b''):
        sink[0] += len(chunk)
        if len(sink[1]) < keep:
            sink[1] += chunk[:keep - len(sink[1])]


def call(command, target, env, diagnose=False, count=False):
    """(wall seconds, error, standard output bytes or None) of one call.
    The wall time ends when a blocking wait4 returns, so it is not rounded
    up to a polling interval. The call runs in a session of its own, and a
    watchdog kills that whole process group after CALL_TIMEOUT or when the
    run's budget ends, until its output is drained; whatever the group left
    running is killed once the call is collected."""
    if target is not None and target.exists():
        target.unlink()
    allowed = left(CALL_TIMEOUT)
    if allowed <= 0:
        return None, 'time budget', None
    killed = threading.Event()
    start = time.perf_counter()
    proc = subprocess.Popen(command, stdin=subprocess.DEVNULL,
                            stdout=subprocess.PIPE if count else subprocess.DEVNULL,
                            stderr=subprocess.PIPE if diagnose else subprocess.DEVNULL, env=env, start_new_session=True)

    def stop():
        killed.set()
        try:
            os.killpg(proc.pid, signal.SIGKILL)
        except ProcessLookupError:
            pass
    watchdog = threading.Timer(allowed, stop)
    watchdog.start()
    out, err = [0, bytearray()], [0, bytearray()]
    readers = [threading.Thread(target=drain, args=args) for args, wanted in
               (((proc.stdout, out, 0), count), ((proc.stderr, err, 4096), diagnose)) if wanted]
    for reader in readers:
        reader.start()
    try:
        _, status, _ = os.wait4(proc.pid, 0)
        wall = time.perf_counter() - start
        proc.returncode = os.waitstatus_to_exitcode(status)
        for reader in readers:
            reader.join()
    finally:
        watchdog.cancel()
        try:
            os.killpg(proc.pid, signal.SIGKILL)
        except ProcessLookupError:
            pass
    for stream in (proc.stdout, proc.stderr):
        if stream:
            stream.close()
    if killed.is_set():
        return None, 'time budget' if allowed < CALL_TIMEOUT else 'timeout', None
    if proc.returncode != 0:
        error = 'refused' if proc.returncode == 4 else f'exit {proc.returncode}'
        if diagnose:
            error += f' ({reason(bytes(err[1]))})'
        return None, error, None
    if target is not None and not (target.exists() and target.stat().st_size > 0):
        return None, 'no output', None
    return wall, None, out[0] if count else None


def time_pair(core, ref, target, env, rounds=ROUNDS):
    """Median CoreAV and FFmpeg wall seconds, or the failure of either. The
    warm-up of a call that writes to standard output counts its bytes, and
    the pair is refused unless both wrote output within OUTPUT_SLACK of each
    other (WAV headers differ by a few bytes)."""
    sizes = {}
    for command, who in ((core, 'coreav'), (ref, 'ffmpeg')):
        _, error, sizes[who] = call(command, target, env, diagnose=who == 'coreav', count=target is None)
        if error:
            return None, error if error == 'time budget' else f'{who} {error}'
    if target is None:
        if not sizes['coreav'] or not sizes['ffmpeg']:
            return None, 'no output'
        if abs(sizes['coreav'] - sizes['ffmpeg']) > OUTPUT_SLACK * sizes['ffmpeg']:
            return None, 'output size differs'
    walls = {'coreav': [], 'ffmpeg': []}
    for i in range(rounds):
        order = ((core, 'coreav'), (ref, 'ffmpeg')) if i % 2 == 0 else ((ref, 'ffmpeg'), (core, 'coreav'))
        for command, who in order:
            wall, error, _ = call(command, target, env)
            if error:
                return None, error if error == 'time budget' else f'{who} {error}'
            walls[who].append(wall)
    return {k: statistics.median(v) for k, v in walls.items()}, None


def startup(coreav, ffmpeg, env, calls=STARTUP_CALLS):
    """Median seconds of each program's version command: the floor below
    which a call measures process start-up rather than codec work."""
    floors = {}
    for who, command in (('coreav', [str(coreav), '--version']),
                         ('ffmpeg', [str(ffmpeg), '-hide_banner', '-loglevel', 'error', '-version'])):
        walls = [call(command, None, env)[0] for _ in range(calls)]
        floors[who] = round(statistics.median(walls), 5) if all(w is not None for w in walls) else None
    return floors


def derive_flac(ffmpeg, path, dest, env):
    done = subprocess.run([str(ffmpeg), '-hide_banner', '-nostdin', '-loglevel', 'error', '-y', *AUDIO_DECODE_INPUT,
                           '-i', str(path), '-map', '0:a:0', '-vn', '-sn', '-dn', '-t', str(DERIVED_SECONDS),
                           '-c:a', 'flac', '-sample_fmt', 's16', '-map_metadata', '-1', str(dest)],
                          env=env, stdin=subprocess.DEVNULL, capture_output=True, timeout=left(300), check=False)
    return done.returncode == 0 and dest.exists()


def unless_timeout(run):
    if left(300) <= 0:
        return False
    try:
        return run()
    except subprocess.TimeoutExpired:
        return False


def add_derived_flac(files, facts, ffmpeg, ffprobe, work, env):
    """FLAC inputs encoded by the pinned FFmpeg from the first DERIVED_SECONDS
    of AAC-LC tracks, when the corpus has fewer than INPUTS eligible FLAC
    files: the audio decode spike's derived inputs, made the same way each
    run."""
    flac_row = next(r for r in ROWS if r.id == 'flac-decode-native')
    aac_row = next(r for r in ROWS if r.id == 'aac-decode-native')
    have = sum(e['family'] == 'flac' and facts.get(e['sha256']) and eligible(flac_row, facts[e['sha256']])
               for e in files)
    made = []
    for e in files:
        if have + len(made) >= INPUTS:
            break
        if e['family'] != 'h264' or not facts.get(e['sha256']) or not eligible(aac_row, facts[e['sha256']]):
            continue
        dest = work / f'derived-{len(made) + 1}.mkv'
        if not unless_timeout(lambda: derive_flac(ffmpeg, Path(e['path']), dest, env)):
            continue
        identity = hashlib.sha256(b'derived:' + e['sha256'].encode()).hexdigest()
        facts[identity] = probe(ffprobe, dest)
        made.append({'family': 'flac', 'sha256': identity, 'path': str(dest), 'derived': True})
    return files + made


def derive_wav(ffmpeg, path, dest, env):
    done = subprocess.run([str(ffmpeg), '-hide_banner', '-nostdin', '-loglevel', 'error', '-y', *AUDIO_DECODE_INPUT,
                           '-i', str(path),
                           '-map', '0:a:0', '-vn', '-t', str(PCM_SECONDS), '-c:a', 'pcm_s16le', '-map_metadata', '-1',
                           str(dest)], env=env, stdin=subprocess.DEVNULL, capture_output=True, timeout=left(300), check=False)
    return done.returncode == 0 and dest.exists()


def host():
    cpu = None
    try:
        for line in Path('/proc/cpuinfo').read_text().splitlines():
            if line.startswith('model name'):
                cpu = line.split(':', 1)[1].strip()
                break
    except OSError:
        cpu = platform.processor() or None
    return {'cpu': cpu, 'logical_cpus': os.cpu_count(), 'system': platform.platform()}


def summarize_row(row, measured, skipped, floors):
    """Medians over inputs. near_startup: the median FFmpeg call takes less
    than NEAR_STARTUP times FFmpeg's start-up floor, so start-up is a large
    part of the ratio."""
    arms = {}
    for arm in row.arms:
        cells = [m['arms'][arm] for m in measured if arm in m['arms']]
        if cells:
            ratios = [c['ratio'] for c in cells]
            ffmpeg_s = statistics.median(c['ffmpeg_s'] for c in cells)
            arms[arm] = {'ratio': round(statistics.median(ratios), 4), 'range': [round(min(ratios), 4), round(max(ratios), 4)],
                         'inputs': len(ratios), 'faster': sum(r < 1 for r in ratios),
                         'coreav_s': round(statistics.median(c['coreav_s'] for c in cells), 5),
                         'ffmpeg_s': round(ffmpeg_s, 5),
                         'near_startup': floors.get('ffmpeg') is None or ffmpeg_s < NEAR_STARTUP * floors['ffmpeg']}
    return {'id': row.id, 'codec': row.codec, 'direction': row.direction, 'work': row.describe,
            'arms': arms, 'inputs': measured, 'skipped': skipped}


def measure(args):
    global _deadline
    try:
        _deadline = time.monotonic() + args.budget
        timed(args)
    finally:
        _deadline = None


def timed(args):
    files = json.loads(Path(args.files).read_text(encoding='utf-8'))
    oracle = Path(args.oracle)
    ffmpeg, ffprobe = oracle / 'ffmpeg', oracle / 'ffprobe'
    work = Path(args.work)
    work.mkdir(parents=True, exist_ok=True)
    empty = work / 'no-fallback'
    empty.mkdir(exist_ok=True)
    env = {k: v for k, v in os.environ.items() if not k.startswith(('R2_', 'GITHUB_TOKEN', 'ACTIONS_'))}
    env['COREAV_FALLBACK'] = str(empty)
    floors = startup(args.coreav, ffmpeg, env)
    facts = {}
    for e in files:
        facts[e['sha256']] = probe(ffprobe, Path(e['path']))
    files = add_derived_flac(files, facts, ffmpeg, ffprobe, work, env)
    rows = []
    for row in ROWS:
        measured, skipped = [], {}
        pool = [e for e in files if e['family'] == row.source and facts.get(e['sha256'])
                and eligible(row, facts[e['sha256']])]
        for e in pool:
            if len(measured) == INPUTS:
                break
            if left(1) <= 0:
                skipped['time budget'] = skipped.get('time budget', 0) + 1
                break
            path = Path(e['path'])
            if row.kind == 'pcm':
                wav = work / f'pcm-{len(measured)}.wav'
                if not unless_timeout(lambda: derive_wav(ffmpeg, path, wav, env)):
                    skipped['derivation failed'] = skipped.get('derivation failed', 0) + 1
                    continue
                path = wav
            f = facts[e['sha256']]
            label = f'{row.source}-{len(measured) + 1}'
            entry = {'label': label, 'arms': {}}
            if e.get('derived'):
                entry['derived'] = f'FLAC encoded by the pinned FFmpeg from {DERIVED_SECONDS} s of an AAC-LC track'

            stream = f['video'] if row.kind in ('video', 'ffv1') else f['audio']
            if row.kind in ('video', 'ffv1'):
                entry['picture'] = f"{stream.get('width')}x{stream.get('height')}"
            else:
                entry['audio'] = f"{stream.get('sample_rate')} Hz, {stream.get('channels')} ch"
            if f['duration'] is not None:
                entry['seconds'] = round(f['duration'], 2)
            failure = None
            for arm in row.arms:
                core, ref, target = commands(row, arm, args.coreav, ffmpeg, path, work)
                medians, failure = time_pair(core, ref, target, env)
                if failure:
                    break
                entry['arms'][arm] = {'coreav_s': round(medians['coreav'], 5), 'ffmpeg_s': round(medians['ffmpeg'], 5),
                                      'ratio': round(medians['coreav'] / medians['ffmpeg'], 4)}
            if row.kind == 'pcm':
                path.unlink(missing_ok=True)
            if failure:
                skipped[failure] = skipped.get(failure, 0) + 1
                if failure == 'time budget':
                    break
                continue
            measured.append(entry)
        rows.append(summarize_row(row, measured, skipped, floors))
        print(row.id, json.dumps(rows[-1]['arms']), json.dumps(skipped), flush=True)
    version = subprocess.run([str(ffmpeg), '-version'], capture_output=True, text=True, timeout=60,
                             check=True).stdout.splitlines()[0]
    out = {'schema': 'coreav.codec-timing/1', 'measured_utc': now(), 'host': host(), 'ffmpeg': version,
           'rounds': ROUNDS, 'startup_s': floors, 'rows': rows}
    Path(args.out).write_text(json.dumps(out, indent=1) + '\n', encoding='utf-8')


def now():
    return datetime.now(timezone.utc).strftime('%Y-%m-%dT%H:%M:%SZ')


def api(path):
    request = urllib.request.Request(f'https://api.github.com{path}', headers={
        'Accept': 'application/vnd.github+json', 'Authorization': f"Bearer {os.environ['GITHUB_TOKEN']}",
        'X-GitHub-Api-Version': '2022-11-28'})
    with urllib.request.urlopen(request, timeout=60) as response:
        return json.load(response)


def latest_run(fetch, repo, workflow):
    """The newest completed main run of a workflow, scheduled first, then push."""
    for event in ('schedule', 'push'):
        runs = fetch(f'/repos/{repo}/actions/workflows/{workflow}/runs'
                     f'?branch=main&event={event}&status=completed&per_page=1').get('workflow_runs', [])
        if runs:
            run = runs[0]
            return {'workflow': workflow, 'event': event, 'conclusion': run['conclusion'], 'run_id': run['id'],
                    'head_sha': run['head_sha'], 'date': run['created_at']}
    return None


def runs(args):
    found = {workflow: latest_run(api, args.repo, workflow) for workflow in CORRECTNESS}
    Path(args.out).write_text(json.dumps(found, indent=1) + '\n', encoding='utf-8')
    for workflow, run in found.items():
        print(workflow, run and f"{run['conclusion']} {run['run_id']} {run['head_sha'][:8]}")


# What a speed ratio against x264 times. History entries without it also
# timed the native driver writing its reconstruction.
X264_TIMED = 'whole call: read the input, encode, write the stream'
# How both encoders choose their quantizers. History entries without it had
# the native encoder at a fixed QP and x264 at CRF.
X264_RATE = 'CRF on both sides'
FIXED_RATE = 'fixed QP on both sides'
MIXED_RATE = 'native at a fixed QP, x264 at a CRF'
X264_ROW = 'h264-encode-native'


def x264_row(results, source, commit):
    import h264_x264_reference as reference
    s = reference.summarize(results)
    speed1, speed_default = s['speed']['x264-medium@1'], s['speed']['x264-medium@default']
    measured, fixed = results.get('measured_utc') or now(), s['fixed_qp']

    def mean(key, side=s):
        row = side['bd_rate'].get(key, {}).get('mean', {})
        return {p: None if row.get(p) is None else round(row[p], 2) for p in ('y', 'u', 'v', 'weighted')}
    speed = {'ratio': round(speed1['wall'], 3), 'threads': 1, 'timed': X264_TIMED, 'rate': X264_RATE,
             'inputs': 'A-E reference sequences, CRF 22 and 28, 60 pictures each',
             'ffmpeg': 'x264 core 165 --preset medium (the libx264 encoder FFmpeg uses)',
             'measured_utc': measured, 'source': source, 'stale': False,
             'ratio_default_threads': round(speed_default['wall'], 3),
             'ratio_instructions': round(s['instructions']['x264-medium'], 3) if 'x264-medium' in s['instructions'] else None,
             'ratio_vs_medium_psnr_1t': round(s['speed']['x264-medium-psnr@1']['wall'], 3) if 'x264-medium-psnr@1' in s['speed'] else None,
             'fixed_qp': {name: {'ratio': round(fixed['speed'][anchor]['wall'], 3), 'rate': rate}
                          for name, anchor, rate in (('vs_medium_1t', 'x264-medium@1', MIXED_RATE),
                                                     ('vs_matched_1t', 'x264-matched@1', FIXED_RATE))
                          if anchor in fixed['speed']},
             'host': s['host'].get('cpu')}
    bd = mean('x264-medium-psnr@1')
    if None in bd.values():
        raise RuntimeError('no BD-rate against x264-medium-psnr@1 for '
                           + ', '.join(label for label, row in s['bd_rate']['x264-medium-psnr@1'].items()
                                       if label != 'mean' and None in row.values()))
    compression = {'anchor': 'x264 --preset medium --tune psnr (CRF 22/28/34/40)', 'bd_rate_pct': bd,
                   'vs_medium_default_pct': mean('x264-medium@1'), 'rate': X264_RATE,
                   'fixed_qp': {'vs_matched_pct': mean('x264-matched@1', fixed), 'rate': FIXED_RATE},
                   'idr_interval_basis': s['gop'], 'source': source, 'measured_utc': measured,
                   'note': 'positive = native needs more bits; PCHIP on log rate'}
    history = [{'codec': 'H.264', 'direction': 'encode', 'metric': 'speed_vs_x264_medium_1t', 'ratio': speed['ratio'],
                'instructions_ratio': speed['ratio_instructions'], 'timed': X264_TIMED, 'rate': X264_RATE}]
    if bd['y'] is not None:
        history.append({'codec': 'H.264', 'direction': 'encode', 'metric': 'bd_rate_pct_vs_x264_medium_psnr_y',
                        'ratio': bd['y'], 'weighted': bd['weighted'], 'idr_interval_basis': s['gop'], 'rate': X264_RATE})
    return {'id': X264_ROW, 'codec': 'H.264', 'direction': 'encode', 'speed': speed,
            'compression': compression}, history


THREADS_LABEL = {'1': 1, 'default': 'default'}


def timing_rows(timing, source):
    rows, history = [], []
    for t in timing['rows']:
        if not t['arms']:
            continue
        primary = '1' if '1' in t['arms'] else 'default'
        arm = t['arms'][primary]
        speed = {'ratio': arm['ratio'], 'threads': THREADS_LABEL[primary],
                 'inputs': f"{arm['inputs']} corpus development files, {t['work']}",
                 'ffmpeg': timing['ffmpeg'], 'measured_utc': timing['measured_utc'], 'source': source, 'stale': False,
                 'range': arm['range'], 'faster': f"{arm['faster']}/{arm['inputs']}", 'host': timing['host']['cpu'],
                 'basis': 'same command, paired on one Actions runner, wall time',
                 'coreav_s': arm['coreav_s'], 'ffmpeg_s': arm['ffmpeg_s'], 'startup_s': timing['startup_s'],
                 'near_startup': arm['near_startup']}
        if primary == '1' and 'default' in t['arms']:
            speed['ratio_default_threads'] = t['arms']['default']['ratio']
        if t['skipped']:
            speed['skipped'] = t['skipped']
        rows.append({'id': t['id'], 'codec': t['codec'], 'direction': t['direction'], 'speed': speed})
        for name, value in t['arms'].items():
            history.append({'codec': t['codec'], 'direction': t['direction'], 'metric': 'speed_vs_ffmpeg',
                            'ratio': value['ratio'], 'threads': THREADS_LABEL[name],
                            'coreav_s': value['coreav_s'], 'ffmpeg_s': value['ffmpeg_s'],
                            'near_startup': value['near_startup'],
                            'basis': 'weekly Actions runner, same command'})
    return rows, history


def assemble(args):
    short = args.main_sha[:8]
    source = f'codec-status run {args.run_id} at main {short}'
    rows, history, missing = {}, [], {}
    try:
        if not args.x264 or not Path(args.x264).exists():
            raise RuntimeError('the run against x264 left no results')
        row, h = x264_row(json.loads(Path(args.x264).read_text(encoding='utf-8')), source, short)
        rows[row['id']] = row
        history += h
    except RuntimeError as error:
        missing[X264_ROW] = str(error)
    if args.timing and Path(args.timing).exists():
        r, h = timing_rows(json.loads(Path(args.timing).read_text(encoding='utf-8')), source)
        rows.update({row['id']: row for row in r})
        history += h
    if args.runs and Path(args.runs).exists():
        for workflow, run in json.loads(Path(args.runs).read_text(encoding='utf-8')).items():
            if not run:
                continue
            for id in CORRECTNESS[workflow]:
                rows.setdefault(id, {'id': id})['latest_run'] = run
    date = now()
    for h in history:
        h.update(date=date[:10], source=source, commit=short, run_id=args.run_id, main_sha=args.main_sha)
    doc = {'schema': SCHEMA, 'updated_utc': date, 'main_sha': args.main_sha, 'run_id': args.run_id,
           'rows': list(rows.values()), 'history': history, 'missing': missing}
    Path(args.out).write_text(json.dumps(doc, indent=1) + '\n', encoding='utf-8')
    return doc


def table(doc):
    lines = [f"# Codec status at main {doc['main_sha'][:8]}", '',
             'Ratio = CoreAV wall time / reference wall time; below 1 means CoreAV is faster.', '',
             '| Row | Ratio | Threads | Other threads | Rate modes | Inputs faster | CoreAV s | FFmpeg s | Latest correctness run |',
             '|---|---:|---|---:|---|---|---:|---:|---|']
    for row in doc['rows']:
        speed, run = row.get('speed') or {}, row.get('latest_run')
        ratio = speed.get('ratio')
        other = speed.get('ratio_default_threads')
        lines.append(' | '.join([
            f"| {row['id']}", '' if ratio is None else f'{ratio:.3f}', str(speed.get('threads', '')),
            '' if other is None else f'{other:.3f}', speed.get('rate', ''), speed.get('faster', ''),
            '' if speed.get('coreav_s') is None else f"{speed['coreav_s']:.4f}",
            '' if speed.get('ffmpeg_s') is None else f"{speed['ffmpeg_s']:.4f}" + (' (near start-up)' if speed.get('near_startup') else ''),
            f"{run['workflow']} {run['conclusion']} ({run['event']}, {run['head_sha'][:8]})" if run else '']) + ' |')
    lines += [f'\n{id} has no new result: {reason}.' for id, reason in doc.get('missing', {}).items()]
    return '\n'.join(lines) + '\n'


def history_key(h):
    return (h.get('metric'), h.get('codec'), h.get('direction'), h.get('run_id'), h.get('threads'))


def merge(dashboard, status):
    """The dashboard with a codec-status document applied."""
    if status.get('schema') != SCHEMA:
        raise SystemExit('not a codec-status document')
    out = json.loads(json.dumps(dashboard))
    by_id = {}
    for row in out['rows']:
        if 'id' not in row:
            raise SystemExit(f"dashboard row {row.get('codec')} {row.get('direction')} has no id")
        by_id[row['id']] = row
    history = out.setdefault('history', [])
    for new in status['rows']:
        row = by_id.get(new['id'])
        if row is None:
            raise SystemExit(f"no dashboard row has id {new['id']}")
        if 'speed' in new:
            old = row.get('speed') or {}
            if old.get('ratio') is not None and not any(
                    h.get('codec') == row['codec'] and h.get('direction') == row['direction']
                    and h.get('ratio') == old['ratio'] for h in history):
                history.append({'codec': row['codec'], 'direction': row['direction'], 'metric': 'speed_vs_ffmpeg',
                                'date': str(old.get('measured_utc'))[:10], 'ratio': old['ratio'],
                                'threads': old.get('threads'), 'source': old.get('source'),
                                'basis': 'earlier measurement'})
            row['speed'] = new['speed']
        if 'compression' in new:
            row['compression'] = new['compression']
        if 'latest_run' in new:
            row.setdefault('correctness', {})['latest_run'] = new['latest_run']
    fresh = {(new['id'], part) for new in status['rows'] for part in ('speed', 'compression') if part in new}
    weekly = {(row.id, 'speed') for row in ROWS} | {(X264_ROW, 'speed'), (X264_ROW, 'compression')}
    for id, part in weekly - fresh:
        old = by_id.get(id, {}).get(part)
        if old and (old.get('ratio') is not None or 'bd_rate_pct' in old):
            reason = status.get('missing', {}).get(id, 'no input of this row was timed')
            old.update(stale=True, stale_reason=f"codec-status run {status['run_id']} at main {status['main_sha'][:8]}: {reason}")
    seen = {history_key(h) for h in history if h.get('run_id') is not None}
    history.extend(h for h in status['history'] if history_key(h) not in seen)
    out['updated_utc'] = status['updated_utc']
    out['main_sha'] = status['main_sha']
    out['weekly_run_id'] = status['run_id']
    return out


def parser():
    parser = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    sub = parser.add_subparsers(dest='command', required=True)
    p = sub.add_parser('select')
    p.add_argument('--out', required=True)
    p.add_argument('--manifests')
    p.set_defaults(handler=select)
    p = sub.add_parser('measure')
    p.add_argument('--files', required=True)
    p.add_argument('--coreav', type=Path, required=True)
    p.add_argument('--oracle', required=True)
    p.add_argument('--work', required=True)
    p.add_argument('--out', required=True)
    p.add_argument('--budget', type=int, default=BUDGET_SECONDS)
    p.set_defaults(handler=measure)
    p = sub.add_parser('runs')
    p.add_argument('--repo', required=True)
    p.add_argument('--out', required=True)
    p.set_defaults(handler=runs)
    p = sub.add_parser('assemble')
    p.add_argument('--main-sha', required=True)
    p.add_argument('--run-id', type=int, required=True)
    p.add_argument('--timing')
    p.add_argument('--x264')
    p.add_argument('--runs')
    p.add_argument('--out', required=True)
    p.set_defaults(handler=assemble)
    p = sub.add_parser('table')
    p.add_argument('status', type=Path)
    p.set_defaults(handler=lambda a: print(table(json.loads(a.status.read_text(encoding='utf-8'))), end=''))
    p = sub.add_parser('merge')
    p.add_argument('dashboard', type=Path)
    p.add_argument('status', type=Path)
    p.add_argument('--out', type=Path, required=True)
    p.set_defaults(handler=lambda a: a.out.write_text(json.dumps(
        merge(json.loads(a.dashboard.read_text(encoding='utf-8')), json.loads(a.status.read_text(encoding='utf-8'))),
        indent=1, ensure_ascii=False) + '\n', encoding='utf-8'))
    return parser


def main_args(argv):
    args = parser().parse_args(argv)
    args.handler(args)


if __name__ == '__main__':
    main_args(sys.argv[1:])
