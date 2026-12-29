import argparse
import contextlib
import hashlib
import io
import json
import os
import pathlib
import re
import shutil
import subprocess
import sys
import tempfile
import unittest
from unittest import mock

SCRIPTS = pathlib.Path(__file__).resolve().parents[1]
sys.path.insert(0, str(SCRIPTS))
import h264_x264_reference as reference

WORKFLOW = SCRIPTS.parent / '.github/workflows/h264-x264-reference.yml'
ORACLE = os.environ.get('H264_X264_REFERENCE_ORACLE')
SHA = 'b4c5f4dcd9b30cc3f2e6c5f3d21fc4bfa747e82a'


def cell(label, q, arm, threads, rate, psnr):
    planes = {p: dict(sse=1, psnr=psnr) for p in 'yuv'}
    return dict(input=label, q=q, arm=arm, threads=threads, bytes=rate, stream=f'{arm}{label}{q}{threads}',
                decoded='d', planes=planes)


def synthetic(native_rate=1.1, native_time=2.0, fixed_rate=1.3, fixed_time=3.0):
    quality, timing, counts = [], [], []
    for label in reference.INPUTS:
        for q in reference.QUALITY_QPS:
            rate = 1000 * 2 ** ((40 - q) / 6)
            psnr = 60 - 0.5 * q
            for threads in reference.THREADS:
                quality.append(cell(label, q, 'native-candidate-crf', threads, round(rate * native_rate), psnr))
                quality.append(cell(label, q, 'native-candidate', threads, round(rate * fixed_rate), psnr))
                for anchor in reference.ANCHORS:
                    quality.append(cell(label, q, f'x264-{anchor}', threads, round(rate), psnr))
        for q in reference.TIMING_QPS:
            for threads in reference.THREADS:
                for round_ in range(reference.RETAINED + 1):
                    for arm, seconds in [('native-candidate-crf', native_time), ('native-candidate', fixed_time),
                                         *((f'x264-{a}', 1.0) for a in reference.TIMED_X264)]:
                        timing.append(dict(input=label, q=q, arm=arm, threads=threads, warmup=round_ == 0,
                                           wall=seconds * (1 + 0.01 * round_) + (5.0 if round_ == 0 else 0), cpu=seconds, encode=seconds, stream_matches=True))
            counts += [dict(input=label, q=q, arm='native-candidate-crf', instructions=300),
                       dict(input=label, q=q, arm='native-candidate', instructions=600),
                       dict(input=label, q=q, arm='x264-matched', instructions=100),
                       dict(input=label, q=q, arm='x264-medium', instructions=150)]
    return dict(candidate=SHA, baseline=None, host=dict(cpu='test', logical_cpus=4), quality=quality, timing=timing,
                instructions=counts, gop='default', complete=True)


class X264Commands(unittest.TestCase):
    def test_matched_anchor_pins_the_native_coding_constraints(self):
        options = reference.x264_options('matched', 28, '1', '32')
        for flag in [['--tune', 'psnr'], ['--profile', 'main'], ['--qp', '28'], ['--keyint', '32'], ['--bframes', '0'],
                     ['--ref', '1'], ['--weightp', '0'], ['--ipratio', '1'], ['--pbratio', '1'], ['--threads', '1']]:
            index = options.index(flag[0])
            self.assertEqual(options[index:index + 2], flag)
        self.assertIn('--no-scenecut', options)

    def test_medium_anchors_keep_the_preset_defaults(self):
        self.assertEqual(reference.x264_options('medium', 22, 'default', 'default'), ['--preset', 'medium', '--crf', '22'])
        self.assertEqual(reference.x264_options('medium-psnr', 22, 'default', 'default'),
                         ['--preset', 'medium', '--tune', 'psnr', '--crf', '22'])
        with self.assertRaises(ValueError):
            reference.x264_options('fast', 22, '1', 'default')

    def test_each_gop_basis_gives_both_encoders_the_same_idr_interval(self):
        bins, path = pathlib.Path('/bin'), pathlib.Path('/w/x')
        for gop, native, medium in [('default', '250', None), ('32', '32', '32')]:
            with self.subTest(gop=gop):
                self.assertEqual(reference.command(bins, 'native-candidate', 'A', 22, '1', path, path, path, gop)[-2],
                                 native)
                matched = reference.x264_options('matched', 22, '1', gop)
                for flag in ('--keyint', '--min-keyint'):
                    self.assertEqual(matched[matched.index(flag) + 1], native)
                for anchor in ('medium', 'medium-psnr'):
                    options = reference.x264_options(anchor, 22, '1', gop)
                    self.assertNotIn('--min-keyint', options)
                    self.assertNotIn('--no-scenecut', options)
                    if medium is None:
                        self.assertNotIn('--keyint', options)
                    else:
                        self.assertEqual(options[options.index('--keyint') + 1], medium)

    def test_the_default_basis_is_the_cli_default_idr_interval(self):
        source = (SCRIPTS.parent / 'crates/coreav-transcode/src/native_h264.rs').read_text(encoding='utf-8')
        cli = re.search(r'DEFAULT_IDR_INTERVAL: NonZeroU32 = match NonZeroU32::new\((\d+)\)', source)
        self.assertEqual(int(cli.group(1)), reference.GOPS['default'][0])

    def test_one_thread_calls_are_pinned_and_default_calls_choose_their_own_count(self):
        bins, path = pathlib.Path('/bin'), pathlib.Path('/w/x')
        one = reference.command(bins, 'native-candidate', 'A', 22, '1', path, path, path, 'default')
        self.assertEqual(one[:3], ['taskset', '-c', '0'])
        self.assertEqual(one[-1], '1')
        default = reference.command(bins, 'native-candidate', 'A', 22, 'default', path, path, path, 'default')
        self.assertEqual(default[0], '/bin/native-candidate')
        self.assertEqual(default[-1], '0')
        x264 = reference.command(bins, 'x264-medium', 'B', 22, 'default', path, path, path, 'default')
        self.assertNotIn('--threads', x264)
        self.assertIn('368x800', x264)

    def test_the_crf_arm_runs_the_same_driver_at_the_same_number(self):
        bins, path = pathlib.Path('/bin'), pathlib.Path('/w/x')
        fixed = reference.command(bins, 'native-candidate', 'A', 28, 'default', path, path, path, 'default')
        crf = reference.command(bins, 'native-candidate-crf', 'A', 28, 'default', path, path, path, 'default')
        self.assertEqual((fixed[3], crf[3]), ('28', 'crf:28'))
        self.assertEqual(fixed[:3] + fixed[4:], crf[:3] + crf[4:])

    def test_the_driver_names_crf_in_its_usage_and_reads_it(self):
        driver = (SCRIPTS.parent / 'bench/h264-x264-reference/encode.rs').read_text(encoding='utf-8')
        self.assertIn('crf:', re.search(r'"(usage: .*)"', driver).group(1))
        self.assertRegex(driver, r'strip_prefix\("crf:"\) \{\s*Some\(crf\) => RateMode::Crf\(crf\.parse\(\)\?\)')
        with tempfile.TemporaryDirectory() as temp:
            for usage, takes in [('QP|crf:CRF FRAMES', True), ('QP FRAMES', False)]:
                path = pathlib.Path(temp) / 'driver'
                path.write_text(f"#!/bin/sh\necho 'Error: \"usage: x264_reference {usage}\"' >&2\nexit 1\n")
                path.chmod(0o755)
                self.assertIs(reference.takes_crf(path), takes)

    def test_the_driver_knows_the_path_of_a_reconstruction_nothing_reads(self):
        driver = (SCRIPTS.parent / 'bench/h264-x264-reference/encode.rs').read_text(encoding='utf-8')
        self.assertEqual(re.search(r'const UNREAD: &str = "(.*)";', driver).group(1), str(reference.UNREAD))

    def test_the_avx2_arm_runs_the_same_anchor_with_its_instruction_set_capped(self):
        bins, path = pathlib.Path('/bin'), pathlib.Path('/w/x')
        capped = reference.command(bins, 'x264-matched-avx2', 'A', 28, '1', path, path, path, 'default')
        plain = reference.command(bins, 'x264-matched', 'A', 28, '1', path, path, path, 'default')
        at = capped.index('--asm')
        self.assertEqual(capped[at + 1], reference.AVX2_ONLY)
        self.assertEqual(capped[:at] + capped[at + 2:], plain)


class Summary(unittest.TestCase):
    def test_x264_i_picture_positions_are_reported_per_input(self):
        results = synthetic()
        for c in results['quality']:
            if c['arm'] == 'x264-medium-psnr':
                c['i_positions'] = [0, 30] if c['input'] == 'D' and c['q'] == 22 else [0, 32]
        summary = reference.summarize(results)
        self.assertEqual(summary['x264_i_pictures'], {'x264-medium-psnr': {
            label: [[0, 30], [0, 32]] if label == 'D' else [[0, 32]] for label in reference.INPUTS}})
        self.assertIn('| x264-medium-psnr | 0,32 | 0,32 | 0,32 | 0,30 / 0,32 | 0,32 |', reference.markdown(summary))
        self.assertIn('IDR interval: native 250, x264 medium anchors default (250), matched 250.',
                      reference.markdown(summary))

    def test_bd_rate_is_positive_when_the_native_encoder_needs_more_bits(self):
        summary = reference.summarize(synthetic(native_rate=1.1))
        for key in ['x264-medium@1', 'x264-medium-psnr@default']:
            for plane in ('y', 'u', 'v', 'weighted'):
                self.assertAlmostEqual(summary['bd_rate'][key]['mean'][plane], 10.0, delta=0.05)
        for key in ['x264-matched@1', 'x264-medium-psnr@default']:
            self.assertAlmostEqual(summary['fixed_qp']['bd_rate'][key]['mean']['y'], 30.0, delta=0.15)
        self.assertEqual(summary['bd_anchor'], 'medium-psnr')
        self.assertEqual(summary['speed_anchor'], 'medium')

    def test_speed_is_the_mean_of_per_cell_median_ratios_without_warmups(self):
        summary = reference.summarize(synthetic(native_time=2.0))
        row = summary['speed']['x264-medium@1']
        self.assertAlmostEqual(row['wall'], 2.0, delta=0.02)
        self.assertEqual(row['cells'], len(reference.INPUTS) * len(reference.TIMING_QPS))
        self.assertAlmostEqual(summary['instructions']['x264-medium'], 2.0)
        self.assertAlmostEqual(summary['fixed_qp']['speed']['x264-medium@1']['wall'], 3.0, delta=0.03)
        self.assertAlmostEqual(summary['fixed_qp']['instructions']['x264-matched'], 6.0)
        self.assertAlmostEqual(summary['fixed_qp']['instructions']['x264-medium'], 4.0)
        self.assertIn('| x264-medium | 1 | 2.0', reference.markdown(summary))

    def test_every_figure_names_both_rate_modes_and_crf_on_both_sides_comes_first(self):
        results = synthetic()
        results['baseline'] = SHA
        for kind in ('quality', 'timing', 'instructions'):
            results[kind] += [dict(c, arm=c['arm'].replace('candidate', 'baseline')) for c in results[kind]
                              if c['arm'].startswith('native-')]
        summary = reference.summarize(results)
        self.assertEqual({key.split('@')[0] for key in summary['speed']},
                         {'x264-medium', 'x264-medium-psnr', 'x264-medium-avx2', 'native-baseline-crf'})
        self.assertEqual({key.split('@')[0] for key in summary['bd_rate']},
                         {'x264-medium', 'x264-medium-psnr', 'native-baseline-crf'})
        self.assertIn('native-baseline@1', summary['fixed_qp']['speed'])
        self.assertNotIn('native-baseline-crf@1', summary['fixed_qp']['speed'])
        modes = {}
        for line in reference.markdown(summary).splitlines():
            if line.startswith(('| x264-', '| native-')) and ' / ' in line:
                modes.setdefault(line.split(' | ')[0].strip('| ').split('@')[0], []).append(line.rsplit(' | ', 1)[1].strip(' |'))
        self.assertEqual({arm: sorted(set(found)) for arm, found in modes.items()}, {
            'x264-medium': ['CRF / CRF', 'fixed QP / CRF'], 'x264-medium-avx2': ['CRF / CRF', 'fixed QP / CRF'],
            'x264-medium-psnr': ['CRF / CRF', 'fixed QP / CRF'], 'x264-matched': ['fixed QP / fixed QP'],
            'x264-matched-avx2': ['fixed QP / fixed QP'], 'native-baseline-crf': ['CRF / CRF'],
            'native-baseline': ['fixed QP / fixed QP']})
        self.assertEqual(modes['x264-medium'][0], 'CRF / CRF')

    def test_a_baseline_without_crf_is_compared_at_fixed_qp_only(self):
        results = synthetic()
        results['baseline'] = SHA
        for kind in ('quality', 'timing', 'instructions'):
            results[kind] += [dict(c, arm='native-baseline') for c in results[kind] if c['arm'] == 'native-candidate']
        summary = reference.summarize(results)
        self.assertFalse([key for key in summary['speed'] if key.startswith('native-')])
        self.assertAlmostEqual(summary['fixed_qp']['speed']['native-baseline@1']['wall'], 1.0)

    def test_a_missing_arm_or_cell_stops_the_summary_and_is_named(self):
        for kind, arm, where in [
                ('quality', 'native-candidate-crf', 'E 22 1'), ('quality', 'native-candidate', 'E 22 1'),
                ('quality', 'x264-medium-psnr', 'E 22 1'), ('timing', 'native-candidate-crf', 'E 22 1'),
                ('timing', 'native-candidate', 'E 22 1'), ('timing', 'x264-medium', 'E 22 1'),
                ('timing', 'x264-medium-avx2', 'E 22 1'), ('instructions', 'native-candidate-crf', 'E 22'),
                ('instructions', 'native-candidate', 'E 22'), ('instructions', 'x264-medium', 'E 22')]:
            for gone in ('E', 'ABCDE'):
                with self.subTest(kind=kind, arm=arm, gone=gone):
                    results = synthetic()
                    results[kind] = [c for c in results[kind] if not (c['arm'] == arm and c['input'] in gone)]
                    with self.assertRaisesRegex(RuntimeError, f"no {kind.removesuffix('s')} result for {arm} {where.replace('E', gone[0])}"):
                        reference.summarize(results)
        results = synthetic()
        results['timing'] = [c for c in results['timing'] if (c['arm'], c['input'], c['q'], c['threads'])
                             != ('native-candidate-crf', 'C', 28, 'default')]
        with self.assertRaisesRegex(RuntimeError, 'no timing result for native-candidate-crf C 28 default$'):
            reference.summarize(results)

    def test_a_declared_baseline_without_results_stops_the_summary(self):
        results = synthetic()
        results['baseline'] = SHA
        with self.assertRaisesRegex(RuntimeError, 'no quality result for native-baseline A 22 1'):
            reference.summarize(results)
        results['quality'] += [dict(c, arm='native-baseline') for c in results['quality'] if c['arm'] == 'native-candidate']
        with self.assertRaisesRegex(RuntimeError, 'no timing result for native-baseline A 22 1'):
            reference.summarize(results)

    def test_a_run_without_a_profile_has_no_instruction_figures(self):
        results = synthetic()
        del results['instructions']
        summary = reference.summarize(results)
        self.assertEqual((summary['instructions'], summary['fixed_qp']['instructions']), ({}, {}))

    def test_a_warmup_never_counts(self):
        results = synthetic()
        for c in results['timing']:
            if c['arm'] == 'native-candidate-crf':
                c['wall'] = 100.0 if c['warmup'] else 1.0
        for label in reference.INPUTS:
            for q in reference.TIMING_QPS:
                calls = [c for c in results['timing'] if (c['input'], c['q'], c['threads'], c['arm'], c['warmup'])
                         == (label, q, '1', 'native-candidate-crf', False)]
                for c in calls[3:]:
                    c['wall'] = 9.0
        row = reference.summarize(results)['speed']
        self.assertAlmostEqual(row['x264-medium@1']['wall'], row['x264-medium@default']['wall'])

    def test_bd_rate_at_default_threads_reads_the_stream_of_that_thread_count(self):
        results = synthetic(native_rate=1.1)
        for c in results['quality']:
            if c['arm'].startswith('x264-') and c['threads'] == 'default':
                c['bytes'] *= 2
        rows = reference.summarize(results)['bd_rate']
        self.assertAlmostEqual(rows['x264-medium@1']['mean']['y'], 10.0, delta=0.05)
        self.assertAlmostEqual(rows['x264-medium@default']['mean']['y'], -45.0, delta=0.05)

    def test_curves_without_a_common_quality_leave_the_mean_undefined(self):
        results = synthetic()
        for c in results['quality']:
            if c['input'] == 'C' and c['arm'] == 'x264-matched':
                c['planes'] = {p: dict(sse=1, psnr=v['psnr'] + 40) for p, v in c['planes'].items()}
        row = reference.summarize(results)['fixed_qp']['bd_rate']['x264-matched@1']
        self.assertIsNone(row['C']['y'])
        self.assertIsNone(row['mean']['y'])


class Admission(unittest.TestCase):
    def test_results_bind_the_full_candidate_and_completion(self):
        with tempfile.TemporaryDirectory() as temp:
            path = pathlib.Path(temp) / 'results.json'
            path.write_text(json.dumps(dict(candidate=SHA, complete=True)))
            reference.check_result(argparse.Namespace(results=path, expected_candidate=SHA))
            for content, expected in [(dict(candidate=SHA, complete=False), SHA),
                                      (dict(candidate='0' * 40, complete=True), SHA),
                                      (dict(candidate=SHA, complete=True), SHA[:8])]:
                path.write_text(json.dumps(content))
                with self.assertRaises(SystemExit):
                    reference.check_result(argparse.Namespace(results=path, expected_candidate=expected))

    def test_measure_rejects_abbreviated_commits_before_any_work(self):
        args = argparse.Namespace(candidate=SHA[:12], baseline=None, out=pathlib.Path('/nonexistent/out'))
        with self.assertRaises(SystemExit):
            reference.measure(args)

    def test_credentials_end_before_candidate_code_and_admission_precedes_the_build(self):
        workflow = WORKFLOW.read_text(encoding='utf-8')
        validation = workflow.index('Reject malformed commit identities')
        admission = workflow.index("Admit only commits on this repository's branches")
        candidate = workflow.index('path: candidate')
        self.assertLess(validation, workflow.index('secrets.'))
        self.assertLess(workflow.rindex('secrets.'), candidate)
        self.assertLess(candidate, admission)
        self.assertLess(admission, workflow.index('cargo build'))
        self.assertIn('branch -r --contains', workflow[admission:workflow.index('cargo build')])

class MeasurementBoundaries(unittest.TestCase):
    """Each call must write its own outputs before any arm earns quality, timing or instruction credit."""

    def setUp(self):
        self.work = pathlib.Path(self.enterContext(tempfile.TemporaryDirectory()))
        self.bins = self.work / 'bin'
        self.args = argparse.Namespace(bin=self.bins, work=self.work, out=self.work / 'out', candidate=SHA,
                                       baseline=None, seed=0, profile=False, gop='default')
        self.source = self.work / 'A.yuv'
        self.source.write_bytes((bytes([16]) * 256 + bytes([128]) * 128) * reference.FRAMES)
        self.enterContext(mock.patch.multiple(reference, INPUTS={'A': ('', '', 16, 16, '')}, QUALITY_QPS=(22,),
                                              TIMING_QPS=(22,), ANCHORS=(), CRF_ANCHORS=(), TIMED_X264=()))
        self.enterContext(mock.patch.object(reference, 'plane_errors',
                                            return_value={p: dict(sse=0, psnr=None) for p in 'yuv'}))
        self.enterContext(mock.patch.object(reference, 'host', return_value=dict(cpu='test', logical_cpus=2)))
        self.real_timing = reference.timing
        self.timing = self.enterContext(mock.patch.object(reference, 'timing', side_effect=self.timed))
        self.enterContext(mock.patch.object(reference.subprocess, 'run', side_effect=self.oracle))
        self.missing = set()
        self.usage = self.baseline_usage = 'usage: QP|crf:CRF'

    def timed(self, bins, work, natives, cells, seed, gop):
        return [dict(input='A', q=22, arm=arm, threads=threads, warmup=False, wall=1.0, stream_matches=True)
                for arm in natives for threads in reference.THREADS]

    def oracle(self, argv, *args, **kwargs):
        if argv[-1] == '--version':
            return subprocess.CompletedProcess(argv, 0, stdout='x264 test\n')
        if len(argv) == 1:
            usage = self.usage if argv[0].endswith('native-candidate') else self.baseline_usage
            return subprocess.CompletedProcess(argv, 1, stderr=usage)
        stream = pathlib.Path(argv[argv.index('-i') + 1])
        if not stream.is_file():
            raise subprocess.CalledProcessError(1, argv)
        shutil.copyfile(self.source, argv[-1])
        return subprocess.CompletedProcess(argv, 0)

    def encode(self, argv, timeout=900):
        stream, recon, threads = pathlib.Path(argv[-4]), pathlib.Path(argv[-3]), argv[-1]
        if (threads, 'stream') not in self.missing:
            stream.write_bytes(b'stream')
        if (threads, 'recon') not in self.missing:
            shutil.copyfile(self.source, recon)
        return dict(wall=1.0, cpu=1.0, stdout='1.0', stderr='')

    def measure(self):
        with mock.patch.object(reference, 'run', side_effect=self.encode), contextlib.redirect_stdout(io.StringIO()):
            reference.measure(self.args)

    def test_a_call_that_writes_no_stream_or_reconstruction_stops_before_timing(self):
        self.measure()
        self.timing.assert_called_once()
        for threads in ('1', '0'):
            for output in ('stream', 'recon'):
                with self.subTest(threads=threads, output=output):
                    self.timing.reset_mock()
                    self.missing = {(threads, output)}
                    with self.assertRaisesRegex(RuntimeError, 'wrote no'):
                        self.measure()
                    self.timing.assert_not_called()

    def test_both_rate_modes_are_measured_and_a_candidate_without_crf_is_refused(self):
        self.measure()
        self.assertEqual(self.timing.call_args.args[2], ['native-candidate-crf', 'native-candidate'])
        self.usage = 'usage: QP'
        self.timing.reset_mock()
        with self.assertRaisesRegex(SystemExit, 'without CRF'):
            self.measure()
        self.timing.assert_not_called()

    def test_a_baseline_runs_at_a_crf_only_when_its_driver_takes_one(self):
        self.args.baseline = SHA
        candidate = ['native-candidate-crf', 'native-candidate']
        self.measure()
        self.assertEqual(self.timing.call_args.args[2], [*candidate, 'native-baseline-crf', 'native-baseline'])
        self.baseline_usage = 'usage: QP'
        self.measure()
        self.assertEqual(self.timing.call_args.args[2], [*candidate, 'native-baseline'])

    def test_a_stream_that_changes_with_the_worker_count_stops_every_native_arm(self):
        encode = self.encode
        for quality in ('crf:22', '22'):
            def changed(argv, timeout=900):
                call = encode(argv, timeout)
                if quality in argv and argv[-1] == '0':
                    pathlib.Path(argv[-4]).write_bytes(b'other')
                return call
            with self.subTest(quality=quality), mock.patch.object(self, 'encode', changed), \
                    self.assertRaisesRegex(SystemExit, 'failed verification in 1 cells'):
                self.measure()
            self.timing.assert_not_called()

    def test_only_quality_calls_ask_for_the_reconstruction(self):
        asked = []

        def encode(argv, timeout=900):
            asked.append(argv[-3])
            return self.encode(argv, timeout)

        good = hashlib.sha256(b'stream').hexdigest()
        cells = [dict(input=label, q=q, arm='native-candidate', threads=t, stream=good)
                 for label in reference.INPUTS for q in reference.TIMING_QPS for t in reference.THREADS]
        (self.work / 'scratch').mkdir()
        with mock.patch.object(reference, 'run', side_effect=encode), mock.patch.object(reference, 'TIMED_X264', ()), \
                mock.patch.object(reference, 'ANCHORS', ()), contextlib.redirect_stdout(io.StringIO()):
            self.real_timing(self.bins, self.work, ['native-candidate'], cells, 0, 'default')
            self.assertEqual(set(asked), {str(reference.UNREAD)})
            asked.clear()
            reference.quality(self.bins, self.work, ['native-candidate'], 'default')
        self.assertEqual({pathlib.Path(path).name for path in asked}, {'q.rec'})

    def test_a_timed_call_that_writes_no_stream_stops_the_run(self):
        cells = [dict(input='A', q=22, arm='native-candidate', threads=t, stream=reference.digest(self.source))
                 for t in reference.THREADS]
        (self.work / 'scratch').mkdir()
        shutil.copyfile(self.source, self.work / 'scratch' / 't.h264')
        self.missing = {('1', 'stream')}
        with mock.patch.object(reference, 'run', side_effect=self.encode), self.assertRaisesRegex(RuntimeError, 'wrote no'):
            self.real_timing(self.bins, self.work, ['native-candidate'], cells, 0, 'default')

    def test_profile_keeps_a_count_only_for_a_fresh_stream_its_arm_writes_outside_valgrind(self):
        (self.work / 'scratch').mkdir()
        good = reference.digest(self.source)
        cells = [dict(input='A', q=22, arm='native-candidate', threads='1', stream=good)]
        calls = [dict(input='A', q=22, arm=f'x264-{a}-avx2', threads='1', stream=good) for a in ('matched', 'medium')]
        calls += [dict(input='A', q=22, arm=f'x264-{a}', threads='1', stream='full instruction set') for a in ('matched', 'medium')]
        profiled = []

        def writes(content):
            def call(argv, timeout=900):
                profiled.append(argv)
                stream = pathlib.Path(argv[argv.index('-o') + 1] if '-o' in argv else argv[-4])
                if content is not None:
                    stream.write_bytes(content)
                record = argv[3].removeprefix('--callgrind-out-file=')
                if record != os.devnull:
                    pathlib.Path(record).write_bytes(b'')
                return dict(wall=1.0, cpu=1.0, stdout='', stderr='==1== Collected : 100\n')
            return call

        stale = self.work / 'scratch' / 'p.h264'
        for content, error in [(None, 'wrote no'), (b'other', 'differs')]:
            with self.subTest(content=content):
                shutil.copyfile(self.source, stale)
                with mock.patch.object(reference, 'run', side_effect=writes(content)), \
                        self.assertRaisesRegex(RuntimeError, error), contextlib.redirect_stdout(io.StringIO()):
                    reference.profile(self.bins, self.work, [], self.args.out, cells, calls, 'default')
        profiled.clear()
        with mock.patch.object(reference, 'run', side_effect=writes(self.source.read_bytes())), \
                mock.patch.object(reference.subprocess, 'run', return_value=subprocess.CompletedProcess([], 0, stdout='')), \
                contextlib.redirect_stdout(io.StringIO()):
            rows = reference.profile(self.bins, self.work, ['native-candidate'], self.args.out, cells, calls, 'default')
        self.assertEqual([(r['arm'], r['instructions']) for r in rows],
                         [('native-candidate', 100), ('x264-matched', 100), ('x264-medium', 100)])
        self.assertEqual([argv[argv.index('--asm') + 1] for argv in profiled[1:]], [reference.AVX2_ONLY] * 2)

    def test_the_oracle_decode_refuses_conversion_and_frame_changes(self):
        argv = reference.decode_command('ffmpeg', 's.h264', 'd.yuv')
        self.assertEqual(argv[argv.index('-pix_fmt') + 1], '+yuv420p')
        self.assertEqual(argv[argv.index('-fps_mode') + 1], 'passthrough')
        self.assertIn('-xerror', argv)
        self.assertEqual(argv[argv.index('-err_detect') + 1], 'explode')


@unittest.skipUnless(ORACLE, 'H264_X264_REFERENCE_ORACLE names no pinned FFmpeg directory')
class OracleDecode(unittest.TestCase):
    def decode(self, pix_fmt):
        ffmpeg = pathlib.Path(ORACLE) / 'ffmpeg'
        with tempfile.TemporaryDirectory() as temp:
            temp = pathlib.Path(temp)
            source, stream = temp / 'source.yuv', temp / 'stream.h264'
            source.write_bytes((bytes([16]) * 256 + bytes([128]) * 128) * 4)
            subprocess.run([str(ffmpeg), '-nostdin', '-v', 'error', '-f', 'rawvideo', '-pix_fmt', 'yuv420p',
                            '-s', '16x16', '-r', '30', '-i', str(source), '-c:v', 'libx264', '-threads', '1',
                            '-pix_fmt', pix_fmt, str(stream)], check=True)
            decoded = temp / 'decoded.yuv'
            call = subprocess.run(reference.decode_command(ffmpeg, stream, decoded), capture_output=True)
            return call.returncode, decoded.stat().st_size if decoded.exists() else 0

    def test_a_420_stream_decodes_to_every_picture(self):
        self.assertEqual(self.decode('yuv420p'), (0, 4 * 384))

    def test_a_valid_444_stream_is_refused_instead_of_converted(self):
        self.assertNotEqual(self.decode('yuv444p')[0], 0)

    def test_i_positions_are_presented_positions_including_a_scene_cut(self):
        ffmpeg, ffprobe = pathlib.Path(ORACLE) / 'ffmpeg', pathlib.Path(ORACLE) / 'ffprobe'
        with tempfile.TemporaryDirectory() as temp:
            stream = pathlib.Path(temp) / 'cut.h264'
            subprocess.run([ffmpeg, '-v', 'error', '-f', 'lavfi', '-i',
                            'testsrc2=s=128x128:r=30:d=1[a];color=white:s=128x128:r=30:d=1[b];[a][b]concat=n=2:v=1:a=0',
                            '-c:v', 'libx264', '-threads', '1', '-preset', 'medium', '-crf', '22', '-g', '32',
                            '-f', 'h264', stream], check=True)
            positions = reference.i_positions(ffprobe, stream)
        self.assertEqual(positions[:2], [0, 30])
        self.assertNotIn(32, positions)


if __name__ == '__main__':
    unittest.main()
