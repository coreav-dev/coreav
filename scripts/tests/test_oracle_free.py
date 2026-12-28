import json
from pathlib import Path
import re
import sys
import unittest

ROOT = Path(__file__).resolve().parents[2]
sys.path.insert(0, str(ROOT / 'scripts'))
import oracle_free


class ExplicitSelection(unittest.TestCase):
    def test_roster_names_only_real_tests_not_helpers(self):
        roster = json.loads((ROOT / 'test-support/oracle-dependent.json').read_text())
        for file, names in roster.items():
            source = (ROOT / file).read_text()
            tests = set(re.findall(r'#\[test\](?:\s*#\[[^\]]+\])*\s*fn\s+(\w+)', source))
            if file.endswith('/sandboxed.rs'):
                tests = {'real encoders through the launcher'}
            for name in names:
                self.assertIn(name.rsplit('::', 1)[-1], tests, (file, name))

    def test_filter_is_explicit_and_exact_without_excluding_mock_helpers(self):
        args = oracle_free.command(['cargo', 'test', '--workspace'])
        self.assertIn('--exact', args)
        self.assertNotIn('ffmpeg', args)
        self.assertIn('convert::oracle::sample_conversion_is_exact_against_the_pinned_oracle', args)
        self.assertIn('--skip', args)
        with self.assertRaises(ValueError):
            oracle_free.command(['cargo', 'check'])

    def test_input_seek_oracle_tests_are_excluded_on_unregistered_platforms(self):
        source = (ROOT / 'crates/coreav-cli/tests/ffmpeg_input_seek.rs').read_text()
        names = re.findall(r'#\[test\]\s*fn\s+(\w+)', source)
        self.assertTrue(names)
        args = oracle_free.command(['cargo', 'test', '-p', 'coreav-cli',
                                    '--test', 'ffmpeg_input_seek'])
        skipped = {args[i + 1] for i, arg in enumerate(args[:-1]) if arg == '--skip'}
        for name in names:
            self.assertIn(name, skipped, 'Register the oracle test in test-support/oracle-dependent.json')

    def test_audio_options_fixture_tests_are_excluded_on_unregistered_platforms(self):
        source = (ROOT / 'crates/coreav-cli/tests/ffmpeg_audio_options.rs').read_text()
        names = re.findall(r'#\[test\]\s*fn\s+(\w+)', source)
        self.assertTrue(names)
        args = oracle_free.command(['cargo', 'test', '-p', 'coreav-cli',
                                    '--test', 'ffmpeg_audio_options'])
        skipped = {args[i + 1] for i, arg in enumerate(args[:-1]) if arg == '--skip'}
        for name in names:
            self.assertIn(name, skipped, 'Register the oracle test in test-support/oracle-dependent.json')

    def test_audio_gap_tests_are_excluded_on_unregistered_platforms(self):
        source = (ROOT / 'crates/coreav-cli/tests/ffmpeg_audio_gaps.rs').read_text()
        names = re.findall(r'#\[test\]\s*fn\s+(\w+)', source)
        self.assertTrue(names)
        args = oracle_free.command(['cargo', 'test', '-p', 'coreav-cli',
                                    '--test', 'ffmpeg_audio_gaps'])
        skipped = {args[i + 1] for i, arg in enumerate(args[:-1]) if arg == '--skip'}
        for name in names:
            self.assertIn(name, skipped, 'Register the oracle test in test-support/oracle-dependent.json')

    def test_late_audio_tests_are_excluded_on_unregistered_platforms(self):
        source = (ROOT / 'crates/coreav-cli/tests/ffmpeg_late_audio.rs').read_text()
        names = re.findall(r'#\[test\]\s*fn\s+(\w+)', source)
        self.assertTrue(names)
        args = oracle_free.command(['cargo', 'test', '-p', 'coreav-cli',
                                    '--test', 'ffmpeg_late_audio'])
        skipped = {args[i + 1] for i, arg in enumerate(args[:-1]) if arg == '--skip'}
        for name in names:
            self.assertIn(name, skipped, 'Register the oracle test in test-support/oracle-dependent.json')

    def test_opus_output_tests_are_excluded_on_unregistered_platforms(self):
        for test in ['ffmpeg_ogg', 'ffmpeg_opus_matroska']:
            source = (ROOT / f'crates/coreav-cli/tests/{test}.rs').read_text()
            names = re.findall(r'#\[test\]\s*fn\s+(\w+)', source)
            self.assertTrue(names)
            args = oracle_free.command(['cargo', 'test', '-p', 'coreav-cli', '--test', test])
            skipped = {args[i + 1] for i, arg in enumerate(args[:-1]) if arg == '--skip'}
            for name in names:
                self.assertIn(name, skipped, 'Register the oracle test in test-support/oracle-dependent.json')

    def test_several_input_tests_are_excluded_on_unregistered_platforms(self):
        source = (ROOT / 'crates/coreav-cli/tests/ffmpeg_inputs.rs').read_text()
        names = re.findall(r'#\[test\]\s*fn\s+(\w+)', source)
        self.assertTrue(names)
        args = oracle_free.command(['cargo', 'test', '-p', 'coreav-cli',
                                    '--test', 'ffmpeg_inputs'])
        skipped = {args[i + 1] for i, arg in enumerate(args[:-1]) if arg == '--skip'}
        for name in names:
            self.assertIn(name, skipped, 'Register the oracle test in test-support/oracle-dependent.json')

    def test_copied_video_tests_are_excluded_on_unregistered_platforms(self):
        source = (ROOT / 'crates/coreav-cli/tests/ffmpeg_copied_video.rs').read_text()
        names = re.findall(r'#\[test\]\s*fn\s+(\w+)', source)
        self.assertTrue(names)
        args = oracle_free.command(['cargo', 'test', '-p', 'coreav-cli',
                                    '--test', 'ffmpeg_copied_video'])
        skipped = {args[i + 1] for i, arg in enumerate(args[:-1]) if arg == '--skip'}
        for name in names:
            self.assertIn(name, skipped, 'Register the oracle test in test-support/oracle-dependent.json')

    def test_strict_tests_are_excluded_on_unregistered_platforms(self):
        source = (ROOT / 'crates/coreav-cli/tests/ffmpeg_strict.rs').read_text()
        names = re.findall(r'#\[test\]\s*fn\s+(\w+)', source)
        self.assertTrue(names)
        args = oracle_free.command(['cargo', 'test', '-p', 'coreav-cli',
                                    '--test', 'ffmpeg_strict'])
        skipped = {args[i + 1] for i, arg in enumerate(args[:-1]) if arg == '--skip'}
        for name in names:
            self.assertIn(name, skipped, 'Register the oracle test in test-support/oracle-dependent.json')

    def test_encode_limit_fixture_tests_are_excluded_on_unregistered_platforms(self):
        for target in ('ffmpeg_encode_limits', 'ffmpeg_flv', 'ffmpeg_mp3_mp4', 'ffmpeg_mp3_pipe', 'ffmpeg_pcm_mp4_video',
                       'ffmpeg_encode_seek', 'ffmpeg_several_outputs', 'ffmpeg_gop', 'ffmpeg_hls', 'ffmpeg_null',
                       'ffmpeg_matroska_rate', 'ffmpeg_chapters'):
            source = (ROOT / f'crates/coreav-cli/tests/{target}.rs').read_text()
            names = re.findall(r'#\[test\]\s*fn\s+(\w+)', source)
            self.assertTrue(names)
            args = oracle_free.command(['cargo', 'test', '-p', 'coreav-cli', '--test', target])
            skipped = {args[i + 1] for i, arg in enumerate(args[:-1]) if arg == '--skip'}
            for name in names:
                self.assertIn(name, skipped, 'Register the oracle test in test-support/oracle-dependent.json')


if __name__ == '__main__':
    unittest.main()
