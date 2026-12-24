#!/usr/bin/env python3
"""Measure the quality and cost of Opus encoders through the pinned FFmpeg
(docs/design/opus-quality.md).

    fetch WORK --shard I/N [--set SET]           download sources (R2 credentials)
    prepare WORK --oracle-bin DIR --shard I/N [--set SET]
                                                 decode them and cut the excerpts
    prepare WORK --oracle-bin DIR --generated    make only the generated excerpts
    score WORK --oracle-bin DIR --visqol DIR --peaq DIR --out FILE
    cost WORK --oracle-bin DIR --out FILE
    summarize FILE... [--out FILE]               print the Markdown summary

Every encoder is a black box: PCM and options in, packets out, decoded by the
same FFmpeg. Scores are compared at measured packet rates, never at the
requested ones. The statistics need only the standard library; numpy, boto3
and ViSQOL's JAX port load in the commands that use them.
scripts/opus_native_quality.py judges CoreAV's own encoder with the same parts.
"""
import argparse
import hashlib
import json
import math
import os
from pathlib import Path
import random
import re
import statistics
import subprocess
import sys

SCRIPTS = Path(__file__).resolve().parent
sys.path.insert(0, str(SCRIPTS))
import test_oracle  # noqa: E402

RATE = 48000
SECONDS = 10
EXCERPTS = 3
PREFIX = 'corpus/v1-ts-audio/'
# The private object that maps each label to its recording's file name
NAMES = PREFIX + 'opus-quality-sources.json'
# label: the set, the kind of sound
SOURCES = {
    'music-1': ('tuning', 'music'),
    'music-2': ('tuning', 'music'),
    'music-3': ('tuning', 'music'),
    'music-4': ('tuning', 'music'),
    'music-5': ('tuning', 'music'),
    'speech-1': ('tuning', 'speech'),
    'speech-2': ('tuning', 'speech'),
    'mixed-1': ('tuning', 'mixed'),
    'mixed-2': ('tuning', 'mixed'),
    'ambient-1': ('tuning', 'ambient'),
    'ambient-2': ('tuning', 'ambient'),
    'music-6': ('check', 'music'),
    'music-7': ('check', 'music'),
    'music-8': ('check', 'music'),
    'music-9': ('check', 'music'),
    'music-10': ('check', 'music'),
    'speech-3': ('check', 'speech'),
    'speech-4': ('check', 'speech'),
    'mixed-3': ('check', 'mixed'),
    'ambient-3': ('check', 'ambient'),
    'ambient-4': ('check', 'ambient'),
}
GENERATED = {
    'clicks': 'aevalsrc=0.6*(random(0)*2-1)*exp(-220*mod(t\\,0.37))|0.6*(random(1)*2-1)*exp(-220*mod(t+0.013\\,0.37))',
    'bells': 'aevalsrc=0.3*sin(2*PI*2093*t)*exp(-5*mod(t\\,0.8))+0.2*sin(2*PI*5274*t)*exp(-9*mod(t\\,0.4))'
             '|0.3*sin(2*PI*2093*t)*exp(-5*mod(t\\,0.8))+0.2*sin(2*PI*3136*t)*exp(-7*mod(t+0.2\\,0.8))',
}
REFERENCE = 'c10'
ANCHORS = ('ffmpeg', 'c0')
ARMS = {
    'c10': ('-c:a', 'libopus', '-compression_level', '10'),
    'c5': ('-c:a', 'libopus', '-compression_level', '5'),
    'c0': ('-c:a', 'libopus', '-compression_level', '0'),
    'cbr': ('-c:a', 'libopus', '-compression_level', '10', '-vbr', 'off'),
    'ffmpeg': ('-c:a', 'opus', '-strict', 'experimental'),
}
TARGETS = {1: (48, 64, 80, 96, 128), 2: (48, 64, 96, 128, 160, 192)}
DEFAULT = {1: 64, 2: 96}
# metric: +1 when a higher value is better, -1 when a lower one is
METRICS = {'visqol': 1, 'peaq': 1, 'peaq_advanced': 1, 'vnsim': 1,
           'band_error_db': -1, 'noise_to_mask_db': -1, 'pre_echo_db': -1, 'width_error_db': -1}
JUDGED = ('visqol', 'peaq')
BOOTSTRAP = 10000
PEAQ_SECONDS = 60
PEAQ_TRIES = 4
BARK = (0, 100, 200, 300, 400, 510, 630, 770, 920, 1080, 1270, 1480, 1720, 2000, 2320, 2700, 3150, 3700,
        4400, 5300, 6400, 7700, 9500, 12000, 15500, 20000)


def run(args, **kwargs):
    """Runs a program without the storage credentials. Its output can hold
    what it read of a recording, and the logs are public, so a failure shows
    the program and its exit status alone."""
    env = {k: v for k, v in os.environ.items() if not k.startswith('R2_')}
    env.update(kwargs.pop('extra_env', {}))
    done = subprocess.run([str(a) for a in args], stdin=subprocess.DEVNULL, capture_output=True, env=env,
                          timeout=kwargs.pop('timeout', 900), **kwargs)
    if done.returncode:
        raise RuntimeError(f'{Path(str(args[0])).name} exited {done.returncode}')
    return done


# Statistics

def curve(points):
    """Points (kbit/s, score) as a curve over log rate, equal rates averaged."""
    by_rate = {}
    for rate, score in points:
        by_rate.setdefault(math.log(rate), []).append(score)
    return sorted((x, statistics.fmean(ys)) for x, ys in by_rate.items())


def at(line, x):
    for (x0, y0), (x1, y1) in zip(line, line[1:]):
        if x0 <= x <= x1:
            return y0 + (y1 - y0) * (x - x0) / (x1 - x0)
    raise ValueError('the rate is outside the curve')


def difference(reference, other):
    """The mean of other minus reference over the log rates both curves cover."""
    a, b = curve(reference), curve(other)
    if len(a) < 2 or len(b) < 2:
        return None
    low, high = max(a[0][0], b[0][0]), min(a[-1][0], b[-1][0])
    if high <= low:
        return None
    knots = sorted({low, high, *(x for x, _ in a + b if low < x < high)})
    gaps = [at(b, x) - at(a, x) for x in knots]
    area = sum((g0 + g1) / 2 * (x1 - x0) for g0, g1, x0, x1 in zip(gaps, gaps[1:], knots, knots[1:]))
    return area / (high - low)


def interval(values, statistic=statistics.fmean, rounds=BOOTSTRAP, seed=1):
    """The 95% percentile interval of a statistic, resampling sources."""
    draw = random.Random(seed)
    drawn = sorted(statistic(draw.choices(values, k=len(values))) for _ in range(rounds))
    return drawn[int(0.025 * rounds)], drawn[int(0.975 * rounds) - 1]


def contrasts(cells, metric, arm):
    """Per source, the mean over its excerpts of the arm's difference from
    the reference, signed so that a negative value is worse."""
    points = {}
    for c in cells:
        if c['arm'] in (REFERENCE, arm) and c['scores'].get(metric) is not None:
            points.setdefault((c['source'], c['excerpt']), {}).setdefault(c['arm'], []).append(
                (c['kbps'], c['scores'][metric]))
    sources = {}
    for (source, _), arms in points.items():
        gap = difference(arms.get(REFERENCE, []), arms.get(arm, []))
        if gap is not None:
            sources.setdefault(source, []).append(METRICS[metric] * gap)
    return {source: statistics.fmean(gaps) for source, gaps in sorted(sources.items())}


def judge(cells, metric, arm):
    by_source = contrasts(cells, metric, arm)
    values = list(by_source.values())
    if len(values) < 2:
        return dict(sources=by_source, count=len(values), separated=False)
    low, high = interval(values)
    mid = interval(values, statistics.median)
    return dict(sources=by_source, count=len(values), mean=statistics.fmean(values), mean_interval=[low, high],
                median=statistics.median(values), median_interval=list(mid),
                worse=sum(v < 0 for v in values), separated=high < 0)


def admitted(verdicts, metric):
    """A metric is usable when it puts both anchors below the reference on
    the tuning set and again on the check set."""
    return all(verdicts[part][metric][arm]['separated'] for part in ('tuning', 'check') for arm in ANCHORS)


# Sources and excerpts

def shard(text, part=None):
    """The labels of one part: of one set, or of both with the generated
    excerpts."""
    index, count = (int(x) for x in text.split('/'))
    if not 1 <= index <= count:
        raise SystemExit('the shard is I/N with I from 1 to N')
    labels = [label for label, (found, _) in SOURCES.items() if found == part] if part else [*GENERATED, *SOURCES]
    return labels[index - 1::count]


def storage(what, action):
    """The action's result. A storage error carries URLs, object names and the
    bucket, and the logs are public, so only its kind is shown and the error
    itself is dropped."""
    try:
        return action()
    except Exception as error:
        kind = type(error).__name__
    raise SystemExit(f'{what} failed: {kind}')


def fetch(args):
    import boto3
    bucket = os.environ['R2_BUCKET']

    def connect():
        client = boto3.client('s3', endpoint_url=os.environ['R2_ENDPOINT'], region_name='auto',
                              aws_access_key_id=os.environ['R2_ACCESS_KEY_ID'],
                              aws_secret_access_key=os.environ['R2_SECRET_ACCESS_KEY'])
        return client, json.loads(client.get_object(Bucket=bucket, Key=NAMES)['Body'].read())
    client, names = storage('reading the source names', connect)
    if set(names) != set(SOURCES):
        raise SystemExit('the private source names do not cover the labels')
    if len(set(names.values())) != len(names):
        raise SystemExit('the private source names repeat a source')
    folder = args.work / 'originals'
    folder.mkdir(parents=True, exist_ok=True)
    mine = [label for label in shard(args.shard, args.set) if label in SOURCES]
    for label in mine:
        storage(f'downloading {label}',
                lambda: client.download_file(bucket, PREFIX + names[label], str(folder / label)))
        with (folder / label).open('rb') as f:
            if hashlib.file_digest(f, 'sha256').hexdigest() != names[label].split('.')[0]:
                raise SystemExit(f'{label} does not match its digest')
    print(f'fetched {len(mine)} sources')


def read_wav(path):
    import numpy
    import wave
    with wave.open(str(path)) as f:
        if f.getframerate() != RATE or f.getsampwidth() != 2:
            raise ValueError('expected 48 kHz 16-bit PCM')
        data = numpy.frombuffer(f.readframes(f.getnframes()), '<i2').reshape(-1, f.getnchannels())
    return data.astype('f8') / 32768


def write_wav(path, samples):
    import numpy
    import wave
    with wave.open(str(path), 'wb') as f:
        f.setnchannels(samples.shape[1])
        f.setsampwidth(2)
        f.setframerate(RATE)
        f.writeframes(numpy.round(samples * 32768).astype('<i2').tobytes())


def positions(levels, count=EXCERPTS):
    """Windows nearest to evenly spaced points among those no more than 6 dB
    below the median level, so that fades and silence are not chosen."""
    usable = [i for i, level in enumerate(levels) if level >= statistics.median(levels) - 6]
    chosen = []
    for k in range(count):
        left = [i for i in usable if i not in chosen]
        if left:
            chosen.append(min(left, key=lambda i: abs(i - (k + 1) * len(levels) / (count + 1))))
    return sorted(chosen)


def prepare(args):
    ffmpeg = test_oracle.require(args.oracle_bin / 'ffmpeg', args.oracle_bin / 'ffprobe').ffmpeg
    folder = args.work / 'excerpts'
    folder.mkdir(parents=True, exist_ok=True)
    listing = []
    inputs = [(label, 'generated', 'transient', ['-f', 'lavfi', '-i', f'{graph}:s={RATE}:c=stereo:d={SECONDS}'])
              for label, graph in GENERATED.items()]
    inputs += [(label, part, kind, ['-i', args.work / 'originals' / label])
               for label, (part, kind) in SOURCES.items()]
    mine = GENERATED if args.generated else shard(args.shard, args.set)
    for label, part, kind, source in inputs:
        if label not in mine:
            continue
        whole = args.work / 'whole.wav'
        run([ffmpeg, '-nostdin', '-v', 'error', '-y', *source, '-map', '0:a:0', '-ar', RATE,
             '-c:a', 'pcm_s16le', '-bitexact', whole])
        samples = read_wav(whole)
        whole.unlink()
        if samples.shape[1] > 2:
            raise SystemExit(f'{label} has {samples.shape[1]} channels')
        size = SECONDS * RATE
        windows = max(1, len(samples) // size)
        levels = [10 * math.log10((samples[i * size:(i + 1) * size] ** 2).mean() + 1e-12) for i in range(windows)]
        for n, window in enumerate(positions(levels)):
            path = folder / f'{label}-{n}.wav'
            cut = samples[window * size:(window + 1) * size]
            write_wav(path, cut)
            listing.append(dict(source=label, excerpt=n, set=part, kind=kind, channels=cut.shape[1],
                                seconds=len(cut) / RATE, file=path.name))
        print('prepared', label, flush=True)
    (args.work / 'excerpts.json').write_text(json.dumps(listing, indent=1) + '\n', encoding='utf-8')


# Scores

def packets(document):
    """Total bytes, packet count and the share of CELT-only packets, from the
    configuration number in each packet's first byte (RFC 6716, section 3.1)."""
    rows = document['packets']
    celt = sum(int(re.search(r'[0-9a-f]{8}: ([0-9a-f]{2})', r['data']).group(1), 16) >> 3 >= 16 for r in rows)
    return sum(int(r['size']) for r in rows), len(rows), celt / len(rows)


def aligned(reference, decoded, limit=RATE // 20):
    """The decoded samples moved to the reference's time, and the lag found."""
    import numpy
    a, b = reference.mean(1), decoded.mean(1)
    size = 1 << (len(a) + len(b)).bit_length()
    product = numpy.fft.rfft(b, size) * numpy.conj(numpy.fft.rfft(a, size))
    match = numpy.fft.irfft(product, size)
    lags = numpy.concatenate([match[-limit:], match[:limit + 1]])
    lag = int(lags.argmax()) - limit
    moved = numpy.zeros_like(reference)
    start, stop = max(0, -lag), min(len(reference), len(decoded) - lag)
    moved[start:stop] = decoded[start + lag:stop + lag]
    return moved, lag


def returned(oracle, coded, reference, work):
    """The decoded file at the reference's time, the lag found, and the same
    samples as a file."""
    plain, moved = work / 'decoded.wav', work / 'aligned.wav'
    run([oracle.ffmpeg, '-nostdin', '-v', 'error', '-y', '-i', coded, '-ar', RATE, '-c:a', 'pcm_s16le', plain])
    decoded, lag = aligned(reference, read_wav(plain))
    write_wav(moved, decoded)
    return decoded, lag, moved


def spectrum(samples, size=1024):
    """Power per frame and Bark band of each column, (frames, bands, columns)."""
    import numpy
    hop = size // 2
    count = (len(samples) - size) // hop + 1
    index = numpy.arange(size) + hop * numpy.arange(count)[:, None]
    power = abs(numpy.fft.rfft(samples[index] * numpy.hanning(size)[None, :, None], axis=1)) ** 2
    hertz = numpy.fft.rfftfreq(size, 1 / RATE)
    return numpy.stack([power[:, (hertz >= low) & (hertz < high)].sum(1) for low, high in zip(BARK, BARK[1:])
                        if ((hertz >= low) & (hertz < high)).any()], axis=1)


def diagnostics(reference, decoded):
    """Causes, not verdicts: lower is better for all four."""
    import numpy
    ref, dec, noise = spectrum(reference), spectrum(decoded), spectrum(reference - decoded)
    floor = ref.max() * 1e-7
    heard = ref > floor
    out = dict(band_error_db=float(abs(10 * numpy.log10((dec[heard] + floor) / (ref[heard] + floor))).mean()))
    distance = numpy.arange(ref.shape[1])[:, None] - numpy.arange(ref.shape[1])[None, :]
    spread = 10 ** (-numpy.where(distance >= 0, 10, -25) * distance / 10 - 1.6)
    mask = numpy.einsum('ij,tjc->tic', spread, ref) + floor
    out['noise_to_mask_db'] = float(10 * numpy.log10((noise / mask).mean() + 1e-12))
    step = 120
    blocks = len(reference) // step
    energy = (reference[:blocks * step].reshape(blocks, -1) ** 2).mean(1) + 1e-9
    error = ((reference - decoded)[:blocks * step].reshape(blocks, -1) ** 2).mean(1) + 1e-12
    echoes = [10 * math.log10(error[i - 4:i].mean() / energy[i - 4:i].mean()) for i in range(8, blocks)
              if energy[i] > 1e-5 and energy[i] > 100 * energy[i - 8:i].max()]
    out['pre_echo_db'] = statistics.fmean(echoes) if echoes else None
    out['width_error_db'] = None
    if reference.shape[1] == 2:
        turn = numpy.array([[0.5, 0.5], [0.5, -0.5]])
        a, b = spectrum(reference @ turn), spectrum(decoded @ turn)
        wide = (a[..., 1] > floor) & (a[..., 1] > 1e-3 * a[..., 0])
        if wide.any():
            ratio = [numpy.log10((x[..., 1][wide] + floor) / (x[..., 0][wide] + floor)) for x in (a, b)]
            out['width_error_db'] = float(10 * abs(ratio[0] - ratio[1]).mean())
    return out


def grade(peaq, reference, decoded, *options):
    """The objective difference grade and how many calls stalled first.

    A few calls in a thousand of the pinned GstPEAQ never end on hosted
    runners. Calls that end agree on the grade, so a stalled one is repeated."""
    for stalls in range(PEAQ_TRIES):
        try:
            done = run([peaq / 'bin/peaq', *options, reference, decoded], timeout=PEAQ_SECONDS,
                       extra_env=dict(GST_PLUGIN_PATH=str(peaq / 'lib/gstreamer-1.0')))
        except subprocess.TimeoutExpired:
            continue
        found = re.search(rb'Objective Difference Grade: (-?[\d.]+)', done.stdout)
        if not found:
            raise RuntimeError('GstPEAQ gave no number')
        return float(found.group(1)), stalls
    raise RuntimeError(f'GstPEAQ stalled {PEAQ_TRIES} times on one input')


def score(args):
    sys.path.insert(0, str(args.visqol))
    import visqol_jax
    oracle = test_oracle.require(args.oracle_bin / 'ffmpeg', args.oracle_bin / 'ffprobe')
    listing = json.loads((args.work / 'excerpts.json').read_text(encoding='utf-8'))
    cells = []
    coded = args.work / 'coded.mka'
    for item in listing:
        path = args.work / 'excerpts' / item['file']
        reference = read_wav(path)
        for target in TARGETS[item['channels']]:
            for arm, options in ARMS.items():
                run([oracle.ffmpeg, '-nostdin', '-v', 'error', '-y', '-i', path, *options, '-b:a', f'{target}k', coded])
                size, count, celt = packets(json.loads(run(
                    [oracle.ffprobe, '-v', 'error', '-show_entries', 'packet=size,data', '-show_data', '-of', 'json',
                     coded]).stdout))
                decoded, lag, moved_file = returned(oracle, coded, reference, args.work)
                basic, stalls = grade(args.peaq, path, moved_file)
                advanced, more = grade(args.peaq, path, moved_file, '--advanced')
                heard = visqol_jax.visqol_audio(reference.mean(1), decoded.mean(1), sample_rate=RATE)
                scores = dict(visqol=float(heard.moslqo), vnsim=float(heard.vnsim),
                              peaq=basic, peaq_advanced=advanced, **diagnostics(reference, decoded))
                cells.append(dict(source=item['source'], excerpt=item['excerpt'], set=item['set'], kind=item['kind'],
                                  channels=item['channels'], arm=arm, target=target, packets=count, celt=celt, lag=lag, peaq_stalls=stalls + more,
                                  kbps=size * 8 / item['seconds'] / 1000, scores=scores))
        print('scored', item['file'], flush=True)
    args.out.write_text(json.dumps(dict(cells=cells, excerpts=listing)) + '\n', encoding='utf-8')


# Cost

def instructions(command):
    done = run(['valgrind', '--tool=callgrind', '--callgrind-out-file=/dev/null', *command], timeout=1800)
    return int(re.search(rb'Collected : (\d+)', done.stderr).group(1))


def cpu(command):
    before = os.times()
    run(command)
    after = os.times()
    return after.children_user - before.children_user


def cost(args):
    """The extra cost of an FFmpeg command that encodes Opus over the same
    command transcoding to PCM. Start-up and reading cancel; work that only the
    Opus command does, such as a sample format conversion, does not."""
    ffmpeg = test_oracle.require(args.oracle_bin / 'ffmpeg', args.oracle_bin / 'ffprobe').ffmpeg
    listing = json.loads((args.work / 'excerpts.json').read_text(encoding='utf-8'))
    rows = []
    for item in (i for i in listing if i['excerpt'] == 0):
        path = args.work / 'excerpts' / item['file']

        def command(arm, loops=0):
            options = ('-c:a', 'pcm_s16le') if arm == 'pcm' else (*ARMS[arm], '-b:a', f"{DEFAULT[item['channels']]}k")
            return [ffmpeg, '-nostdin', '-v', 'error', '-threads', 1, '-stream_loop', loops, '-i', path, *options,
                    '-f', 'null', '-']
        arms = ['pcm', *ARMS]
        counted = {arm: instructions(command(arm)) for arm in arms}
        loops = 30
        timed = {arm: [] for arm in arms}
        order = random.Random(item['file'])
        for _ in range(args.rounds):
            order.shuffle(arms)
            for arm in arms:
                timed[arm].append(cpu(command(arm, loops - 1)))
        for arm in ARMS:
            rows.append(dict(source=item['source'], set=item['set'], kind=item['kind'], channels=item['channels'], arm=arm,
                             instructions_per_second=(counted[arm] - counted['pcm']) / item['seconds'],
                             cpu=[(a - b) / (loops * item['seconds']) for a, b in zip(timed[arm], timed['pcm'])]))
        print('counted', item['file'], flush=True)
    args.out.write_text(json.dumps(dict(cost=rows)) + '\n', encoding='utf-8')


# Report

def table(head, rows):
    return ['| ' + ' | '.join(head) + ' |', '|' + '---|' * len(head),
            *('| ' + ' | '.join(str(c) for c in row) + ' |' for row in rows), '']


def signed(value):
    return f'{value:+.3f}'


def summary(cells, rows):
    verdicts = {part: {m: {arm: judge([c for c in cells if c['set'] == part], m, arm)
                           for arm in ARMS if arm != REFERENCE} for m in METRICS} for part in ('tuning', 'check')}
    ladder = {}
    for c in cells:
        if c['arm'] == REFERENCE and c['set'] != 'generated':
            for m in METRICS:
                if c['scores'].get(m) is not None:
                    ladder.setdefault((c['channels'], c['target']), {}).setdefault(m, []).append(c['scores'][m])
    out = ['## Opus encoders against libopus at complexity 10', '',
           'Differences are averaged over the measured rates both curves cover; negative is worse. '
           'Intervals are 95%, resampling sources.', '']
    lines = []
    for part in verdicts:
        for m in METRICS:
            for arm, v in verdicts[part][m].items():
                if 'mean' in v:
                    lines.append([part, m, arm, signed(v['mean']), ' to '.join(map(signed, v['mean_interval'])),
                                  signed(v['median']), f"{v['worse']} of {v['count']}", 'yes' if v['separated'] else 'no'])
    out += table(['Set', 'Metric', 'Arm', 'Mean', 'Interval', 'Median', 'Sources worse', 'Separated'], lines)
    out += [f"**{m}: {'usable' if admitted(verdicts, m) else 'not usable'}** "
            'by the rule that both anchors separate on both sets.' for m in JUDGED] + ['']
    out += ['### libopus at complexity 10, mean score by requested rate', '']
    out += table(['Channels', 'Requested', *METRICS],
                 [[ch, f'{t}k', *(f'{statistics.fmean(v[m]):.3f}' if m in v else '' for m in METRICS)]
                  for (ch, t), v in sorted(ladder.items())])
    if rows:
        out += ['### Extra cost of the FFmpeg command over a PCM transcode, at the default rate', '']
        lines = []
        for ch in (1, 2):
            base = {r['source']: r for r in rows if r['channels'] == ch and r['arm'] == REFERENCE}
            for arm in ARMS:
                mine = [r for r in rows if r['channels'] == ch and r['arm'] == arm]
                if mine:
                    ratio = [r['instructions_per_second'] / base[r['source']]['instructions_per_second'] for r in mine]
                    seconds = [statistics.median(r['cpu']) / statistics.median(base[r['source']]['cpu']) for r in mine]
                    lines.append([ch, arm, len(mine),
                                  f"{statistics.median(r['instructions_per_second'] for r in mine) / 1e6:.1f}",
                                  f'{statistics.median(ratio):.2f}', f'{min(ratio):.2f} to {max(ratio):.2f}',
                                  f"{statistics.median(statistics.median(r['cpu']) for r in mine) * 1e3:.2f}",
                                  f'{statistics.median(seconds):.2f}'])
        out += table(['Channels', 'Arm', 'Sources', 'Million instructions per second of audio', 'Ratio to c10', 'Range',
                      'CPU ms per second of audio', 'CPU ratio to c10'], lines)
    return verdicts, '\n'.join(out)


def complete(excerpts, known):
    """Refuse prepared excerpts that miss a source of `known` or move one to
    another set or kind."""
    planned = {(e['source'], e['excerpt']): e for e in excerpts}
    sources = {e['source']: [] for e in excerpts}
    for source, n in planned:
        sources[source].append(n)
    if (len(planned) != len(excerpts) or set(sources) != set(known)
            or any(sorted(found) != list(range(len(found))) for found in sources.values())):
        raise SystemExit('the prepared excerpts are incomplete or repeat one')
    moved = sorted({e['source'] for e in excerpts if (e['set'], e['kind']) != known[e['source']]})
    if moved:
        raise SystemExit(f'the prepared excerpts change the set or kind of {moved}')


def roster(excerpts, cells, rows, generated):
    """Refuse results that are not exactly the prepared excerpts' cells and
    costs, each once."""
    complete(excerpts, {label: ('generated', 'transient') for label in GENERATED} | ({} if generated else SOURCES))

    def key(row, *more):
        return tuple(row[k] for k in ('source', 'set', 'kind', 'channels', 'arm', *more))
    for name, found, expected in (
            ('scores', [key(c, 'excerpt', 'target') for c in cells],
             [key({**e, 'arm': arm}, 'excerpt') + (t,) for e in excerpts for arm in ARMS for t in TARGETS[e['channels']]]),
            ('costs', [key(r) for r in rows],
             [key({**e, 'arm': arm}) for e in excerpts if e['excerpt'] == 0 for arm in ARMS])):
        if sorted(found) != sorted(expected):
            raise SystemExit(f'the {name} are not those of the prepared excerpts')


def summarize(args):
    cells, rows, excerpts = [], [], []
    for path in args.results:
        document = json.loads(path.read_text(encoding='utf-8'))
        cells += document.get('cells', [])
        rows += document.get('cost', [])
        excerpts += document.get('excerpts', [])
    roster(excerpts, cells, rows, args.generated)
    verdicts, text = summary(cells, rows)
    print(text)
    if args.out:
        args.out.write_text(json.dumps(dict(verdicts=verdicts, admitted={m: admitted(verdicts, m) for m in JUDGED},
                                            cells=cells, cost=rows, excerpts=excerpts)) + '\n', encoding='utf-8')


def main():
    parser = argparse.ArgumentParser(description=__doc__.split('\n\n')[0])
    commands = parser.add_subparsers(dest='command', required=True)
    for name, action in (('fetch', fetch), ('prepare', prepare), ('score', score), ('cost', cost)):
        command = commands.add_parser(name)
        command.set_defaults(action=action)
        command.add_argument('work', type=Path)
        if name != 'fetch':
            command.add_argument('--oracle-bin', type=Path, required=True)
        if name == 'prepare':
            command.add_argument('--generated', action='store_true', help='only the generated excerpts')
        if name in ('fetch', 'prepare'):
            command.add_argument('--shard', default='1/1')
            command.add_argument('--set', choices=('tuning', 'check'), help='the sources of one set only')
        else:
            command.add_argument('--out', type=Path, required=True)
        if name == 'score':
            command.add_argument('--visqol', type=Path, required=True)
            command.add_argument('--peaq', type=Path, required=True)
        if name == 'cost':
            command.add_argument('--rounds', type=int, default=7)
    command = commands.add_parser('summarize')
    command.set_defaults(action=summarize)
    command.add_argument('results', type=Path, nargs='+')
    command.add_argument('--generated', action='store_true')
    command.add_argument('--out', type=Path)
    args = parser.parse_args()
    args.action(args)


if __name__ == '__main__':
    main()
