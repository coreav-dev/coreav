"""scripts/opus_quality.py compares encoders at measured rates and accepts a
metric only when it ranks both anchors below the reference on both sets
(docs/design/opus-quality.md). No media is made and no program runs.

    python3 -I -m unittest discover -s scripts/tests -p 'test_opus_quality.py'
"""
import contextlib
import hashlib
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
import opus_quality as quality  # noqa: E402


def cells(part, offsets, metric='visqol', sources=6):
    """Curves rising with log rate, each arm shifted by its offset, with the
    arms at different measured rates for the same request."""
    out = []
    for s in range(sources):
        for arm, offset in offsets.items():
            for target in quality.TARGETS[2]:
                kbps = target * (1.3 if arm == 'c10' else 1.0)
                value = math.log(kbps) + offset + 0.01 * s * (arm != 'c10')
                out.append(dict(source=f'{part}{s}', excerpt=0, set=part, kind='music', channels=2, arm=arm,
                                target=target, kbps=kbps, scores={metric: value}))
    return out


class Comparison(unittest.TestCase):
    def test_equal_quality_at_unequal_rates_is_no_difference(self):
        line = [(r, math.log(r)) for r in (48, 96, 192)]
        spent = [(1.5 * r, math.log(1.5 * r)) for r in (48, 96, 192)]
        self.assertAlmostEqual(quality.difference(line, spent), 0)

    def test_the_difference_is_the_mean_gap_over_the_shared_rates(self):
        line = [(48, 1.0), (192, 3.0)]
        self.assertAlmostEqual(quality.difference(line, [(48, 0.5), (192, 2.5)]), -0.5)
        self.assertAlmostEqual(quality.difference(line, [(96, 1.0), (384, 3.0)]), -1.0)

    def test_curves_that_share_no_rate_give_no_difference(self):
        self.assertIsNone(quality.difference([(48, 1), (64, 2)], [(96, 1), (128, 2)]))
        self.assertIsNone(quality.difference([(48, 1), (64, 2)], [(50, 1)]))

    def test_a_metric_where_lower_is_better_changes_sign(self):
        found = quality.contrasts(cells('tuning', {'c10': 0, 'c0': 0.5}, 'band_error_db', 1), 'band_error_db', 'c0')
        self.assertAlmostEqual(found['tuning0'], -0.5)

    def test_the_interval_resamples_sources_and_repeats(self):
        low, high = quality.interval([-3, -2, -1, 0, 1])
        self.assertLess(low, -1)
        self.assertGreater(high, -1)
        self.assertEqual((low, high), quality.interval([-3, -2, -1, 0, 1]))


class Admission(unittest.TestCase):
    def verdicts(self, tuning, check):
        rows = cells('tuning', tuning) + cells('check', check)
        return {part: {'visqol': {arm: quality.judge([c for c in rows if c['set'] == part], 'visqol', arm)
                                  for arm in quality.ANCHORS}} for part in ('tuning', 'check')}

    def test_both_anchors_must_separate_on_both_sets(self):
        good = {'c10': 0, 'c0': -0.2, 'ffmpeg': -0.4}
        self.assertTrue(quality.admitted(self.verdicts(good, good), 'visqol'))
        for bad in ({**good, 'c0': 0.0}, {**good, 'ffmpeg': 0.1}):
            self.assertFalse(quality.admitted(self.verdicts(good, bad), 'visqol'))
            self.assertFalse(quality.admitted(self.verdicts(bad, good), 'visqol'))

    def test_one_source_never_separates(self):
        rows = cells('check', {'c10': 0, 'c0': -9}, sources=1)
        self.assertFalse(quality.judge(rows, 'visqol', 'c0')['separated'])


class Sources(unittest.TestCase):
    def test_the_sources_are_labels_with_no_name_or_digest(self):
        for label, (part, kind) in quality.SOURCES.items():
            self.assertRegex(label, f'^{kind}-[0-9]+$')
            self.assertIn(part, ('tuning', 'check'))
        self.assertNotRegex((ROOT / 'scripts/opus_quality.py').read_text(), '[0-9a-fA-F]{32}')

    def test_the_shards_cover_every_label_once(self):
        labels = [label for i in range(1, 7) for label in quality.shard(f'{i}/6')]
        self.assertEqual(sorted(labels), sorted([*quality.SOURCES, *quality.GENERATED]))

    def test_the_shards_of_a_set_hold_no_source_of_the_other(self):
        for part in ('tuning', 'check'):
            labels = [label for i in range(1, 7) for label in quality.shard(f'{i}/6', part)]
            self.assertEqual(sorted(labels), sorted(k for k, (found, _) in quality.SOURCES.items() if found == part))

    def test_excerpts_skip_fades_and_do_not_repeat(self):
        self.assertEqual(quality.positions([-60, -20, -20, -20, -20, -20, -60]), [2, 3, 5])
        self.assertEqual(quality.positions([-20]), [0])


class Storage(unittest.TestCase):
    def fetch(self, fail_on=None, names=None, content=b'sound', part='tuning'):
        """What a fetch prints, and its error if one storage call fails."""
        name = hashlib.sha256(b'sound').hexdigest() + '.private'
        url = 'https://account.example/private-bucket/' + quality.PREFIX + name

        def call(step, result):
            def called(*args, **kwargs):
                if step == fail_on:
                    raise TimeoutError(f'Read timeout on endpoint URL: "{url}"')
                return result(*args, **kwargs)
            return called
        body = json.dumps({'speech-1': name, 'music-1': '0.private'} if names is None else names).encode()
        client = types.SimpleNamespace(
            get_object=call('names', lambda Bucket, Key: dict(Body=io.BytesIO(body))),
            download_file=call('download', lambda bucket, key, path: pathlib.Path(path).write_bytes(content)))
        environment = dict.fromkeys(('R2_ENDPOINT', 'R2_ACCESS_KEY_ID', 'R2_SECRET_ACCESS_KEY', 'R2_BUCKET'), 'private')
        error = None
        with tempfile.TemporaryDirectory() as folder, \
                mock.patch.dict(sys.modules, boto3=types.SimpleNamespace(client=call('connect', lambda *a, **k: client))), \
                mock.patch.dict(quality.os.environ, environment), \
                mock.patch.object(quality, 'SOURCES', {'speech-1': ('tuning', 'speech'), 'music-1': ('check', 'music')}), \
                contextlib.redirect_stdout(io.StringIO()) as shown:
            try:
                quality.fetch(types.SimpleNamespace(work=pathlib.Path(folder), shard='1/1', set=part))
            except SystemExit as raised:
                error = raised
        return shown.getvalue(), error

    def test_a_failing_program_is_named_without_what_it_wrote(self):
        with self.assertRaises(RuntimeError) as ended:
            quality.run([sys.executable, '-c', 'import sys; print("SOUND"); sys.exit("SOUND OF A RECORDING")'])
        self.assertEqual(str(ended.exception), f'{pathlib.Path(sys.executable).name} exited 1')

    def test_a_program_gets_no_storage_credential(self):
        with mock.patch.dict(quality.os.environ, R2_SECRET_ACCESS_KEY='private'):
            done = quality.run([sys.executable, '-c', 'import os; print(sorted(k for k in os.environ if "R2" in k))'])
        self.assertEqual(done.stdout, b'[]\n')

    def test_a_storage_error_shows_only_the_step_and_its_kind(self):
        for step, message in (('connect', 'reading the source names'), ('names', 'reading the source names'),
                              ('download', 'downloading speech-1')):
            shown, error = self.fetch(step)
            self.assertEqual((shown, str(error)), ('', f'{message} failed: TimeoutError'))
            self.assertIsNone(error.__cause__)
            self.assertIsNone(error.__context__)

    def test_a_source_must_be_named_and_match_its_name(self):
        self.assertEqual(self.fetch(), ('fetched 1 sources\n', None))
        self.assertIn('do not cover the labels', str(self.fetch(names={})[1]))
        self.assertEqual(str(self.fetch(content=b'other')[1]), 'speech-1 does not match its digest')
        self.assertIn('repeat a source', str(self.fetch(names=dict.fromkeys(('speech-1', 'music-1'), 'one'))[1]))

    def test_a_run_of_one_set_fetches_no_source_of_the_other(self):
        self.assertEqual(self.fetch(part='tuning'), ('fetched 1 sources\n', None))
        self.assertEqual(str(self.fetch(part=None)[1]), 'music-1 does not match its digest')

    def test_the_bucket_reaches_the_measurement_only_as_a_masked_secret(self):
        workflows = ROOT / '.github/workflows'
        self.assertNotIn('vars.', (workflows / 'opus-quality.yml').read_text())
        caller = (workflows / 'opus-encode.yml').read_text()
        self.assertEqual(caller.count('vars.'), 1)
        self.assertIn('vars.', caller[caller.index('    secrets:\n'):])


class Signals(unittest.TestCase):
    def setUp(self):
        draw = numpy.random.default_rng(1)
        self.sound = 0.1 * draw.standard_normal((quality.RATE, 2)) * [1, 0.5]

    def test_a_delayed_decode_is_moved_back(self):
        late = numpy.concatenate([numpy.zeros((37, 2)), self.sound])
        moved, lag = quality.aligned(self.sound, late)
        self.assertEqual(lag, 37)
        self.assertTrue(numpy.array_equal(moved, self.sound))
        moved, lag = quality.aligned(self.sound, self.sound[37:])
        self.assertEqual(lag, -37)
        self.assertTrue(numpy.array_equal(moved[37:], self.sound[37:]))

    def test_a_decode_is_not_moved_by_more_than_50_ms(self):
        late = numpy.concatenate([numpy.zeros((9600, 2)), self.sound])
        self.assertLessEqual(abs(quality.aligned(self.sound, late)[1]), 2400)

    def test_what_is_graded_is_the_decoded_sound(self):
        with tempfile.TemporaryDirectory() as folder:
            work = pathlib.Path(folder)

            def run(args, **kwargs):
                quality.write_wav(args[-1], 0.5 * numpy.concatenate([numpy.zeros((37, 2)), self.sound]))
            with mock.patch.object(quality, 'run', run):
                decoded, lag, moved = quality.returned(types.SimpleNamespace(ffmpeg='F'), 'coded', self.sound, work)
            self.assertEqual(lag, 37)
            for found in (decoded, quality.read_wav(moved)):
                self.assertLess(abs(found - 0.5 * self.sound).max(), 1e-4)

    def test_narrowed_stereo_shows_only_in_the_stereo_measure_that_mono_hides(self):
        mid = self.sound.mean(1, keepdims=True)
        narrow = mid + 0.3 * (self.sound - mid)
        same, worse = quality.diagnostics(self.sound, self.sound), quality.diagnostics(self.sound, narrow)
        self.assertAlmostEqual(same['width_error_db'], 0)
        self.assertAlmostEqual(same['band_error_db'], 0)
        self.assertGreater(worse['width_error_db'], 5)
        self.assertTrue(numpy.allclose(narrow.mean(1), self.sound.mean(1)))

    def test_noise_before_an_attack_raises_pre_echo(self):
        clean = numpy.zeros((quality.RATE, 1))
        clean[24000:24400] = 0.5
        smeared = clean.copy()
        smeared[23600:24000] = 0.01
        self.assertGreater(quality.diagnostics(clean, smeared)['pre_echo_db'],
                           quality.diagnostics(clean, clean)['pre_echo_db'] + 20)


class Results(unittest.TestCase):
    def test_the_mode_comes_from_the_first_byte_of_each_packet(self):
        rows = [dict(size='3', data='\n00000000: fc01 02  ...\n'), dict(size='2', data='\n00000000: 7c01  ..\n')]
        self.assertEqual(quality.packets(dict(packets=rows)), (5, 2, 0.5))

    def test_a_stalled_grade_is_repeated_and_counted_but_not_forever(self):
        with tempfile.TemporaryDirectory() as folder, mock.patch.object(quality, 'PEAQ_SECONDS', 1):
            tool = pathlib.Path(folder) / 'bin/peaq'
            tool.parent.mkdir()
            tool.write_text('#!/bin/sh\nif [ -e "$1" ]; then echo "Objective Difference Grade: -1.250"\n'
                            'else : > "$1"; exec sleep 9; fi\n')
            tool.chmod(0o755)
            self.assertEqual(quality.grade(pathlib.Path(folder), pathlib.Path(folder) / 'mark', 'x'), (-1.25, 1))
            tool.write_text('#!/bin/sh\nexec sleep 9\n')
            with mock.patch.object(quality, 'PEAQ_TRIES', 2), self.assertRaisesRegex(RuntimeError, 'stalled 2 times'):
                quality.grade(pathlib.Path(folder), 'a', 'b')

    def test_a_grade_that_is_not_a_number_is_an_error(self):
        done = types.SimpleNamespace(stdout=b'Objective Difference Grade: nan\n')
        with mock.patch.object(quality, 'run', return_value=done), self.assertRaisesRegex(RuntimeError, 'no number'):
            quality.grade(pathlib.Path('peaq'), 'a', 'b')

    def results(self):
        """Complete results of the generated excerpts, as the parts hold them."""
        excerpts = [dict(source=label, excerpt=n, set='generated', kind='transient', channels=2)
                    for label in quality.GENERATED for n in range(2)]
        return dict(excerpts=excerpts, cells=[
            dict(e, arm=arm, target=t, kbps=t, scores=dict(visqol=math.log(t), peaq=math.log(t)))
            for e in excerpts for arm in quality.ARMS for t in quality.TARGETS[2]], cost=[
            dict(e, arm=arm, instructions_per_second=1e6, cpu=[0.001])
            for e in excerpts if e['excerpt'] == 0 for arm in quality.ARMS])

    def summarize(self, document):
        with tempfile.TemporaryDirectory() as folder:
            path, out = pathlib.Path(folder) / 'r.json', pathlib.Path(folder) / 'all.json'
            path.write_text(json.dumps(document))
            with contextlib.redirect_stdout(io.StringIO()) as shown:
                quality.summarize(types.SimpleNamespace(results=[path], generated=True, out=out))
            return shown.getvalue(), json.loads(out.read_text())

    def test_complete_results_are_reported_and_their_report_can_be_read_again(self):
        shown, merged = self.summarize(self.results())
        self.assertIn('visqol: not usable', shown)
        self.assertEqual(self.summarize(merged)[0], shown)

    def test_a_source_cannot_move_to_another_set_or_kind_even_in_every_row(self):
        for field, value in (('set', 'tuning'), ('kind', 'music')):
            whole = self.results()
            for row in (r for name in ('excerpts', 'cells', 'cost') for r in whole[name] if r['source'] == 'clicks'):
                row[field] = value
            with self.subTest(field=field), self.assertRaisesRegex(SystemExit, "set or kind of .'clicks'."):
                self.summarize(whole)

    def test_scores_and_costs_must_be_exactly_those_of_the_prepared_excerpts(self):
        def without(name, **fields):
            whole = self.results()
            whole[name] = [r for r in whole[name] if any(r[k] != v for k, v in fields.items())]
            return whole

        def repeated(name):
            whole = self.results()
            return {**whole, name: whole[name] + whole[name][:1]}

        def changed(name, **fields):
            whole = self.results()
            whole[name][0].update(fields)
            return whole
        for broken, message in (
                (without('cells', source='clicks', excerpt=1), 'the scores'),
                (without('cells', source='clicks', excerpt=1, arm='c0', target=48), 'the scores'),
                (without('cells', arm='c5'), 'the scores'),
                (repeated('cells'), 'the scores'),
                (changed('cells', set='check'), 'the scores'),
                (without('cost', source='bells'), 'the costs'),
                (without('cost', source='bells', arm='c0'), 'the costs'),
                (repeated('cost'), 'the costs'),
                (without('excerpts', source='clicks', excerpt=0), 'the prepared excerpts'),
                (without('excerpts', source='clicks'), 'the prepared excerpts'),
                (repeated('excerpts'), 'the prepared excerpts'),
                ({k: v for k, v in self.results().items() if k != 'excerpts'}, 'the prepared excerpts')):
            with self.subTest(message=message), self.assertRaisesRegex(SystemExit, message):
                self.summarize(broken)


if __name__ == '__main__':
    unittest.main()
