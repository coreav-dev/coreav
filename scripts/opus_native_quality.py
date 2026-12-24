#!/usr/bin/env python3
"""Judge CoreAV's own Opus encoder against FFmpeg's by PEAQ
(docs/design/opus-quality.md, "Judging the native encoder").

    plan ARMS --set SET                    print the builds of the native arms as JSON
    score WORK --oracle-bin DIR --peaq DIR --native ARM COREAV ... --out FILE [--confine]
    judge FILE... --set SET [--out FILE]   print the Markdown report
    bar TUNING CHECK                       print the verdict of the two judged sets

An ARM is NAME=VBR@COMMIT, VBR one of off, on and constrained; ARMS are several
with spaces between. The excerpts come from scripts/opus_quality.py's fetch and
prepare. The bar and every threshold are the constants below.
"""
import argparse
import json
import math
from pathlib import Path
import re
import shutil
import statistics
import sys
import tempfile

SCRIPTS = Path(__file__).resolve().parent
sys.path.insert(0, str(SCRIPTS))
import opus_quality as quality  # noqa: E402
import test_oracle  # noqa: E402

METRIC = 'peaq'
RIVAL = 'ffmpeg'
SCALE = ('c10', 'cbr')
OFFSETS = (0, 270, 540, 810)
FRAME = 960
LENGTH = quality.SECONDS * quality.RATE - FRAME
LEAST_KBPS = 64
# More rates of the reference, for its curve to hold a variable rate's points
WIDER = {1: (32, 192), 2: (32, 256)}
# How a native encoder runs beside recordings: as nobody, without a network,
# so that it reads the one input it is given
CONFINED = ('sudo', '-n', 'unshare', '--net', '--', 'setpriv', '--reuid=65534', '--regid=65534', '--clear-groups',
            '--no-new-privs')
VBR = {'off': ('-vbr', 'off'), 'on': (), 'constrained': ('-vbr', 'constrained')}
# The least range of rates, in octaves, that two curves must share
SHARED = 0.5
# On the tuning set: candidates scored beside the encoder they would change,
# and the least mean gain over it that one is kept for
CANDIDATES = 5
STEP = 0.01
# The rate against libopus's in the same mode at the same request, per source
# and rate. libopus's constrained rate is not scored.
AGAINST = {'off': 'cbr', 'on': 'c10', 'constrained': 'c10'}
RATE_LIMITS = (0.85, 1.15)
RATE_MEDIAN = (0.95, 1.05)


def targets(arm, channels):
    if arm == RIVAL:
        return sorted((*quality.TARGETS[channels], *WIDER[channels]))
    return [t for t in quality.TARGETS[channels] if t >= LEAST_KBPS]


def named(texts):
    """Each arm's rate mode and commit by its name, in order."""
    natives = {}
    for text in texts:
        found = re.fullmatch('([a-z][a-z0-9-]*)=([a-z]+)@([0-9a-f]{40})', text)
        if not found or found[2] not in VBR or found[1] in (*quality.ARMS, *natives):
            raise SystemExit(f'{text!r} is not NAME=VBR@COMMIT with a new name')
        natives[found[1]] = dict(vbr=found[2], commit=found[3])
    return natives


def admit(part, natives):
    """Refuse arms the set may not score. The first native encoder is the one
    that the others are compared with."""
    if not natives or len(natives) > 1 + CANDIDATES:
        raise SystemExit(f'score one native encoder and at most {CANDIDATES} candidates')
    if part == 'check' and [v['vbr'] for v in natives.values()] != ['on']:
        raise SystemExit('the check set scores the finished encoder alone, at its default variable rate')


def plan(args):
    natives = named(args.arms.split())
    admit(args.set, natives)
    print(json.dumps([dict(name=name, **arm) for name, arm in natives.items()]))


# Scores

def views(item, samples):
    """The excerpt as it is, and outside the check set a stereo one mixed to
    mono, which guides and is not judged."""
    yield False, samples
    if item['set'] != 'check' and samples.shape[1] == 2:
        yield True, samples.mean(1, keepdims=True)


def arms(natives, mixed):
    return (RIVAL, *(() if mixed else SCALE), *natives)


def probed(oracle, coded):
    """The packets of a file and the name of its encoder."""
    document = json.loads(quality.run([oracle.ffprobe, '-v', 'error', '-show_entries',
                                       'packet=size,data:stream_tags', '-show_data', '-of', 'json', coded]).stdout)
    tags = {k.lower(): v for s in document['streams'] for k, v in s.get('tags', {}).items()}
    return document, tags.get('encoder', '')


class Encoders:
    """The native encoders, in a folder where they find the input and leave
    the output. What they print or write as text is never shown."""

    def __init__(self, natives, paths, folder, confine):
        self.natives, self.confine = natives, confine
        folder.chmod(0o1777 if confine else 0o700)
        self.programs = {}
        for name, path in zip(natives, paths):
            self.programs[name] = folder / f'encoder-{name}'
            shutil.copyfile(path, self.programs[name])
            self.programs[name].chmod(0o755)

    def encode(self, arm, target, lossless, coded):
        command = ['env', '-i', 'COREAV_FALLBACK=/nonexistent', self.programs[arm], '--native-opus-encoder', 'ffmpeg', '-y',
                   '-i', lossless, '-c:a', 'libopus', *VBR[self.natives[arm]['vbr']], '-b:a', f'{target}k', coded]
        quality.run([*(CONFINED if self.confine else ()), *command])


def attempt(what, action):
    """The action's result, or an end that names the step alone: an error over
    a native encoder's file can quote the file."""
    try:
        return action()
    except Exception as error:
        kind = type(error).__name__
    raise SystemExit(f'{what} failed: {kind}')


def score(args):
    oracle = test_oracle.require(args.oracle_bin / 'ffmpeg', args.oracle_bin / 'ffprobe')
    natives = named(arm for arm, _ in args.native)
    listing = json.loads((args.work / 'excerpts.json').read_text(encoding='utf-8'))
    for part in {item['set'] for item in listing}:
        admit(part, natives)
        if part != 'generated' and not args.confine:
            raise SystemExit('recordings are scored with --confine alone')
    args.work.chmod(0o700)
    if args.confine:
        attempt('keeping the excerpts from a native encoder',
                lambda: quality.run([*CONFINED, 'test', '!', '-r', args.work / 'excerpts.json']))
    with tempfile.TemporaryDirectory(prefix='opus-native-') as folder:
        encoders = Encoders(natives, [path for _, path in args.native], Path(folder), args.confine)
        cells = scored(args, oracle, natives, listing, encoders, Path(folder))
    args.out.write_text(json.dumps(dict(natives=natives, excerpts=listing, cells=cells)) + '\n', encoding='utf-8')


def scored(args, oracle, natives, listing, encoders, folder):
    cells = []
    heard, lossless, coded = args.work / 'reference.wav', folder / 'reference.mka', folder / 'coded.mka'
    ffmpeg = [oracle.ffmpeg, '-nostdin', '-v', 'error', '-y']
    for item in listing:
        for mixed, samples in views(item, quality.read_wav(args.work / 'excerpts' / item['file'])):
            channels = samples.shape[1]
            for offset in OFFSETS:
                quality.write_wav(heard, samples[offset:offset + LENGTH])
                reference = quality.read_wav(heard)
                if len(reference) != LENGTH:
                    raise SystemExit(f"{item['file']} is too short for its offsets")
                quality.run([*ffmpeg, '-i', heard, '-c:a', 'flac', lossless])
                lossless.chmod(0o644)
                for arm in arms(natives, mixed):
                    for target in targets(arm, channels):
                        coded.unlink(missing_ok=True)
                        case = f"{arm} at {target}k on {item['file']}"
                        if arm in natives:
                            attempt(f'encoding {case}', lambda: encoders.encode(arm, target, lossless, coded))
                        else:
                            quality.run([*ffmpeg, '-i', heard, *quality.ARMS[arm], '-b:a', f'{target}k', coded])
                        document, encoder = attempt(f'reading {case}', lambda: probed(oracle, coded))
                        if arm in natives and encoder != 'CoreAV coreav-opus':
                            raise SystemExit(f'{case} was not encoded by coreav-opus')
                        size, count, _ = attempt(f'reading {case}', lambda: quality.packets(document))
                        decoded, lag, moved = attempt(
                            f'decoding {case}', lambda: quality.returned(oracle, coded, reference, args.work))
                        if arm in natives and quality.read_wav(args.work / 'decoded.wav').shape != reference.shape:
                            raise SystemExit(f'{case} has another length or number of channels')
                        grade, stalls = quality.grade(args.peaq, heard, moved)
                        cells.append(dict(
                            source=item['source'], excerpt=item['excerpt'], set=item['set'], kind=item['kind'],
                            channels=channels, mixed=mixed, offset=offset, arm=arm, target=target, packets=count,
                            lag=lag, peaq_stalls=stalls, kbps=size * 8 / (LENGTH / quality.RATE) / 1000,
                            scores={METRIC: grade, **quality.diagnostics(reference, decoded)}))
        print('scored', item['file'], flush=True)
    return cells


# Judgment

def roster(part, natives, excerpts, cells):
    """Refuse results that are not exactly the set's cells, each once, with a
    number as their score."""
    known = ({label: ('generated', 'transient') for label in quality.GENERATED} if part == 'generated'
             else {label: found for label, found in quality.SOURCES.items() if found[0] == part})
    quality.complete(excerpts, known)
    fields = ('source', 'excerpt', 'set', 'kind', 'channels', 'mixed', 'offset', 'arm', 'target')
    planned = [tuple({**e, 'channels': channels, 'mixed': mixed, 'offset': offset, 'arm': arm, 'target': target}[f]
                     for f in fields)
               for e in excerpts
               for mixed, channels in ((False, e['channels']), (True, 1))
               if not mixed or (part != 'check' and e['channels'] == 2)
               for offset in OFFSETS for arm in arms(natives, mixed) for target in targets(arm, channels)]
    if sorted(tuple(c[f] for f in fields) for c in cells) != sorted(planned):
        raise SystemExit('the scores are not those of the prepared excerpts')
    for c in cells:
        if not all(type(v) in (int, float) and math.isfinite(v) for v in (c['kbps'], c['scores'][METRIC])):
            raise SystemExit(f"{c['source']} has a score that is not a number")


def gains(cells, reference, arm):
    """Per source, the mean over its excerpts and offsets of the arm's gain
    over the reference at equal measured rates. A generated clip whose curves
    share too few rates is left out, as FFmpeg's `opus` writes no packets in
    the silence between the clicks, and so is a mix to mono, which only guides.
    A judged source may not be left out."""
    curves = {}
    for c in cells:
        if c['arm'] in (reference, arm):
            judged = c['set'] != 'generated' and not c['mixed']
            curve = curves.setdefault((judged, c['source'], c['excerpt'], c['offset']), {}).setdefault(c['arm'], [])
            curve.append((c['kbps'], c['scores'][METRIC]))
    sources = {}
    for (judged, source, excerpt, offset), found in curves.items():
        a, b = ([kbps for kbps, _ in found[name]] for name in (reference, arm))
        if min(max(a), max(b)) < max(min(a), min(b)) * 2 ** SHARED:
            if not judged:
                continue
            raise SystemExit(f'{source}, excerpt {excerpt} at {offset}: {reference} and {arm} share too few rates')
        sources.setdefault(source, []).append(quality.difference(found[reference], found[arm]))
    return {source: statistics.fmean(values) for source, values in sorted(sources.items())}


def compared(cells, reference, arm):
    sources = gains(cells, reference, arm)
    if not sources:
        return dict(sources={}, mean=None, interval=None, above=False)
    values = list(sources.values())
    low, high = quality.interval(values)
    return dict(sources=sources, mean=statistics.fmean(values), interval=[low, high], above=low > 0)


def rates(cells, arm, libopus):
    """The arm's rate over libopus's at the same request, by source and rate,
    and how many of its files lie outside the reference's curve, where no gain
    is counted. Without both, an encoder could spend more on the requests it
    codes badly and have them left out."""
    spent, curves = {}, {}
    for c in cells:
        if c['arm'] in (libopus, arm):
            spent.setdefault((c['source'], c['target']), {}).setdefault(c['arm'], []).append(c['kbps'])
        if c['arm'] in (RIVAL, arm):
            curves.setdefault((c['source'], c['excerpt'], c['offset']), {}).setdefault(c['arm'], []).append(c['kbps'])
    ratios = [statistics.fmean(v[arm]) / statistics.fmean(v[libopus]) for v in spent.values()]
    low, middle, high = min(ratios), statistics.median(ratios), max(ratios)
    outside = sum(not min(v[RIVAL]) <= kbps <= max(v[RIVAL]) for v in curves.values() for kbps in v[arm])
    return dict(libopus=libopus, least=low, median=middle, most=high, outside=outside,
                kept=RATE_LIMITS[0] <= low and high <= RATE_LIMITS[1]
                and RATE_MEDIAN[0] <= middle <= RATE_MEDIAN[1] and not outside)


def verdicts(part, natives, cells):
    own, mixes = ([c for c in cells if c['mixed'] == mixed] for mixed in (False, True))
    first = next(iter(natives))
    out = dict(set=part, natives=natives, rival={arm: compared(own, RIVAL, arm) for arm in (*natives, *SCALE)})
    out['rates'] = {arm: rates(own, arm, AGAINST[v['vbr']]) for arm, v in natives.items()}
    if part != 'generated':
        out['passes'] = {arm: out['rival'][arm]['above'] and out['rates'][arm]['kept'] for arm in natives}
    if mixes:
        out['mixes'] = {arm: compared(mixes, RIVAL, arm) for arm in natives}
    if len(natives) > 1:
        out['candidates'] = {arm: compared(own, first, arm) for arm in list(natives)[1:]}
        for found in out['candidates'].values():
            found['kept'] = bool(found['sources']) and found['mean'] >= STEP
    return out


def report(found, cells):
    def lines(arms, *more):
        return [[arm, quality.signed(v['mean']) if v['sources'] else 'no shared rates',
                 ' to '.join(map(quality.signed, v['interval'] or ())),
                 f"{sum(g > 0 for g in v['sources'].values())} of {len(v['sources'])}", *(m(arm, v) for m in more)]
                for arm, v in arms.items()]

    def yes(value):
        return 'yes' if value else 'no'
    natives = found['natives']
    head = ['Arm', 'Mean gain', 'Interval', 'Sources above']
    out = [f"## The native Opus encoder on the {found['set']} set", '',
           f'PEAQ at equal measured rates, over {len(OFFSETS)} frame offsets. Positive is better than the arm named; '
           'intervals are 95%, resampling sources.', '']
    out += quality.table(['Encoder', 'VBR', 'Commit'], [[name, v['vbr'], v['commit']] for name, v in natives.items()])
    out += [f'### Against {RIVAL}', '']
    passes = found.get('passes', {})
    out += quality.table([*head, f"Passes on the {found['set']} set"], lines(
        found['rival'], lambda arm, v: yes(passes[arm]) if arm in passes else ''))
    if passes:
        out += ['To pass, an encoder needs its whole interval above zero and its rates within the limits below. The bar '
                'needs a pass on both sets from one commit and mode, which `bar` checks.', '']
    if 'candidates' in found:
        out += [f'### Against {next(iter(natives))}', '']
        out += quality.table([*head, f'At least {STEP}'], lines(found['candidates'], lambda _, v: yes(v['kept'])))
    if 'mixes' in found:
        out += [f'### Stereo sources mixed to mono, against {RIVAL}: not judged', '']
        out += quality.table(head, lines(found['mixes']))
    out += ["### Rate over libopus's at the same request, by source and rate", '']
    out += quality.table(['Arm', 'Against', 'Least', 'Median', 'Most', f'Files outside the rates of {RIVAL}',
                          'Within the limits'],
                         [[arm, v['libopus'], *(f'{v[k]:.3f}' for k in ('least', 'median', 'most')), v['outside'],
                           yes(v['kept']) if passes else ''] for arm, v in found['rates'].items()])
    names = list(found['rival'])
    by_source = {a: found['rival'][a]['sources'] for a in names}
    out += [f'### Gain over {RIVAL} by source', '']
    out += quality.table(['Source', *names], [
        [source, *(quality.signed(by_source[a][source]) if source in by_source[a] else '' for a in names)]
        for source in sorted({s for a in names for s in by_source[a]})])
    out += ['### Mean score and measured kbit/s by requested rate', '']
    grid = {}
    for c in cells:
        if not c['mixed']:
            grid.setdefault((c['channels'], c['target']), {}).setdefault(c['arm'], []).append(c)
    names = [RIVAL, *names]
    out += quality.table(['Channels', 'Requested', *names], [
        [channels, f'{target}k', *(f"{statistics.fmean(c['scores'][METRIC] for c in row[a]):.3f} at "
                                   f"{statistics.fmean(c['kbps'] for c in row[a]):.1f}" if a in row else '' for a in names)]
        for (channels, target), row in sorted(grid.items())])
    return '\n'.join(out)


def complete(part, paths):
    """The native arms, excerpts and cells of a whole set."""
    documents = [json.loads(path.read_text(encoding='utf-8')) for path in paths]
    natives = documents[0]['natives']
    if any(list(d['natives'].items()) != list(natives.items()) for d in documents):
        raise SystemExit('the results score different native arms')
    excerpts, cells = ([row for d in documents for row in d[name]] for name in ('excerpts', 'cells'))
    admit(part, natives)
    roster(part, natives, excerpts, cells)
    return natives, excerpts, cells


def bar(args):
    """The check set scores one encoder, so the bar is that one's, and only if
    the tuning set scored the same commit in the same mode."""
    found = {}
    for part in ('tuning', 'check'):
        natives, _, cells = complete(part, [getattr(args, part)])
        passes = verdicts(part, natives, cells)['passes']
        found[part] = {(v['commit'], v['vbr']): passes[arm] for arm, v in natives.items()}
    (encoder, check), = found['check'].items()
    if encoder not in found['tuning']:
        raise SystemExit('the tuning set did not score the commit and mode of the check set')
    commit, vbr = encoder
    met = found['tuning'][encoder] and check
    print(f"{commit} at VBR {vbr} {'meets' if met else 'does not meet'} the bar")


def judge(args):
    natives, excerpts, cells = complete(args.set, args.results)
    found = verdicts(args.set, natives, cells)
    print(report(found, cells))
    if args.out:
        args.out.write_text(json.dumps(dict(verdicts=found, natives=natives, excerpts=excerpts, cells=cells)) + '\n',
                            encoding='utf-8')


def main():
    parser = argparse.ArgumentParser(description=__doc__.split('\n\n')[0])
    commands = parser.add_subparsers(dest='command', required=True)
    sets = ('tuning', 'check', 'generated')
    command = commands.add_parser('plan')
    command.set_defaults(action=plan)
    command.add_argument('arms')
    command.add_argument('--set', choices=sets, required=True)
    command = commands.add_parser('score')
    command.set_defaults(action=score)
    command.add_argument('work', type=Path)
    command.add_argument('--oracle-bin', type=Path, required=True)
    command.add_argument('--peaq', type=Path, required=True)
    command.add_argument('--native', nargs=2, action='append', required=True, metavar=('ARM', 'COREAV'))
    command.add_argument('--out', type=Path, required=True)
    command.add_argument('--confine', action='store_true', help='run the native encoders as nobody, without a network')
    command = commands.add_parser('judge')
    command.set_defaults(action=judge)
    command.add_argument('results', type=Path, nargs='+')
    command.add_argument('--set', choices=sets, required=True)
    command.add_argument('--out', type=Path)
    command = commands.add_parser('bar')
    command.set_defaults(action=bar)
    command.add_argument('tuning', type=Path)
    command.add_argument('check', type=Path)
    args = parser.parse_args()
    args.action(args)


if __name__ == '__main__':
    main()
