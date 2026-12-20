import argparse
import json
import pathlib
import sys
import tempfile
import unittest

SCRIPTS = pathlib.Path(__file__).resolve().parents[1]
sys.path.insert(0, str(SCRIPTS))
import h264_x264_reference as reference

WORKFLOW = SCRIPTS.parent / '.github/workflows/h264-x264-reference.yml'
SHA = 'b4c5f4dcd9b30cc3f2e6c5f3d21fc4bfa747e82a'


def cell(label, q, arm, threads, rate, psnr):
    planes = {p: dict(sse=1, psnr=psnr) for p in 'yuv'}
    return dict(input=label, q=q, arm=arm, threads=threads, bytes=rate, stream=f'{arm}{label}{q}{threads}',
                decoded='d', planes=planes)


def synthetic(native_rate=1.1, native_time=2.0):
    quality, timing, counts = [], [], []
    for label in reference.INPUTS:
        for q in reference.QUALITY_QPS:
            rate = 1000 * 2 ** ((40 - q) / 6)
            psnr = 60 - 0.5 * q
            for threads in reference.THREADS:
                quality.append(cell(label, q, 'native-candidate', threads, round(rate * native_rate), psnr))
                for anchor in reference.ANCHORS:
                    quality.append(cell(label, q, f'x264-{anchor}', threads, round(rate), psnr))
        for q in reference.TIMING_QPS:
            for threads in reference.THREADS:
                for round_ in range(reference.RETAINED + 1):
                    for arm, seconds in [('native-candidate', native_time), *((f'x264-{a}', 1.0) for a in reference.TIMED_X264)]:
                        timing.append(dict(input=label, q=q, arm=arm, threads=threads, warmup=round_ == 0,
                                           wall=seconds * (1 + 0.01 * round_) + (5.0 if round_ == 0 else 0), cpu=seconds, encode=seconds, stream_matches=True))
            counts += [dict(input=label, q=q, arm='native-candidate', instructions=300),
                       dict(input=label, q=q, arm='x264-matched', instructions=100),
                       dict(input=label, q=q, arm='x264-medium', instructions=150)]
    return dict(candidate=SHA, baseline=None, host=dict(cpu='test', logical_cpus=4), quality=quality, timing=timing,
                instructions=counts, complete=True)


class X264Commands(unittest.TestCase):
    def test_matched_anchor_pins_the_native_coding_constraints(self):
        options = reference.x264_options('matched', 28, '1')
        for flag in [['--tune', 'psnr'], ['--profile', 'baseline'], ['--qp', '28'], ['--keyint', '32'], ['--bframes', '0'],
                     ['--ref', '1'], ['--weightp', '0'], ['--ipratio', '1'], ['--pbratio', '1'], ['--threads', '1']]:
            index = options.index(flag[0])
            self.assertEqual(options[index:index + 2], flag)
        self.assertIn('--no-scenecut', options)

    def test_medium_anchors_keep_the_preset_defaults(self):
        self.assertEqual(reference.x264_options('medium', 22, 'default'), ['--preset', 'medium', '--crf', '22'])
        self.assertEqual(reference.x264_options('medium-psnr', 22, 'default'),
                         ['--preset', 'medium', '--tune', 'psnr', '--crf', '22'])
        with self.assertRaises(ValueError):
            reference.x264_options('fast', 22, '1')

    def test_one_thread_calls_are_pinned_and_default_calls_choose_their_own_count(self):
        bins, path = pathlib.Path('/bin'), pathlib.Path('/w/x')
        one = reference.command(bins, 'native-candidate', 'A', 22, '1', path, path, path)
        self.assertEqual(one[:3], ['taskset', '-c', '0'])
        self.assertEqual(one[-1], '1')
        default = reference.command(bins, 'native-candidate', 'A', 22, 'default', path, path, path)
        self.assertEqual(default[0], '/bin/native-candidate')
        self.assertEqual(default[-1], '0')
        x264 = reference.command(bins, 'x264-medium', 'B', 22, 'default', path, path, path)
        self.assertNotIn('--threads', x264)
        self.assertIn('368x800', x264)

    def test_the_avx2_arm_runs_the_same_anchor_with_its_instruction_set_capped(self):
        bins, path = pathlib.Path('/bin'), pathlib.Path('/w/x')
        capped = reference.command(bins, 'x264-matched-avx2', 'A', 28, '1', path, path, path)
        plain = reference.command(bins, 'x264-matched', 'A', 28, '1', path, path, path)
        at = capped.index('--asm')
        self.assertEqual(capped[at + 1], reference.AVX2_ONLY)
        self.assertEqual(capped[:at] + capped[at + 2:], plain)


class Summary(unittest.TestCase):
    def test_bd_rate_is_positive_when_the_native_encoder_needs_more_bits(self):
        summary = reference.summarize(synthetic(native_rate=1.1))
        for key in ['x264-matched@1', 'x264-medium-psnr@default']:
            for plane in ('y', 'u', 'v', 'weighted'):
                self.assertAlmostEqual(summary['bd_rate'][key]['mean'][plane], 10.0, delta=0.05)
        self.assertEqual(summary['bd_anchor'], 'medium-psnr')
        self.assertEqual(summary['speed_anchor'], 'medium')

    def test_speed_is_the_mean_of_per_cell_median_ratios_without_warmups(self):
        summary = reference.summarize(synthetic(native_time=2.0))
        row = summary['speed']['x264-medium@1']
        self.assertAlmostEqual(row['wall'], 2.0, delta=0.02)
        self.assertEqual(row['cells'], len(reference.INPUTS) * len(reference.TIMING_QPS))
        self.assertAlmostEqual(summary['instructions']['x264-matched'], 3.0)
        self.assertAlmostEqual(summary['instructions']['x264-medium'], 2.0)
        self.assertIn('| x264-medium | 1 | 2.0', reference.markdown(summary))

    def test_missing_quality_points_leave_the_mean_undefined(self):
        results = synthetic()
        results['quality'] = [c for c in results['quality'] if not (c['input'] == 'C' and c['q'] == 40)]
        row = reference.summarize(results)['bd_rate']['x264-matched@1']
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

    def test_candidates_are_validated_and_admitted_before_build_or_credentials(self):
        workflow = WORKFLOW.read_text(encoding='utf-8')
        validation = workflow.index('Reject malformed commit identities')
        admission = workflow.index("Admit only commits on this repository's branches")
        self.assertLess(validation, workflow.index('path: candidate'))
        self.assertLess(workflow.index('path: candidate'), admission)
        self.assertLess(admission, workflow.index('cargo build'))
        self.assertLess(admission, workflow.index('secrets.'))
        self.assertIn('branch -r --contains', workflow[admission:workflow.index('cargo build')])


if __name__ == '__main__':
    unittest.main()
