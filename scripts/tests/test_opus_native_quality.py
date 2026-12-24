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
import re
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
        self.assertFalse(self.met(None)['above'])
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
        # The curves share a third of an octave, then two thirds.
        def spent(share):
            return lambda arm: 3 * 2 ** -share if arm == 'head' else 1
        with self.assertRaisesRegex(SystemExit, 'share too few rates'):
            self.met(None, spent=spent(1 / 3))
        self.met(None, spent=spent(2 / 3))

    def passes(self, shown):
        """What the report says of `head` in the column that judges it."""
        rows = [[cell.strip() for cell in line.strip('|').split('|')] for line in shown.splitlines()
                if line.startswith('|')]
        header = next(i for i, row in enumerate(rows) if row[-1].startswith('Passes on the '))
        return rows[header][-1], next(row[-1] for row in rows[header:] if row[0] == 'head')

    def test_the_report_says_whether_the_encoder_passes_its_set(self):
        for part in ('tuning', 'check'):
            for sign, answer in ((1, 'yes'), (-1, 'no')):
                shown, found = judged(results(part, gain=lambda arm, i, offset: sign * 0.1 * (arm == 'head')), part)
                self.assertEqual(self.passes(shown), (f'Passes on the {part} set', answer))
                self.assertEqual(found['passes'], {'head': answer == 'yes'})

    def test_better_scores_do_not_pass_at_rates_outside_the_limits(self):
        def gain(arm, i, offset):
            return 0.3 * (arm == 'head')
        for vbr, part in (('on', 'check'), ('on', 'tuning'), ('constrained', 'tuning'), ('off', 'tuning')):
            for ratio, answer in ((1.04, 'yes'), (1.1, 'no')):
                with self.subTest(vbr=vbr, part=part, ratio=ratio):
                    shown, found = judged(results(part, encoders(head=vbr), gain,
                                                  lambda arm: ratio if arm == 'head' else 1), part)
                    self.assertTrue(found['rival']['head']['above'])
                    self.assertEqual(self.passes(shown)[1], answer)

    def test_low_rates_cannot_drop_out_of_the_comparison(self):
        """An encoder that is worse at low rates and spends more there."""
        for vbr, part in (('on', 'check'), ('constrained', 'tuning'), ('off', 'tuning')):
            document = results(part, encoders(head=vbr))
            for c in document['cells']:
                if c['arm'] == 'head':
                    edge = {1: 85, 2: 125}[c['channels']]
                    c['kbps'] = max(c['kbps'], edge * (1 + c['target'] / 1e4))
                    c['scores']['peaq'] = math.log(c['kbps']) + 0.05
            shown, found = judged(document, part)
            self.assertTrue(found['rival']['head']['above'])
            self.assertEqual(self.passes(shown)[1], 'no')

    def test_a_file_outside_the_rates_of_the_rival_does_not_pass(self):
        for change, outside in ((1, 0), (0.45, 1)):
            document = results(gain=lambda arm, i, offset: 0.1 * (arm == 'head'))
            low = next(c for c in document['cells'] if c['arm'] == 'head' and c['target'] == 64)
            low['kbps'] *= change
            with mock.patch.object(native, 'RATE_LIMITS', (0, 9)):
                shown, found = judged(document)
            self.assertEqual(found['rates']['head']['outside'], outside)
            self.assertEqual(self.passes(shown)[1], 'no' if outside else 'yes')

    def bar(self, tuning, check):
        with tempfile.TemporaryDirectory() as folder:
            paths = []
            for name, document in (('tuning', tuning), ('check', check)):
                paths.append(pathlib.Path(folder) / f'{name}.json')
                paths[-1].write_text(json.dumps(document))
            with contextlib.redirect_stdout(io.StringIO()) as shown:
                native.bar(types.SimpleNamespace(tuning=paths[0], check=paths[1]))
            return shown.getvalue()

    def test_the_bar_needs_one_encoder_to_pass_on_both_sets(self):
        def scored(part, sign, vbr='on', commit=REVISION):
            return results(part, {'first': dict(vbr='off', commit=REVISION), 'head': dict(vbr=vbr, commit=commit)}
                           if part == 'tuning' else {'head': dict(vbr=vbr, commit=commit)},
                           lambda arm, i, offset: sign * 0.1 * (arm == 'head'))
        for tuning, check, words in ((1, 1, 'meets'), (1, -1, 'does not meet'), (-1, 1, 'does not meet')):
            self.assertEqual(self.bar(scored('tuning', tuning), scored('check', check)),
                             f'{REVISION} at VBR on {words} the bar\n')
        for other in (dict(vbr='off'), dict(commit=REVISION[::-1])):
            with self.assertRaisesRegex(SystemExit, 'did not score the commit and mode'):
                self.bar(scored('tuning', 1, **other), scored('check', 1))
        with self.assertRaisesRegex(SystemExit, 'the prepared excerpts'):
            self.bar(scored('check', 1), scored('check', 1))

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
        added = {'base': 0, 'more': 0.012, 'same': 0.008}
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

    def test_each_mode_is_held_to_libopus_in_that_mode(self):
        for vbr, libopus in (('on', 'c10'), ('constrained', 'c10'), ('off', 'cbr')):
            for ratio, kept in ((1.0, True), (1.04, True), (1.1, False), (0.94, False), (0.8, False)):
                found = judged(results('tuning', encoders(head=vbr),
                                       spent=lambda arm: ratio if arm in ('head', libopus) else 1), 'tuning')[1]
                self.assertTrue(found['rates']['head']['kept'])
                found = judged(results('tuning', encoders(head=vbr),
                                       spent=lambda arm: ratio if arm == 'head' else 1), 'tuning')[1]
                self.assertEqual(found['rates']['head']['kept'], kept, (vbr, ratio))

    def test_one_source_at_one_rate_breaks_the_limits(self):
        for ratio, kept in ((1.14, True), (1.16, False), (0.86, True), (0.84, False)):
            document = results('tuning')
            for c in document['cells']:
                if (c['source'], c['target'], c['arm']) == ('music-2', 96, 'head'):
                    c['kbps'] *= ratio
            self.assertEqual(judged(document, 'tuning')[1]['rates']['head']['kept'], kept, ratio)

    def test_a_mix_to_mono_without_shared_rates_does_not_end_the_run(self):
        document = results('tuning', gain=lambda arm, i, offset: 0.1 * (arm == 'head'))
        for c in document['cells']:
            if c['mixed'] and c['arm'] == 'head':
                c['kbps'] *= 3
        found = judged(document, 'tuning')[1]
        self.assertAlmostEqual(found['rival']['head']['mean'], 0.1)
        self.assertEqual(found['mixes']['head']['sources'], {})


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
                (lambda d: d['cells'][0]['scores'].update(peaq=True), 'not a number'),
                (lambda d: d['cells'][0].update(kbps=True), 'not a number'),
                (lambda d: d['cells'][0].update(kbps=math.nan), 'not a number'),
                (lambda d: d['cells'][0]['scores'].update(peaq='-1'), 'not a number'),
                (lambda d: d['excerpts'].pop(), 'are incomplete or repeat one'),
                (lambda d: d['excerpts'].append(d['excerpts'][0]), 'are incomplete or repeat one')):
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
    """Scoring with stand-ins for the programs. A native encoder's file holds
    its build's name, and so does the decoded sound that is graded."""

    def score(self, encoder='CoreAV coreav-opus', part='generated', confine=False, fails=lambda args: False,
              natives=('head=off',), decoded=lambda sound: sound, spare=0):
        ran, graded, state = [], [], {}

        def run(args, **kwargs):
            args = [str(a) for a in args]
            ran.append(args)
            if fails(args):
                raise RuntimeError('SOUND OF A RECORDING')
            if args[-2] == 'flac':
                pathlib.Path(args[-1]).touch()
            elif args[-1].endswith('coded.mka'):
                self.assertFalse(pathlib.Path(args[-1]).exists(), 'the last file is still there')
                own = '--native-opus-encoder' in args
                program = args[args.index('--native-opus-encoder') - 1] if own else None
                state['coded'] = pathlib.Path(program).read_text() if own else 'ffmpeg'
                pathlib.Path(args[-1]).touch()

        def returned(oracle, coded, reference, work):
            quality.write_wav(work / 'decoded.wav', decoded(reference))
            quality.write_wav(work / 'aligned.wav', 0.5 * reference)
            return reference, 0, work / 'aligned.wav'

        def grade(peaq, reference, moved):
            graded.append((state['coded'], quality.read_wav(reference), quality.read_wav(moved)))
            return -1.0, 0
        with tempfile.TemporaryDirectory() as folder, mock.patch.object(native, 'LENGTH', 4800), \
                mock.patch.object(quality, 'run', run), \
                mock.patch.object(native.test_oracle, 'require', lambda *a: types.SimpleNamespace(ffmpeg='F', ffprobe='P')), \
                mock.patch.object(native, 'probed', lambda oracle, coded: (dict(packets=[
                    dict(size='400', data='\n00000000: fc01 02  ...\n')] * 5), encoder)), \
                mock.patch.object(quality, 'returned', returned), mock.patch.object(quality, 'grade', grade), \
                mock.patch.object(quality, 'diagnostics', lambda *a: {}), \
                contextlib.redirect_stdout(io.StringIO()):
            work = pathlib.Path(folder)
            (work / 'excerpts').mkdir()
            self.sound = 0.1 * numpy.random.default_rng(1).standard_normal((4800 + max(native.OFFSETS) + spare, 2))
            listing = []
            for label in quality.GENERATED:
                quality.write_wav(work / f'excerpts/{label}-0.wav', self.sound)
                listing.append(dict(source=label, excerpt=0, set=part, kind='transient', channels=2,
                                    file=f'{label}-0.wav'))
            self.sound = quality.read_wav(work / 'excerpts/clicks-0.wav')
            (work / 'excerpts.json').write_text(json.dumps(listing))
            arms = []
            for text in natives:
                name = text.split('=')[0]
                (work / f'build-{name}').write_text(name)
                arms.append((f'{text}@{REVISION}', work / f'build-{name}'))
            native.score(types.SimpleNamespace(work=work, oracle_bin=work, peaq=work, out=work / 'out.json',
                                               native=arms, confine=confine))
            self.graded = graded
            return ran, json.loads((work / 'out.json').read_text())

    def test_the_scores_are_the_cells_that_are_judged(self):
        ran, document = self.score()
        native.roster('generated', document['natives'], document['excerpts'], document['cells'])
        self.assertEqual({c['kbps'] for c in document['cells']}, {160.0})
        self.assertEqual(len([args for args in ran if '--native-opus-encoder' in args]), 2 * 4 * (5 + 4))

    def test_each_arm_runs_its_own_build_in_its_own_mode_at_the_requested_rate(self):
        flags = {'fixed': ('-vbr', 'off'), 'free': (), 'held': ('-vbr', 'constrained')}
        ran, document = self.score(natives=('fixed=off', 'free=on', 'held=constrained'))
        encodes = [args for args in ran if '--native-opus-encoder' in args]
        asked = [(c['arm'], c['target']) for c in document['cells'] if c['arm'] in flags]
        self.assertEqual(len(encodes), len(asked))
        for args, (arm, target) in zip(encodes, asked):
            self.assertEqual(args[:3], ['env', '-i', 'COREAV_FALLBACK=/nonexistent'])
            self.assertEqual(args[4:7], ['--native-opus-encoder', 'ffmpeg', '-y'])
            self.assertEqual(args[9:-1], ['-c:a', 'libopus', *flags[arm], '-b:a', f'{target}k'])
        self.assertEqual([coded for coded, _, _ in self.graded if coded != 'ffmpeg'], [arm for arm, _ in asked])

    def test_the_grade_compares_the_offset_excerpt_with_what_came_back(self):
        _, document = self.score()
        self.assertEqual(len(self.graded), len(document['cells']))
        for c, (_, reference, moved) in zip(document['cells'], self.graded):
            cut = self.sound[c['offset']:c['offset'] + 4800]
            cut = cut.mean(1, keepdims=True) if c['mixed'] else cut
            self.assertEqual(reference.shape, cut.shape)
            self.assertLess(abs(reference - cut).max(), 1e-4)
            self.assertLess(abs(moved - 0.5 * cut).max(), 1e-4)

    def test_recordings_are_scored_with_confined_encoders_alone(self):
        with self.assertRaisesRegex(SystemExit, 'with --confine alone'):
            self.score(part='tuning')
        ran, _ = self.score(part='tuning', confine=True)
        confined = [args for args in ran if args[:len(native.CONFINED)] == list(native.CONFINED)]
        self.assertEqual(confined[0][len(native.CONFINED):-1], ['test', '!', '-r'])
        self.assertEqual(confined[1:], [args for args in ran if '--native-opus-encoder' in args])

    def test_the_check_set_is_not_scored_by_another_choice_of_encoders(self):
        with self.assertRaisesRegex(SystemExit, 'the finished encoder alone'):
            self.score(part='check', confine=True)

    def test_an_encoder_that_can_read_the_excerpts_ends_the_run(self):
        with self.assertRaisesRegex(SystemExit, 'keeping the excerpts'):
            self.score(part='tuning', confine=True, fails=lambda args: 'test' in args)

    def test_a_file_that_libopus_wrote_is_refused(self):
        for encoder in ('CoreAV libopus', 'CoreAV coreav-opus SOUND OF A RECORDING'):
            with self.assertRaises(SystemExit) as ended:
                self.score(encoder)
            self.assertEqual(str(ended.exception), 'head at 64k on clicks-0.wav was not encoded by coreav-opus')

    def test_a_file_of_another_length_or_channel_count_is_refused(self):
        for change in (lambda sound: sound[1:], lambda sound: sound.mean(1, keepdims=True)):
            with self.assertRaisesRegex(SystemExit, 'another length or number of channels'):
                self.score(decoded=change)

    def test_an_excerpt_too_short_for_its_offsets_is_refused(self):
        with self.assertRaisesRegex(SystemExit, 'too short for its offsets'):
            self.score(spare=-1)

    def test_a_failing_encoder_is_named_without_what_it_wrote(self):
        with self.assertRaises(SystemExit) as ended:
            self.score(fails=lambda args: '--native-opus-encoder' in args)
        self.assertEqual(str(ended.exception), 'encoding head at 64k on clicks-0.wav failed: RuntimeError')
        self.assertIsNone(ended.exception.__context__)


class Constants(unittest.TestCase):
    def test_the_offsets_the_median_and_the_confinement_are_the_registered_ones(self):
        self.assertEqual(native.OFFSETS, (0, 270, 540, 810))
        self.assertEqual(native.RATE_MEDIAN, (0.95, 1.05))
        for option in ('--net', '--reuid=65534', '--regid=65534', '--clear-groups', '--no-new-privs'):
            self.assertIn(option, native.CONFINED)


class Workflow(unittest.TestCase):
    """What the jobs that build and run native encoders can reach."""

    def setUp(self):
        text = (ROOT / '.github/workflows/opus-quality.yml').read_text()
        jobs = re.split(r'\n  (native-[a-z]+):\n', text)
        self.jobs = dict(zip(jobs[1::2], jobs[2::2]))
        self.steps = {name: re.split(r'\n      (?=- |# )', job) for name, job in self.jobs.items()}

    def step(self, job, text):
        found = [i for i, step in enumerate(self.steps[job]) if text in step]
        self.assertEqual(len(found), 1, f'{job}: {text}')
        return found[0]

    def test_the_credentials_reach_the_step_that_fetches_alone(self):
        self.assertEqual(sorted(self.jobs), ['native-build', 'native-judge', 'native-plan', 'native-score'])
        for name, steps in self.steps.items():
            for i, step in enumerate(steps):
                if 'secrets' in step:
                    self.assertEqual((name, i), ('native-score', self.step('native-score', 'name: Fetch the sources')))

    def test_an_arm_is_its_own_commit_and_on_a_branch_before_it_builds(self):
        self.assertIn('ref: ${{ matrix.arm.commit }}\n', self.steps['native-build'][self.step('native-build', 'actions/checkout@')])
        admission = self.step('native-build', "name: Admit only commits on this repository's branches")
        step = self.steps['native-build'][admission]
        self.assertIn("if: inputs.set != 'generated'\n", step)
        self.assertIn('CANDIDATE: ${{ matrix.arm.commit }}\n', step)
        self.assertIn("git fetch --quiet --unshallow --no-tags origin '+refs/heads/*:refs/remotes/origin/*'\n", step)
        self.assertIn('test -n "$(git branch -r --contains "$CANDIDATE")"', step)
        self.assertNotIn('continue-on-error', self.jobs['native-build'])
        self.assertEqual(admission, self.step('native-build', 'actions/checkout@') + 1
                         + self.steps['native-build'][admission - 1].startswith('#'))
        self.assertLess(admission, self.step('native-build', 'cargo build'))
        self.assertIn('needs: [native-plan, native-build]\n', self.jobs['native-score'])

    def test_no_build_of_an_arm_is_kept_for_another(self):
        self.assertIn('save-if: false', self.steps['native-build'][self.step('native-build', 'Swatinem/rust-cache@')])

    def test_the_originals_are_gone_before_a_confined_encoder_runs(self):
        cut, score = self.step('native-score', 'name: Cut the excerpts'), self.step('native-score', 'name: Score the encoders')
        self.assertIn('rm -rf "$RUNNER_TEMP/work/originals"', self.steps['native-score'][cut])
        self.assertIn(' --confine ', self.steps['native-score'][score])
        self.assertLess(self.step('native-score', 'name: Fetch the sources'), cut)
        self.assertLess(cut, score)

    def test_only_builds_scores_and_the_report_leave_the_runner(self):
        kept = {name: re.findall('path: (.*)', ''.join(s for s in steps if 'actions/upload-artifact@' in s))
                for name, steps in self.steps.items()}
        self.assertEqual(kept, {'native-plan': [], 'native-build': ['target/release/coreav'],
                                'native-score': ['${{ runner.temp }}/results'],
                                'native-judge': ['${{ runner.temp }}/opus-native.json']})


if __name__ == '__main__':
    unittest.main()
