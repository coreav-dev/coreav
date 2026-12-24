#!/usr/bin/env python3
"""Judge CoreAV's own Opus encoder against FFmpeg's by PEAQ
(docs/design/opus-quality.md, "Judging the native encoder").

    plan ARMS --set SET                    print the builds of the native arms as JSON
    score WORK --oracle-bin DIR --peaq DIR --native ARM COREAV ... --out FILE
    judge FILE... --set SET [--out FILE]   print the Markdown report

An ARM is NAME=VBR@COMMIT, VBR one of off, on and constrained; ARMS are several
with spaces between. The excerpts come from scripts/opus_quality.py's fetch and
prepare. The bar and every threshold are the constants below.
"""
import argparse
import json
import math
from pathlib import Path
import re
import statistics
import sys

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
VBR = {'off': ('-vbr', 'off'), 'on': (), 'constrained': ('-vbr', 'constrained')}
# The least range of rates, in octaves, that two curves must share
SHARED = 0.5
# On the tuning set: candidates scored beside the encoder they would change,
# and the least mean gain over it that one is kept for
CANDIDATES = 5
STEP = 0.01
# A variable rate against libopus's at the same request, per source and rate
RATE_LIMITS = (0.85, 1.15)
RATE_MEDIAN = (0.95, 1.05)


def targets(arm, channels):
    return [t for t in quality.TARGETS[channels] if arm == RIVAL or t >= LEAST_KBPS]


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


def score(args):
    oracle = test_oracle.require(args.oracle_bin / 'ffmpeg', args.oracle_bin / 'ffprobe')
    natives = named(arm for arm, _ in args.native)
    programs = {name: Path(path).resolve() for name, (_, path) in zip(natives, args.native)}
    listing = json.loads((args.work / 'excerpts.json').read_text(encoding='utf-8'))
    for part in {item['set'] for item in listing}:
        admit(part, natives)
    cells = []
    heard, lossless, coded = (args.work / name for name in ('reference.wav', 'reference.mka', 'coded.mka'))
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
                for arm in arms(natives, mixed):
                    for target in targets(arm, channels):
                        coded.unlink(missing_ok=True)
                        if arm in natives:
                            quality.run([programs[arm], '--native-opus-encoder', 'ffmpeg', '-y', '-i', lossless,
                                         '-c:a', 'libopus', *VBR[natives[arm]['vbr']], '-b:a', f'{target}k', coded],
                                        extra_env=dict(COREAV_FALLBACK='/nonexistent'))
                        else:
                            quality.run([*ffmpeg, '-i', heard, *quality.ARMS[arm], '-b:a', f'{target}k', coded])
                        document, encoder = probed(oracle, coded)
                        if arm in natives and 'coreav-opus' not in encoder:
                            raise SystemExit(f'{arm} at {target}k was encoded by {encoder!r}, not by coreav-opus')
                        size, count, _ = quality.packets(document)
                        decoded, lag, moved = quality.returned(oracle, coded, reference, args.work)
                        grade, stalls = quality.grade(args.peaq, heard, moved)
                        cells.append(dict(
                            source=item['source'], excerpt=item['excerpt'], set=item['set'], kind=item['kind'],
                            channels=channels, mixed=mixed, offset=offset, arm=arm, target=target, packets=count,
                            lag=lag, peaq_stalls=stalls, kbps=size * 8 / (LENGTH / quality.RATE) / 1000,
                            scores={METRIC: grade, **quality.diagnostics(reference, decoded)}))
        print('scored', item['file'], flush=True)
    args.out.write_text(json.dumps(dict(natives=natives, excerpts=listing, cells=cells)) + '\n', encoding='utf-8')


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
        if not all(isinstance(v, (int, float)) and math.isfinite(v) for v in (c['kbps'], c['scores'][METRIC])):
            raise SystemExit(f"{c['source']} has a score that is not a number")


def gains(cells, reference, arm):
    """Per source, the mean over its excerpts and offsets of the arm's gain
    over the reference at equal measured rates. A generated clip whose curves
    share too few rates is left out: FFmpeg's `opus` writes no packets in the
    silence between the clicks. A judged source may not be left out."""
    curves = {}
    for c in cells:
        if c['arm'] in (reference, arm):
            curves.setdefault((c['set'], c['source'], c['excerpt'], c['offset']), {}).setdefault(c['arm'], []).append(
                (c['kbps'], c['scores'][METRIC]))
    sources = {}
    for (part, source, excerpt, offset), found in curves.items():
        a, b = ([kbps for kbps, _ in found[name]] for name in (reference, arm))
        if min(max(a), max(b)) < max(min(a), min(b)) * 2 ** SHARED:
            if part == 'generated':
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


def rates(cells, arm):
    """The arm's rate over libopus's at the same request, by source and rate."""
    spent = {}
    for c in cells:
        if c['arm'] in ('c10', arm):
            spent.setdefault((c['source'], c['target']), {}).setdefault(c['arm'], []).append(c['kbps'])
    ratios = [statistics.fmean(v[arm]) / statistics.fmean(v['c10']) for v in spent.values()]
    low, middle, high = min(ratios), statistics.median(ratios), max(ratios)
    return dict(least=low, median=middle, most=high,
                kept=RATE_LIMITS[0] <= low and high <= RATE_LIMITS[1] and RATE_MEDIAN[0] <= middle <= RATE_MEDIAN[1])


def verdicts(part, natives, cells):
    own, mixes = ([c for c in cells if c['mixed'] == mixed] for mixed in (False, True))
    first = next(iter(natives))
    out = dict(set=part, natives=natives, rival={arm: compared(own, RIVAL, arm) for arm in (*natives, *SCALE)})
    out['rates'] = {arm: rates(own, arm) for arm, v in natives.items() if v['vbr'] == 'on'}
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
    judged = found['set'] != 'generated'
    out += quality.table([*head, 'Meets the bar'], lines(
        found['rival'], lambda arm, v: yes(v['above']) if judged and arm in natives else ''))
    if 'candidates' in found:
        out += [f'### Against {next(iter(natives))}', '']
        out += quality.table([*head, f'At least {STEP}'], lines(found['candidates'], lambda _, v: yes(v['kept'])))
    if 'mixes' in found:
        out += [f'### Stereo sources mixed to mono, against {RIVAL}: not judged', '']
        out += quality.table(head, lines(found['mixes']))
    if found['rates']:
        out += ["### Variable rate over libopus's at the same request, by source and rate", '']
        out += quality.table(['Arm', 'Least', 'Median', 'Most', 'Within the limits'],
                             [[arm, *(f'{v[k]:.3f}' for k in ('least', 'median', 'most')), yes(v['kept'])]
                              for arm, v in found['rates'].items()])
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


def judge(args):
    documents = [json.loads(path.read_text(encoding='utf-8')) for path in args.results]
    natives = documents[0]['natives']
    if any(list(d['natives'].items()) != list(natives.items()) for d in documents):
        raise SystemExit('the results score different native arms')
    excerpts, cells = ([row for d in documents for row in d[name]] for name in ('excerpts', 'cells'))
    admit(args.set, natives)
    roster(args.set, natives, excerpts, cells)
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
    command = commands.add_parser('judge')
    command.set_defaults(action=judge)
    command.add_argument('results', type=Path, nargs='+')
    command.add_argument('--set', choices=sets, required=True)
    command.add_argument('--out', type=Path)
    args = parser.parse_args()
    args.action(args)


if __name__ == '__main__':
    main()
