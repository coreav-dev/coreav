"""scripts/opus_native_quality.py judges only files that coreav-opus wrote,
only complete sets, and scores the check set for one finished encoder
(docs/design/opus-quality.md). No program runs.

    python3 -I -m unittest discover -s scripts/tests -p 'test_opus_native_quality.py'
"""
import contextlib
import io
import json
import math
import pathlib
import sys
import tempfile
import types
import unittest
from unittest import mock

import numpy

ROOT = pathlib.Path(__file__).resolve().parents[2]
sys.path.insert(0, str(ROOT / 'scripts'))
import opus_native_quality as native  # noqa: E402
import opus_quality as quality  # noqa: E402

REVISION = '0123456789' * 4


def encoders(**modes):
    return {name: dict(vbr=vbr, commit=REVISION) for name, vbr in modes.items()}


def results(part='check', natives=None, gain=None, spent=None):
    """Complete results in which an arm's score is the log of its rate plus
    `gain(arm, source index, offset)`, at `spent(arm)` times the request."""
    natives = natives or encoders(head='on')
    gain, spent = gain or (lambda arm, i, offset: 0), spent or (lambda arm: 1)
    known = {k: v for k, v in quality.SOURCES.items() if v[0] == part} or dict.fromkeys(
        quality.GENERATED, ('generated', 'transient'))
    excerpts = [dict(source=label, excerpt=0, set=found, kind=kind, channels=1 + i % 2)
                for i, (label, (found, kind)) in enumerate(known.items())]
    cells = []
    for i, e in enumerate(excerpts):
        for mixed, channels in ((False, e['channels']), (True, 1)):
            if mixed and (part == 'check' or e['channels'] == 1):
                continue
            for offset in native.OFFSETS:
                for arm in native.arms(natives, mixed):
                    for target in native.targets(arm, channels):
                        kbps = target * spent(arm)
                        cells.append(dict(e, channels=channels, mixed=mixed, offset=offset, arm=arm, target=target,
                                          kbps=kbps, scores=dict(peaq=math.log(kbps) + gain(arm, i, offset))))
    return dict(natives=natives, excerpts=excerpts, cells=cells)


def judged(document, part='check'):
    with tempfile.TemporaryDirectory() as folder:
        path, out = pathlib.Path(folder) / 'r.json', pathlib.Path(folder) / 'all.json'
        path.write_text(json.dumps(document))
        with contextlib.redirect_stdout(io.StringIO()) as shown:
            native.judge(types.SimpleNamespace(results=[path], set=part, out=out))
        return shown.getvalue(), json.loads(out.read_text())['verdicts']


class Bar(unittest.TestCase):
    def met(self, gain, **kwargs):
        return judged(results(gain=gain, **kwargs))[1]['rival']['head']

    def test_the_whole_interval_has_to_be_above_the_rival(self):
        self.assertTrue(self.met(lambda arm, i, offset: 0.1 * (arm == 'head'))['above'])
        self.assertFalse(self.met(lambda arm, i, offset: -0.1 * (arm == 'head'))['above'])
        found = self.met(lambda arm, i, offset: (0.1 + 0.4 * (-1) ** i) * (arm == 'head'))
        self.assertGreater(found['mean'], 0)
        self.assertFalse(found['above'])

    def test_more_bits_for_the_same_request_are_not_a_gain(self):
        found = self.met(None, spent=lambda arm: 1.1 if arm == 'head' else 1)
        self.assertAlmostEqual(found['mean'], 0, places=2)

    def test_offsets_are_averaged_and_do_not_count_as_sources(self):
        found = self.met(lambda arm, i, offset: (arm == 'head') * (0.4 if offset == 0 else 0))
        self.assertAlmostEqual(found['mean'], 0.1)
        self.assertEqual(len(found['sources']), 10)

    def test_curves_that_barely_overlap_are_refused(self):
        with self.assertRaisesRegex(SystemExit, 'share too few rates'):
            self.met(None, spent=lambda arm: 2.2 if arm == 'head' else 1)

    def test_only_a_generated_clip_may_be_left_out(self):
        document = results('generated', encoders(head='off'))
        for c in document['cells']:
            if c['source'] == 'clicks' and c['arm'] == 'ffmpeg':
                c['kbps'] *= 0.2
        shown, found = judged(document, 'generated')
        self.assertEqual(list(found['rival']['head']['sources']), ['bells'])
        self.assertNotIn('yes', shown)


class Tuning(unittest.TestCase):
    def test_a_candidate_is_kept_for_the_least_gain_over_the_first_encoder(self):
        added = {'base': 0, 'more': 0.02, 'same': 0.005}
        shown, found = judged(results('tuning', encoders(**dict.fromkeys(added, 'off')),
                                      lambda arm, i, offset: added.get(arm, 0)), 'tuning')
        self.assertEqual({k: v['kept'] for k, v in found['candidates'].items()}, {'more': True, 'same': False})
        self.assertIn('### Against base', shown)

    def test_mixes_to_mono_are_reported_apart_from_the_bar(self):
        document = results('tuning', gain=lambda arm, i, offset: 0.1 * (arm == 'head'))
        for c in document['cells']:
            if c['mixed'] and c['arm'] == 'head':
                c['scores']['peaq'] -= 1
        found = judged(document, 'tuning')[1]
        self.assertAlmostEqual(found['rival']['head']['mean'], 0.1)
        self.assertAlmostEqual(found['mixes']['head']['mean'], -0.9)

    def test_a_variable_rate_is_compared_with_libopus(self):
        for ratio, kept in ((1.0, True), (1.04, True), (1.1, False), (0.8, False)):
            found = judged(results('tuning', spent=lambda arm: ratio if arm == 'head' else 1), 'tuning')[1]
            self.assertEqual(found['rates']['head']['kept'], kept, ratio)
        self.assertEqual(judged(results('tuning', encoders(head='off')), 'tuning')[1]['rates'], {})


class Admission(unittest.TestCase):
    def plan(self, arms, part='tuning'):
        with contextlib.redirect_stdout(io.StringIO()) as shown:
            native.plan(types.SimpleNamespace(arms=arms, set=part))
        return json.loads(shown.getvalue())

    def test_arms_name_a_rate_mode_and_a_whole_commit(self):
        self.assertEqual(self.plan(f'base=off@{REVISION}  more=constrained@{REVISION}'),
                         [dict(name='base', vbr='off', commit=REVISION), dict(name='more', vbr='constrained', commit=REVISION)])
        for bad in (f'base=off@{REVISION[:7]}', 'base=off@main', f'base=vbr@{REVISION}', f'c10=off@{REVISION}',
                    f'base=off@{REVISION} base=on@{REVISION}', f'$(id)=off@{REVISION}', ''):
            with self.subTest(bad), self.assertRaises(SystemExit):
                self.plan(bad)

    def test_candidates_are_few(self):
        few = ' '.join(f'a{i}=off@{REVISION}' for i in range(1 + native.CANDIDATES))
        self.assertEqual(len(self.plan(few)), 6)
        with self.assertRaisesRegex(SystemExit, 'at most 5'):
            self.plan(f'{few} last=off@{REVISION}')

    def test_the_check_set_takes_one_encoder_at_its_default_rate(self):
        self.assertEqual(len(self.plan(f'head=on@{REVISION}', 'check')), 1)
        for bad in ({'head': 'off'}, {'head': 'on', 'other': 'on'}):
            with self.assertRaisesRegex(SystemExit, 'the finished encoder alone'):
                self.plan(' '.join(f'{k}={v}@{REVISION}' for k, v in bad.items()), 'check')
            with self.assertRaisesRegex(SystemExit, 'the finished encoder alone'):
                judged(results(natives=encoders(**bad)))


class Completeness(unittest.TestCase):
    def test_every_cell_is_there_once_and_has_a_number(self):
        def broken(change):
            document = results()
            change(document)
            return document
        for change, message in (
                (lambda d: d['cells'].pop(), 'the scores are not those'),
                (lambda d: d['cells'].append(d['cells'][0]), 'the scores are not those'),
                (lambda d: d['cells'][0].update(offset=1), 'the scores are not those'),
                (lambda d: d['cells'][0]['scores'].update(peaq=None), 'not a number'),
                (lambda d: d['cells'][0]['scores'].update(peaq=math.nan), 'not a number'),
                (lambda d: d['excerpts'].pop(), 'the prepared excerpts')):
            with self.subTest(message), self.assertRaisesRegex(SystemExit, message):
                judged(broken(change))

    def test_parts_that_score_other_commits_are_not_joined(self):
        with tempfile.TemporaryDirectory() as folder:
            paths = []
            for i, commit in enumerate((REVISION, REVISION[::-1])):
                paths.append(pathlib.Path(folder) / f'{i}.json')
                paths[-1].write_text(json.dumps(results(natives={'head': dict(vbr='on', commit=commit)})))
            with self.assertRaisesRegex(SystemExit, 'different native arms'):
                native.judge(types.SimpleNamespace(results=paths, set='check', out=None))

    def test_one_set_is_not_judged_as_the_other(self):
        with self.assertRaisesRegex(SystemExit, 'the prepared excerpts'):
            judged(results('tuning'), 'check')


class Scoring(unittest.TestCase):
    def score(self, encoder):
        ran = []

        def run(args, **kwargs):
            ran.append(([str(a) for a in args], kwargs))
        with tempfile.TemporaryDirectory() as folder, mock.patch.object(native, 'LENGTH', 4800), \
                mock.patch.object(quality, 'run', run), \
                mock.patch.object(native.test_oracle, 'require', lambda *a: types.SimpleNamespace(ffmpeg='F', ffprobe='P')), \
                mock.patch.object(native, 'probed', lambda oracle, coded: (dict(packets=[
                    dict(size='400', data='\n00000000: fc01 02  ...\n')] * 5), encoder)), \
                mock.patch.object(quality, 'returned', lambda oracle, coded, reference, work: (reference, 0, coded)), \
                mock.patch.object(quality, 'grade', lambda *a: (-1.0, 0)), \
                contextlib.redirect_stdout(io.StringIO()):
            work = pathlib.Path(folder)
            (work / 'excerpts').mkdir()
            sound = 0.1 * numpy.random.default_rng(1).standard_normal((4800 + max(native.OFFSETS), 2))
            listing = []
            for label in quality.GENERATED:
                quality.write_wav(work / f'excerpts/{label}-0.wav', sound)
                listing.append(dict(source=label, excerpt=0, set='generated', kind='transient', channels=2,
                                    file=f'{label}-0.wav'))
            (work / 'excerpts.json').write_text(json.dumps(listing))
            native.score(types.SimpleNamespace(work=work, oracle_bin=work, peaq=work, out=work / 'out.json',
                                               native=[(f'head=off@{REVISION}', '/coreav')]))
            return ran, json.loads((work / 'out.json').read_text())

    def test_the_scores_are_the_cells_that_are_judged(self):
        ran, document = self.score('CoreAV coreav-opus')
        native.roster('generated', document['natives'], document['excerpts'], document['cells'])
        self.assertEqual({c['kbps'] for c in document['cells']}, {160.0})
        encodes = [(args, kwargs) for args, kwargs in ran if args[0].endswith('coreav')]
        self.assertEqual(len(encodes), 2 * 4 * (5 + 4))
        for args, kwargs in encodes:
            self.assertEqual(args[1:3], ['--native-opus-encoder', 'ffmpeg'])
            self.assertEqual(args[args.index('-vbr') + 1], 'off')
            self.assertEqual(kwargs['extra_env'], dict(COREAV_FALLBACK='/nonexistent'))

    def test_a_file_that_libopus_wrote_is_refused(self):
        with self.assertRaisesRegex(SystemExit, "by 'CoreAV libopus', not by coreav-opus"):
            self.score('CoreAV libopus')


if __name__ == '__main__':
    unittest.main()
