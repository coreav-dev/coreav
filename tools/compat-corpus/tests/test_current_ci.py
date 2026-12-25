import collections
import hashlib
import json
import os
import pathlib
import shutil
import struct
import sys
import tempfile
import types
import unittest
from unittest import mock
import wave
import zlib

ROOT = pathlib.Path(__file__).resolve().parents[3]
HERE = ROOT / 'tools' / 'compat-corpus'
sys.path.insert(0, str(HERE))
import current_ci
import decoded_output


class CurrentPolicy(unittest.TestCase):
    def run_policy(self, code, stdout=b'', stderr=b'', result=('verified', 'exact'), event=None, modify=False):
        row = {'tool': 'ffmpeg', 'label': 'out-of-scope',
               'args': ['-i', 'INPUT', '-f', 's16le', '-acodec', 'pcm_s16le', 'OUTPUT']}
        legacy = types.SimpleNamespace(load_commands=lambda: [row], ENV={}, HELP_QUERIES=[])
        records, failures = [], []
        def invoke(argv, env, cwd):
            if modify:
                pathlib.Path(argv[argv.index('-i') + 1]).write_bytes(b'changed')
            if event is not None:
                pathlib.Path(env['COREAV_FALLBACK_LOG']).write_text(json.dumps(event) + '\n')
            if code == 0:
                (cwd / 'output.mp4').write_bytes(b'not enough to prove an output')
            return code, stdout, stderr
        with tempfile.TemporaryDirectory() as tmp, \
                mock.patch.object(decoded_output, 'invoke', side_effect=invoke), \
                mock.patch.object(current_ci, 'verify', return_value=result) as verify:
            fixture = pathlib.Path(tmp) / 'fixture.wav'
            fixture.write_bytes(b'unchanged input')
            current_ci.refusals(legacy, types.SimpleNamespace(coreav='stand-in'), [fixture],
                                collections.Counter(), failures, records, 'ffmpeg', 'ffprobe')
            self.assertEqual(fixture.read_bytes(), b'unchanged input')
        return records[0], failures, verify.call_count

    def test_clean_refusal_and_verified_success_pass_on_either_side_of_a_feature_merge(self):
        for code, err, status in ((1, b'rejected', 'refused'), (2, b'usage', 'refused'),
                                  (4, b'unsupported', 'refused'), (0, b'', 'verified')):
            record, failures, calls = self.run_policy(code, stderr=err)
            self.assertEqual(record['status'], status)
            self.assertEqual(failures, [])
            self.assertEqual(calls, int(code == 0))

    def test_a_wrong_output_success_fails(self):
        record, failures, _ = self.run_policy(0, result=('failed', 'decoded samples'))
        self.assertEqual(record['status'], 'failed')
        self.assertEqual(len(failures), 1)

    def test_an_unverified_success_never_counts(self):
        record, failures, _ = self.run_policy(0, result=('unverified', 'no_oracle: PNG/BMP colour conversion'))
        self.assertEqual(record['status'], 'unverified')
        self.assertEqual(len(failures), 1)

    def test_crashes_and_timeouts_do_not_become_refusals(self):
        for code in (-11, -6, 3, 101, 134, 139, None):
            record, failures, calls = self.run_policy(code, stderr=b'a diagnostic')
            self.assertEqual(record['status'], 'failed')
            self.assertEqual(len(failures), 1)
            self.assertEqual(calls, 0)

    def test_empty_error_is_not_a_clean_refusal(self):
        self.assertEqual(self.run_policy(4)[0]['status'], 'failed')

    def test_input_mutation_fails_and_cannot_modify_the_fixture(self):
        record, failures, calls = self.run_policy(4, stderr=b'unsupported', modify=True)
        self.assertEqual(record['reason'], 'modified input')
        self.assertEqual(len(failures), 1)
        self.assertEqual(calls, 0)

    def test_refusal_logs_are_allowed_but_fallback_and_success_logs_are_not(self):
        refusal = {'ran': None, 'reason': 'unsupported'}
        self.assertEqual(self.run_policy(4, stderr=b'unsupported', event=refusal)[0]['status'], 'refused')
        self.assertEqual(self.run_policy(4, stderr=b'unsupported', event={'ran': 'ffmpeg'})[0]['status'], 'failed')
        self.assertEqual(self.run_policy(0, event=refusal)[0]['status'], 'failed')

    def test_a_baseline_cannot_hide_a_current_policy_failure(self):
        with tempfile.TemporaryDirectory() as tmp:
            report = pathlib.Path(tmp) / 'report.json'
            def commands(opts):
                counts, failures = legacy.ffmpeg_refusals(opts, [], collections.Counter(), [])
                report.write_text(json.dumps({'B1 ffmpeg': dict(counts), 'failures': failures}))
                return 0
            legacy = types.SimpleNamespace(cmd_commands=commands, ENV={'PATH': '/usr/bin'})
            real_which = shutil.which
            def refusals(*args):
                args[5].append({'status': 'unverified'})
                return collections.Counter(fail=1), []
            pair = current_ci.test_oracle.Oracle(pathlib.Path('/qualified/ffmpeg'), pathlib.Path('/qualified/ffprobe'))
            with mock.patch.object(sys, 'argv', ['current_ci.py', 'commands', '--coreav', 'candidate',
                                                '--report', str(report), '--baseline', 'baseline.json']), \
                    mock.patch.object(current_ci, 'reporter', return_value=legacy), \
                    mock.patch.object(current_ci, 'refusals', side_effect=refusals) as checked, \
                    mock.patch.object(current_ci.shutil, 'which',
                                      side_effect=lambda n, path=None: real_which(n, path=path) if path else '/oracle/' + n), \
                    mock.patch.object(current_ci.test_oracle, 'require', return_value=pair) as qualify:
                pair = current_ci.test_oracle.Oracle(pathlib.Path(tmp) / 'ffmpeg', pathlib.Path(tmp) / 'ffprobe')
                for program in (pair.ffmpeg, pair.ffprobe):
                    program.write_text('#!/bin/sh\n')
                    program.chmod(0o755)
                qualify.return_value = pair
                self.assertEqual(current_ci.main(), 1)
                qualify.assert_called_once()
                self.assertEqual(checked.call_args.args[-2:], (str(pair.ffmpeg), str(pair.ffprobe)))
                self.assertEqual(legacy.ENV['PATH'].split(os.pathsep)[0], tmp)

    def test_a_path_that_does_not_reach_the_returned_probe_is_rejected(self):
        legacy = types.SimpleNamespace(cmd_commands=mock.Mock(), ENV={'PATH': '/usr/bin'})
        pair = current_ci.test_oracle.Oracle(pathlib.Path('/qualified/ffmpeg'), pathlib.Path('/qualified/ffprobe'))
        with mock.patch.object(sys, 'argv', ['current_ci.py', 'commands', '--coreav', 'candidate', '--report', 'r.json']), \
                mock.patch.object(current_ci, 'reporter', return_value=legacy), \
                mock.patch.object(current_ci.shutil, 'which', return_value='/elsewhere/ffprobe'), \
                mock.patch.object(current_ci.test_oracle, 'require', return_value=pair), \
                self.assertRaises(SystemExit):
            current_ci.main()
        legacy.cmd_commands.assert_not_called()

    def test_the_frozen_judging_files_keep_their_registered_hashes(self):
        registration = json.loads((ROOT / 'docs/measurements/compat-0.1.0/judging.json').read_text())
        self.assertIn('tools/compat-corpus/run.py', registration['files'])
        for name in ('tools/compat-corpus/run.py', '.github/workflows/compat-0.1.0.yml'):
            with self.subTest(path=name):
                self.assertEqual(hashlib.sha256((ROOT / name).read_bytes()).hexdigest(), registration['files'][name])

    def test_current_ci_is_not_used_by_the_frozen_workflow(self):
        workflow = (ROOT / '.github/workflows/compat-0.1.0.yml').read_text()
        self.assertNotIn('current_ci.py', workflow)
        self.assertNotIn('decoded_output.py', workflow)

    def test_every_current_fixture_refusal_call_uses_the_current_adapter(self):
        workflow = (ROOT / '.github/workflows/ci.yml').read_text()
        self.assertEqual(workflow.count('tools/compat-corpus/current_ci.py commands'), 3)
        self.assertNotIn('tools/compat-corpus/run.py commands --coreav', workflow)
        self.assertEqual(workflow.count('tools/compat-corpus/run.py commands --set 0.1.0'), 3)


class DecodedSamples(unittest.TestCase):
    def test_frame_probes_use_the_shared_audio_input_options(self):
        with mock.patch.object(decoded_output, 'invoke', return_value=(0, b'{"streams":[{}]}', b'')) as invoke:
            self.assertIsNotNone(decoded_output.probe('media', 'ffprobe', {}))
        args = invoke.call_args.args[0]
        self.assertEqual(args[args.index('-i') - len(decoded_output.AUDIO_DECODE_INPUT):args.index('-i')],
                         list(decoded_output.AUDIO_DECODE_INPUT))

    def test_a_selected_encode_does_not_replace_the_copy_stream_oracle(self):
        stream = {'index': 1, 'codec_type': 'audio', 'codec_name': 'flac', 'sample_fmt': 's16',
                  'sample_rate': '48000', 'channels': 1}
        listing = {'streams': [{'index': 0, 'codec_type': 'video', 'codec_name': 'h264'}, stream], 'frames': []}
        def decode(args, env, output):
            self.assertIn('0:1', args)
            output.write_bytes(struct.pack('<i', 256))
            return 0, b'', b''
        with tempfile.TemporaryDirectory() as tmp, mock.patch.object(decoded_output, 'probe', return_value=listing), \
                mock.patch.object(decoded_output, 'invoke', side_effect=decode):
            self.assertEqual(decoded_output.compare('a', 'b', 'ffmpeg', 'ffprobe', {}, pathlib.Path(tmp), stream=1)[0],
                             'verified')
            self.assertEqual(decoded_output.compare('a', 'b', 'ffmpeg', 'ffprobe', {}, pathlib.Path(tmp))[0],
                             'unverified')

    def test_timed_out_programs_are_killed_and_reaped(self):
        popen, children = decoded_output.subprocess.Popen, []
        def launch(*args, **kwargs):
            child = popen(*args, **kwargs)
            children.append(child)
            return child
        with mock.patch.object(decoded_output, 'SECONDS', 0.1), \
                mock.patch.object(decoded_output.subprocess, 'Popen', side_effect=launch):
            result = decoded_output.invoke([sys.executable, '-c', 'import time; time.sleep(60)'], os.environ)
        self.assertEqual(result[0], None)
        self.assertIsNotNone(children[0].returncode)

    def compare_audio(self, left, right):
        stream = {'codec_type': 'audio', 'codec_name': 'flac', 'sample_fmt': 's32',
                  'sample_rate': '48000', 'channels': 1, 'bits_per_raw_sample': '24'}
        listing = {'streams': [stream], 'frames': []}
        with tempfile.TemporaryDirectory() as tmp:
            directory = pathlib.Path(tmp)
            def decode(argv, env, output):
                output.write_bytes(left if argv[argv.index('-i') + 1] == 'candidate' else right)
                return 0, b'', b''
            with mock.patch.object(decoded_output, 'probe', return_value=listing), \
                    mock.patch.object(decoded_output, 'invoke', side_effect=decode):
                return decoded_output.compare('candidate', 'reference', 'ffmpeg', 'ffprobe', {}, directory)

    def test_the_last_significant_sample_bit_is_not_lost(self):
        self.assertEqual(self.compare_audio(struct.pack('<i', 256), struct.pack('<i', 512))[0], 'failed')
        self.assertEqual(self.compare_audio(struct.pack('<i', 256), struct.pack('<i', 256))[0], 'verified')

    def test_candidate_format_mismatches_fail_instead_of_becoming_unverified(self):
        expected = {'streams': [{'codec_type': 'audio', 'codec_name': 'flac', 'sample_fmt': 's16',
                                  'sample_rate': '48000', 'channels': 1}], 'frames': []}
        actual = {'streams': [{**expected['streams'][0], 'sample_rate': '16000'}], 'frames': []}
        with tempfile.TemporaryDirectory() as tmp, \
                mock.patch.object(decoded_output, 'probe', side_effect=[expected, actual]):
            result = decoded_output.compare('candidate', 'reference', 'ffmpeg', 'ffprobe', {}, pathlib.Path(tmp))
        self.assertEqual(result, ('failed', 'stream fields or timing'))

    def test_raw_description_follows_the_selected_stream_not_output_length(self):
        source = {'streams': [{'index': 0, 'codec_type': 'audio', 'sample_rate': '44100', 'channels': 1},
                              {'index': 1, 'codec_type': 'audio', 'sample_rate': '48000', 'channels': 2}]}
        args = ['-i', 'INPUT', '-f', 's16le', '-map', '0:0', 'OUTPUT']
        self.assertEqual(decoded_output.raw_inputs(args, source),
                         ['-f', 's16le', '-sample_rate', '44100', '-ch_layout', 'mono'])
        self.assertEqual(decoded_output.raw_inputs(['-i', 'INPUT', '-f', 's16le', 'OUTPUT'], source),
                         ['-f', 's16le', '-sample_rate', '48000', '-ch_layout', 'stereo'])


class CopyMapping(unittest.TestCase):
    def setUp(self):
        self.video = {'index': 4, 'codec_type': 'video', 'codec_name': 'h264'}
        self.audio = {'index': 8, 'codec_type': 'audio', 'codec_name': 'aac'}
        self.sources = [{'streams': [self.video, self.audio]}] * 2
        self.reference = {'streams': [{**self.video, 'index': 0}, {**self.audio, 'index': 1}]}
        self.lines = ['  Stream #0:4 -> #0:0 (copy)', '  Stream #1:8 -> #0:1 (copy)']

    def mapping(self, lines):
        return current_ci.copy_mapping(('Stream mapping:\n' + '\n'.join(lines) + '\nOutput #0, mp4\n').encode(),
                                        self.sources, self.reference)

    def test_every_output_binds_its_actual_source_index_in_mapping_order(self):
        self.assertEqual(self.mapping(self.lines), ((0, 0, 4), (1, 1, 8)))
        self.assertEqual(self.mapping(self.lines[::-1]), ((0, 0, 4), (1, 1, 8)))
        self.reference['streams'][1] = {**self.video, 'index': 1}
        self.assertEqual(self.mapping([self.lines[0], '  Stream #0:4 -> #0:1 (copy)']),
                         ((0, 0, 4), (1, 0, 4)))

    def test_mp4_muxer_diagnostics_do_not_replace_or_end_mapping_validation(self):
        warning = '[mp4 @ 0x55d61386ad80] track 1: codec frame size is not set'
        self.assertEqual(self.mapping([warning, *self.lines, warning]), ((0, 0, 4), (1, 1, 8)))
        for lines in ([self.lines[0], warning], [self.lines[0], warning, '  unparsed mapping'],
                      [*self.lines, warning, self.lines[0]],
                      [self.lines[0], warning, self.lines[1].replace('(copy)', '(aac -> aac)')],
                      [*self.lines, '[unrecognized diagnostic]']):
            with self.subTest(lines=lines):
                self.assertEqual(self.mapping(lines), ())

    def test_transport_muxer_diagnostics_do_not_replace_or_end_mapping_validation(self):
        notes = ['[mpegts @ 0x125e20e10] frame size not set',
                 '[mpegts @ 0x125e20e10] service 1 using PCR in pid=256, pcr_period=0ms',
                 '[mpegts @ 0x125e20e10] muxrate VBR, sdt every 500 ms, pat/pmt every 100 ms']
        self.assertEqual(self.mapping([notes[0], *self.lines, *notes]), ((0, 0, 4), (1, 1, 8)))
        for note in notes:
            for lines in ([self.lines[0], note], [*self.lines, note, self.lines[0]], [*self.lines, note + ' x'],
                          [self.lines[0], note, self.lines[1].replace('(copy)', '(aac -> aac)')]):
                with self.subTest(lines=lines):
                    self.assertEqual(self.mapping(lines), ())

    def test_copied_audio_compares_its_complete_rational_frame_timeline(self):
        for codec in ('aac', 'opus'):
            stream = {'index': 0, 'codec_type': 'audio', 'codec_name': codec, 'sample_fmt': 'fltp',
                      'sample_rate': '48000', 'channels': 1, 'time_base': '1/1000', 'start_pts': 0}
            frames = [{'stream_index': 0, 'best_effort_timestamp': pts, 'duration': 20, 'nb_samples': 960}
                      for pts in (0, 20, 40)]
            reference = {'streams': [stream], 'frames': frames}
            mutations = [frames[:2] + [{**frames[2], 'best_effort_timestamp': 1040}],
                         [frames[0], {**frames[1], 'duration': 19}, frames[2]], frames[:-1], [],
                         [frames[0], {**frames[1], 'best_effort_timestamp': 'invalid'}, frames[2]],
                         [frames[0], {**frames[1], 'nb_samples': 959}, frames[2]],
                         [frames[0], {**frames[1], 'best_effort_timestamp': None}, frames[2]],
                         [frames[0], {**frames[1], 'nb_samples': 0}, frames[2]]]
            scaled = [{**f, 'best_effort_timestamp': f['best_effort_timestamp'] * 48,
                       'duration': f['duration'] * 48} for f in frames]
            cases = [(reference, 'verified'),
                     ({'streams': [{**stream, 'time_base': '1/48000'}], 'frames': scaled}, 'verified')]
            cases += [({'streams': [stream], 'frames': changed}, 'failed') for changed in mutations]
            for actual, status in cases:
                with self.subTest(codec=codec, actual=actual), tempfile.TemporaryDirectory() as tmp:
                    def decode(argv, env, output):
                        output.write_bytes(struct.pack('<d', 0.25) * 2880)
                        return 0, b'', b''
                    with mock.patch.object(decoded_output, 'probe', side_effect=[reference, actual]), \
                            mock.patch.object(decoded_output, 'invoke', side_effect=decode):
                        result = decoded_output.compare('candidate', 'reference', 'ffmpeg', 'ffprobe', {},
                                                        pathlib.Path(tmp), copied_streams=(0,))
                    self.assertEqual(result[0], status, result)

    def test_copied_audio_with_unknown_durations_on_both_sides_is_not_verified(self):
        for codec in ('aac', 'opus'):
            stream = {'index': 0, 'codec_type': 'audio', 'codec_name': codec, 'sample_fmt': 'fltp',
                      'sample_rate': '48000', 'channels': 1, 'time_base': '1/1000', 'start_pts': 0}
            for duration in ({}, {'duration': 'N/A'}, {'duration': None}):
                frame = {'stream_index': 0, 'best_effort_timestamp': 0, 'nb_samples': 960, **duration}
                listing = {'streams': [stream], 'frames': [frame]}
                with self.subTest(codec=codec, duration=duration), tempfile.TemporaryDirectory() as tmp:
                    def decode(argv, env, output):
                        output.write_bytes(struct.pack('<d', 0.25) * 960)
                        return 0, b'', b''
                    with mock.patch.object(decoded_output, 'probe', return_value=listing), \
                            mock.patch.object(decoded_output, 'invoke', side_effect=decode):
                        result = decoded_output.compare('candidate', 'reference', 'ffmpeg', 'ffprobe', {},
                                                        pathlib.Path(tmp), copied_streams=(0,))
                    self.assertEqual(result, ('failed', 'invalid audio timing'))

    def test_copied_audio_requires_a_positive_frame_duration(self):
        for codec in ('aac', 'opus'):
            stream = {'index': 0, 'codec_type': 'audio', 'codec_name': codec, 'sample_fmt': 'fltp',
                      'sample_rate': '48000', 'channels': 1, 'time_base': '1/1000', 'start_pts': 0}
            for duration in (0, '0', -1, '-1', 'invalid', 1, '1', 20):
                frame = {'stream_index': 0, 'best_effort_timestamp': 0, 'nb_samples': 48,
                         'duration': duration}
                listing = {'streams': [stream], 'frames': [frame]}
                with self.subTest(codec=codec, duration=duration), tempfile.TemporaryDirectory() as tmp:
                    def decode(argv, env, output):
                        output.write_bytes(struct.pack('<d', 0.25) * 48)
                        return 0, b'', b''
                    with mock.patch.object(decoded_output, 'probe', return_value=listing), \
                            mock.patch.object(decoded_output, 'invoke', side_effect=decode):
                        result = decoded_output.compare('candidate', 'reference', 'ffmpeg', 'ffprobe', {},
                                                        pathlib.Path(tmp), copied_streams=(0,))
                    self.assertEqual(result, ('verified', 'exact decoded output') if duration in (1, '1', 20)
                                     else ('failed', 'invalid audio timing'))

    def test_incomplete_or_noncopy_mapping_never_qualifies(self):
        changes = [[], self.lines[:1], self.lines + self.lines[:1],
                   self.lines + ['  unparsed mapping'],
                   [self.lines[0], self.lines[1].replace('(copy)', '(aac (native) -> aac (native))')],
                   [self.lines[0], '  Stream #1:8 -> output:audio (copy)'],
                   [self.lines[0], 'unparsed mapping'],
                   [self.lines[0], self.lines[1].replace('#1:8', '#2:8')],
                   [self.lines[0], self.lines[1].replace('#1:8', '#1:1')],
                   [self.lines[0], self.lines[1].replace('#0:1', '#1:1')],
                   [self.lines[0], self.lines[1].replace('#0:1', '#0:2')],
                   [self.lines[0], self.lines[1].replace('#1:8', '#1:4')]]
        for lines in changes:
            with self.subTest(lines=lines):
                self.assertEqual(self.mapping(lines), ())

    def test_probe_stream_indices_cannot_be_duplicated_or_relabelled(self):
        for indices in ((0, 0), (1, 2), (1, 0)):
            self.reference['streams'] = [{**s, 'index': i} for s, i in zip((self.video, self.audio), indices)]
            self.assertEqual(self.mapping(self.lines), ())

    def test_missing_and_duplicate_mapping_sections_never_qualify(self):
        for data in (b'', b'Stream mapping:\nStream mapping:\n', b'\xff'):
            self.assertEqual(current_ci.copy_mapping(data, self.sources, self.reference), ())

    def test_the_default_comparator_does_not_admit_copied_codecs(self):
        for codec in ('h264', 'aac', 'vp9', 'opus'):
            with mock.patch.object(decoded_output, 'probe', return_value={'streams': [{'codec_name': codec}]}):
                self.assertEqual(decoded_output.compare('a', 'b', 'ffmpeg', 'ffprobe', {}, pathlib.Path('.')),
                                 ('unverified', 'unregistered codec ' + codec))

    def test_verification_stages_distinct_bindings_in_input_occurrence_order(self):
        with tempfile.TemporaryDirectory() as tmp:
            work = pathlib.Path(tmp)
            candidate, reference, scratch = (work / n for n in ('candidate', 'reference', 'scratch'))
            for directory in (candidate, reference, scratch):
                directory.mkdir()
            first, second = work / 'a.mp4', work / 'b.mp4'
            first.write_bytes(b'first')
            second.write_bytes(b'second')
            (candidate / 'output.mp4').write_bytes(b'output')
            args = ['-i', 'INPUT2', '-i', 'INPUT', '-c', 'copy', 'OUTPUT']
            def reference_command(argv, env, cwd):
                inputs = [pathlib.Path(argv[i + 1]) for i, a in enumerate(argv[:-1]) if a == '-i']
                self.assertEqual([p.read_bytes() for p in inputs], [b'second', b'first'])
                self.assertTrue(all(not p.is_relative_to(reference) for p in inputs))
                self.assertEqual(argv[argv.index('-v') + 1], 'info')
                (cwd / 'output.mp4').write_bytes(b'output')
                return 0, b'', ('Stream mapping:\n' + '\n'.join(self.lines) + '\nOutput #0, mp4\n').encode()
            with mock.patch.object(decoded_output, 'probe', side_effect=[*self.sources, self.reference]), \
                    mock.patch.object(decoded_output, 'invoke', side_effect=reference_command), \
                    mock.patch.object(decoded_output, 'compare', return_value=('verified', 'exact')) as compare:
                self.assertEqual(current_ci.verify(args, {'INPUT': first, 'INPUT2': second}, candidate, reference,
                                                    {}, 'ffmpeg', 'ffprobe', scratch)[0], 'verified')
            self.assertEqual(compare.call_args.kwargs, {'copied_streams': (0, 1)})


@unittest.skipUnless(os.environ.get('COREAV_CURRENT_CI_ORACLE') == '1', 'pinned Linux oracle runs in fixture CI')
class PinnedOracle(unittest.TestCase):
    @classmethod
    def setUpClass(cls):
        oracle = current_ci.test_oracle.require()
        cls.ffmpeg, cls.ffprobe = str(oracle.ffmpeg), str(oracle.ffprobe)
        cls.env = {'PATH': os.environ.get('PATH', ''), 'GCONV_PATH': '/nonexistent/gconv'}

    def wav(self, path, samples, junk=False):
        with wave.open(str(path), 'wb') as writer:
            writer.setparams((1, 2, 48000, 0, 'NONE', 'not compressed'))
            writer.writeframes(struct.pack('<' + 'h' * len(samples), *samples))
        if junk:
            data = path.read_bytes()
            extra = b'JUNK' + struct.pack('<I', 4) + b'test'
            path.write_bytes(data[:4] + struct.pack('<I', len(data) - 8 + len(extra)) + data[8:12] + extra + data[12:])

    def png(self, path, pixel, level):
        def chunk(kind, data):
            return struct.pack('>I', len(data)) + kind + data + struct.pack('>I', zlib.crc32(kind + data))
        header = struct.pack('>IIBBBBB', 1, 1, 8, 2, 0, 0, 0)
        path.write_bytes(b'\x89PNG\r\n\x1a\n' + chunk(b'IHDR', header)
                         + chunk(b'IDAT', zlib.compress(b'\0' + pixel, level)) + chunk(b'IEND', b''))

    def copy_sources(self, work, video, audio):
        paths = []
        for index, colours in enumerate((('red', 'green'), ('blue', 'white'))):
            path = work / f'source-{index}.mkv'
            argv = [self.ffmpeg, '-nostdin', '-v', 'error']
            for expression in (f'color=c={colours[0]}:s=16x16:r=5:d=0.6',
                               f'color=c={colours[1]}:s=16x16:r=5:d=0.6',
                               f'sine=frequency={440 + index * 400}:sample_rate=48000:duration=0.6',
                               f'sine=frequency={660 + index * 400}:sample_rate=48000:duration=0.6'):
                argv += [*decoded_output.AUDIO_DECODE_INPUT, '-f', 'lavfi', '-i', expression]
            argv += ['-map', '0:v', '-map', '2:a', '-map', '1:v', '-map', '3:a',
                     '-c:v', video, '-pix_fmt', 'yuv420p', '-c:a', audio]
            argv += ['-preset', 'ultrafast', '-bf', '0'] if video == 'libx264' else [
                '-deadline', 'realtime', '-cpu-used', '8']
            code, _, err = decoded_output.invoke([*argv, str(path)], self.env)
            self.assertEqual(code, 0, err)
            paths.append(path)
        decoded = {}
        for file, path in enumerate(paths):
            for stream in range(4):
                output = ['-c:a', 'pcm_f64le', '-f', 'f64le'] if stream % 2 else ['-f', 'rawvideo']
                code, data, err = decoded_output.invoke(
                    [self.ffmpeg, '-nostdin', '-v', 'error', *decoded_output.AUDIO_DECODE_INPUT,
                     '-i', str(path), '-map', f'0:{stream}', *output, '-'], self.env)
                self.assertEqual((code, err), (0, b''))
                self.assertTrue(data)
                decoded[file, stream] = data
        for stream in (0, 1):
            self.assertNotEqual(decoded[0, stream], decoded[1, stream])
            for file in (0, 1):
                self.assertNotEqual(decoded[file, stream], decoded[file, stream + 2])
        return {'INPUT': paths[0], 'INPUT2': paths[1], 'INPUT3': paths[0]}

    def copy_case(self, work, args, bindings, candidate_args=None):
        with tempfile.TemporaryDirectory(dir=work) as tmp:
            root = pathlib.Path(tmp)
            candidate, reference, scratch = (root / n for n in ('candidate', 'reference', 'scratch'))
            for directory in (candidate, reference, scratch):
                directory.mkdir()
            argv = [str(candidate / 'output.mp4') if a == 'OUTPUT' else str(bindings[a]) if a in bindings else a
                    for a in (candidate_args or args)]
            code, _, err = decoded_output.invoke([self.ffmpeg, '-nostdin', '-v', 'error', *argv], self.env)
            self.assertEqual(code, 0, err)
            return current_ci.verify(args, bindings, candidate, reference, self.env, self.ffmpeg, self.ffprobe, scratch)

    def test_mapped_mp4_commands_and_explicit_matroska_copies_are_verified(self):
        rows = [json.loads(line) for line in (HERE / 'commands-v1/commands.jsonl').read_text().splitlines()]
        commands = [rows[i - 1]['args'] for i in (321, 392, 597, 710, 748, 804, 1052, 1120)]
        matroska = ['-i', 'INPUT', '-map', '0:0', '-map', '0:1', '-c', 'copy', '-f', 'matroska', 'OUTPUT']
        for video, audio in (('libx264', 'aac'), ('libvpx-vp9', 'libopus')):
            with self.subTest(video=video), tempfile.TemporaryDirectory() as tmp:
                work = pathlib.Path(tmp)
                bindings = self.copy_sources(work, video, audio)
                for args in [*commands, matroska]:
                    with self.subTest(args=args):
                        result = self.copy_case(work, args, bindings)
                        self.assertEqual(result[0], 'verified', result)
                changed_container = matroska[:-1] + ['-metadata', 'title=different container bytes', 'OUTPUT']
                self.assertEqual(self.copy_case(work, matroska, bindings, changed_container)[0], 'verified')
                for maps in (['0:1', '0:0'], ['0:0'], ['0:0', '0:1', '0:2']):
                    wrong = ['-i', 'INPUT'] + [a for spec in maps for a in ('-map', spec)] + [
                        '-c', 'copy', '-f', 'matroska', 'OUTPUT']
                    with self.subTest(maps=maps):
                        self.assertEqual(self.copy_case(work, matroska, bindings, wrong)[0], 'failed')

    def test_wrong_input_and_same_kind_stream_copies_fail_for_each_codec(self):
        for video, audio in (('libx264', 'aac'), ('libvpx-vp9', 'libopus')):
            with self.subTest(video=video), tempfile.TemporaryDirectory() as tmp:
                work = pathlib.Path(tmp)
                bindings = self.copy_sources(work, video, audio)
                for form in ('mp4', 'matroska'):
                    for stream in (0, 1):
                        args = ['-i', 'INPUT', '-i', 'INPUT2', '-map', f'1:{stream}',
                                '-c', 'copy', '-f', form, 'OUTPUT']
                        result = self.copy_case(work, args, bindings)
                        self.assertEqual(result[0], 'verified', result)
                        for wrong in (f'0:{stream}', f'1:{stream + 2}'):
                            candidate = [wrong if a == f'1:{stream}' else a for a in args]
                            with self.subTest(form=form, stream=stream, wrong=wrong):
                                result = self.copy_case(work, args, bindings, candidate)
                                self.assertEqual(result[0], 'failed', result)
                        shifted = args[:-1] + ['-output_ts_offset', '1', 'OUTPUT']
                        self.assertEqual(self.copy_case(work, args, bindings, shifted)[0], 'failed')

    def test_transport_stream_copies_are_verified_and_wrong_ones_fail(self):
        rows = [json.loads(line) for line in (HERE / 'commands-v1/commands.jsonl').read_text().splitlines()]
        commands = [r['args'] for r in rows if r['tool'] == 'ffmpeg' and r['args'][-3:] == ['-f', 'mpegts', 'OUTPUT']
                    and r['args'].count('-i') == 1 and 'copy' in r['args'] and 'concat' not in r['args']]
        self.assertEqual(len(commands), 3)
        with tempfile.TemporaryDirectory() as tmp:
            work = pathlib.Path(tmp)
            bindings = self.copy_sources(work, 'libx264', 'aac')
            for args in commands:
                with self.subTest(args=args):
                    result = self.copy_case(work, args, bindings)
                    self.assertEqual(result[0], 'verified', result)
            for stream in (0, 1):
                args = ['-i', 'INPUT', '-i', 'INPUT2', '-map', f'1:{stream}', '-c', 'copy', '-f', 'mpegts', 'OUTPUT']
                self.assertEqual(self.copy_case(work, args, bindings)[0], 'verified')
                wrongs = [[wrong if a == f'1:{stream}' else a for a in args]
                          for wrong in (f'0:{stream}', f'1:{stream + 2}')]
                for wrong in [*wrongs, args[:-1] + ['-output_ts_offset', '1', 'OUTPUT']]:
                    with self.subTest(wrong=wrong):
                        self.assertEqual(self.copy_case(work, args, bindings, wrong)[0], 'failed')

    def test_transport_streams_that_state_something_else_fail(self):
        def field(packet):
            return packet[3] & 32 and packet[4]

        def pid(packet):
            return (packet[1] & 31) << 8 | packet[2]

        def each(change):
            def edited(packets):
                for packet in packets:
                    change(packet)
                return packets
            return edited

        def clock(change):
            def changed(packet):
                if field(packet) and packet[5] & 16:
                    change(packet)
            return each(changed)

        def no_clock(packet):
            packet[5] &= ~16
            packet[6:12] = b'\xff' * 6

        def other_hour(packet):
            packet[6] ^= 0x40

        def rare_clock(packets):
            seen = 0
            for packet in packets:
                if field(packet) and packet[5] & 16:
                    seen += 1
                    if seen % 4 != 1:
                        no_clock(packet)
            return packets

        def no_marks(packet):
            if field(packet):
                packet[5] &= ~64

        def every_mark(packet):
            if packet[1] & 64 and pid(packet) == 256 and field(packet):
                packet[5] |= 64

        def decode_times(packet):
            at = 5 + packet[4] if packet[3] & 32 else 4
            if packet[1] & 64 and pid(packet) == 256 and packet[at + 7] >> 6 == 3:
                packet[at + 18] ^= 14

        def tables_once(packets):
            kept, seen = [], set()
            for packet in packets:
                if pid(packet) not in (0, 0x1000) or pid(packet) not in seen:
                    kept.append(packet)
                seen.add(pid(packet))
            return kept

        def last_checksum(table):
            def edited(packets):
                packet = [p for p in packets if pid(p) == table][-1]
                packet[8 + ((packet[6] & 15) << 8 | packet[7]) - 1] ^= 1
                return packets
            return edited

        def section(packet):
            return packet[5:8 + ((packet[6] & 15) << 8 | packet[7])]

        def later(table, change):
            """Every section of `table` but the first changed, with a right checksum."""
            def edited(packets):
                for packet in [p for p in packets if pid(p) == table][1:]:
                    changed = section(packet)[:-4]
                    change(changed)
                    changed[1:3] = (0xb000 | len(changed) + 1).to_bytes(2, 'big')
                    packet[5:] = (changed + checksum(changed)).ljust(183, b'\xff')
                return packets
            return edited

        def without(start):
            def change(table):
                del table[start:]
            return change

        def other_id(table):
            table[0] = 0x42

        def announced(table):
            table[5] &= ~1

        def next_version(table):
            table[5] ^= 2

        def several(table):
            table[7] = 1

        def split(table):
            def edited(packets):
                result, count = [], 0
                for packet in packets:
                    if pid(packet) != table:
                        result.append(packet)
                        continue
                    whole = section(packet)
                    result += [packet[:3] + bytes([0x30 | count & 15, 175, 0]) + b'\xff' * 174 + b'\0' + whole[:7],
                               bytearray([0x47, table >> 8, table & 255, 0x10 | count + 1 & 15])
                               + whole[7:].ljust(184, b'\xff')]
                    count += 2
                return result
            return edited

        def second(packets):
            packet = [p for p in packets if pid(p) == 0x1000][-1]
            packet[5:] = (section(packet) * 2).ljust(183, b'\xff')
            return packets

        def flagged(at, bits):
            def change(packet):
                if pid(packet) == 0x1000:
                    packet[at] |= bits
            return each(change)

        def checksum(data):
            crc = 0xffffffff
            for byte in data:
                crc ^= byte << 24
                for _ in range(8):
                    crc = (crc << 1 ^ (0x04c11db7 if crc & 1 << 31 else 0)) & 0xffffffff
            return crc.to_bytes(4, 'big')

        def program(change):
            def changed(packet):
                if pid(packet) != 0x1000:
                    return
                change(packet)
                end = 8 + ((packet[6] & 15) << 8 | packet[7]) - 4
                packet[end:end + 4] = checksum(packet[5:end])
            return each(changed)

        def language(packet):
            at = packet.index(b'eng')
            packet[at:at + 3] = b'kor'

        def clock_pid(packet):
            packet[13:15] = b'\xe1\x01'

        def moved(first):
            def reordered(packets):
                sound = [p for p in packets if pid(p) == 257]
                rest = [p for p in packets if pid(p) != 257]
                at = next(i for i, p in enumerate(rest) if pid(p) == 256) + 1 if first else len(rest)
                return rest[:at] + sound + rest[at:]
            return reordered

        def m2ts(packets):
            return [bytes(4) + p for p in packets]

        cases = {
            'verified': [lambda packets: packets],
            'transport clock': [clock(no_clock)],
            'transport clock interval': [rare_clock],
            'transport arrival': [clock(other_hour), moved(False), moved(True)],
            'transport packets': [each(decode_times)],
            'transport program tables: too far apart': [tables_once],
            'transport program tables: a wrong table checksum': [last_checksum(0), last_checksum(0x1000)],
            'transport program tables: a table split over packets': [split(0), split(0x1000)],
            'transport program tables: a second table in a packet': [second],
            'transport program tables: a wrong table ID': [later(0, other_id), later(0x1000, other_id)],
            'transport program tables: a table not yet in force': [later(0, announced), later(0x1000, announced)],
            'transport program tables: a table of several sections': [later(0, several), later(0x1000, several)],
            'transport program tables: a table that changes': [later(0, without(8)), later(0x1000, without(12)),
                                                               later(0x1000, without(-11)),
                                                               later(0x1000, next_version)],
            'transport program tables: a table marked as damaged or scrambled': [flagged(1, 128), flagged(3, 192)],
            'transport streams or tags': [program(language), program(clock_pid)],
            'random access marks': [each(no_marks), each(every_mark)],
        }
        args = ['-i', 'INPUT', '-c', 'copy', '-f', 'mpegts', 'OUTPUT']
        with tempfile.TemporaryDirectory() as tmp:
            work = pathlib.Path(tmp)
            source, right = work / 'source.mp4', work / 'right.ts'
            for argv in (['-f', 'lavfi', '-i', 'testsrc2=s=64x64:r=25:d=3', '-f', 'lavfi', '-i',
                          'sine=sample_rate=44100:duration=3', '-c:v', 'libx264', '-pix_fmt', 'yuv420p', '-g', '10',
                          '-c:a', 'aac', '-metadata:s:a:0', 'language=eng', str(source)],
                         ['-i', str(source), '-c', 'copy', str(right)]):
                code, _, err = decoded_output.invoke([self.ffmpeg, '-nostdin', '-v', 'error', *argv], self.env)
                self.assertEqual(code, 0, err)
            data = right.read_bytes()

            def judged(output):
                with tempfile.TemporaryDirectory(dir=work) as case:
                    directories = [pathlib.Path(case) / n for n in ('candidate', 'reference', 'scratch')]
                    for directory in directories:
                        directory.mkdir()
                    (directories[0] / 'output.mp4').write_bytes(output)
                    return current_ci.verify(args, {'INPUT': source}, *directories[:2], self.env, self.ffmpeg,
                                             self.ffprobe, directories[2])

            for reason, edits in cases.items():
                for number, edit in enumerate(edits):
                    packets = [bytearray(data[i:i + 188]) for i in range(0, len(data), 188)]
                    with self.subTest(reason=reason, number=number):
                        result = judged(b''.join(edit(packets)))
                        self.assertEqual(result, ('verified', 'exact decoded output') if reason == 'verified'
                                         else ('failed', reason))
            for output in (m2ts([data[i:i + 188] for i in range(0, len(data), 188)]), source.read_bytes()):
                self.assertEqual(judged(b''.join(output) if isinstance(output, list) else output)[0], 'failed')

    def test_a_time_after_an_audio_gap_in_a_transport_stream_is_a_difference(self):
        with tempfile.TemporaryDirectory() as tmp:
            work = pathlib.Path(tmp)
            args = ['-i', 'INPUT', '-c', 'copy', '-f', 'mpegts', 'OUTPUT']
            # With this payload size, a frame that fills a transport packet has a PES
            # packet and so a time of its own, and all of these are large enough. By
            # default 11 of them share one, so with these counts the last has its own
            # time either way, which the duration of the stream needs. The audio starts
            # later, because FFmpeg states no clock before the first video packet.
            timed = args[:-1] + ['-pes_payload_size', '0', 'OUTPUT']
            for gap, count, status in (('0', 23, ('verified', 'exact decoded output')),
                                       ('between(t,0.1,0.17)', 21, ('failed', 'audio frame timing or count'))):
                encoded, source = work / 'encoded.mp4', work / 'source.mp4'
                for argv in (['-f', 'lavfi', '-i', 'color=c=red:s=16x16:r=25:d=1', '-f', 'lavfi', '-i',
                              'anoisesrc=r=32000:d=2:s=1', '-af', f"aselect='not({gap})'", '-c:v', 'libx264',
                              '-bf', '0', '-c:a', 'aac', '-b:a', '55k', str(encoded)],
                             ['-i', str(encoded), '-itsoffset', '0.1', '-i', str(encoded), '-map', '0:v', '-map',
                              '1:a', '-c', 'copy', '-frames:a', str(count), str(source)]):
                    code, _, err = decoded_output.invoke([self.ffmpeg, '-nostdin', '-v', 'error', '-y', *argv], self.env)
                    self.assertEqual(code, 0, err)
                with self.subTest(gap=gap):
                    self.assertEqual(self.copy_case(work, args, {'INPUT': source}, timed), status)

    def test_byte_different_audio_passes_but_one_wrong_sample_fails(self):
        with tempfile.TemporaryDirectory() as tmp:
            work = pathlib.Path(tmp)
            left, right = work / 'left.wav', work / 'right.wav'
            self.wav(left, [1, 2, 3], junk=True)
            self.wav(right, [1, 2, 3])
            self.assertNotEqual(left.read_bytes(), right.read_bytes())
            self.assertEqual(decoded_output.compare(left, right, self.ffmpeg, self.ffprobe, self.env, work)[0], 'verified')
            self.wav(left, [1, 2, 4], junk=True)
            self.assertEqual(decoded_output.compare(left, right, self.ffmpeg, self.ffprobe, self.env, work),
                             ('failed', 'decoded samples'))

    def test_copied_audio_with_only_an_interior_timestamp_change_fails(self):
        for video, audio in (('libx264', 'aac'), ('libvpx-vp9', 'libopus')):
            with self.subTest(audio=audio), tempfile.TemporaryDirectory() as tmp:
                work = pathlib.Path(tmp)
                bindings = self.copy_sources(work, video, audio)
                candidate, reference, scratch = (work / n for n in ('candidate', 'reference', 'scratch'))
                for directory in (candidate, reference, scratch):
                    directory.mkdir()
                args = ['-i', 'INPUT', '-map', '0:1', '-c', 'copy', '-f', 'matroska', 'OUTPUT']
                shift = 'setts=pts=PTS+if(eq(N\\,4)\\,1\\,0):dts=DTS+if(eq(N\\,4)\\,1\\,0)'
                changed = args[:-1] + ['-bsf:a', shift, 'OUTPUT']
                argv = [str(candidate / 'output.mp4') if a == 'OUTPUT' else
                        str(bindings[a]) if a in bindings else a for a in changed]
                code, _, err = decoded_output.invoke([self.ffmpeg, '-nostdin', '-v', 'error', *argv], self.env)
                self.assertEqual(code, 0, err)
                self.assertEqual(current_ci.verify(args, bindings, candidate, reference, self.env,
                                                    self.ffmpeg, self.ffprobe, scratch),
                                 ('failed', 'audio frame timing or count'))
                listings, samples = [], []
                for directory in (candidate, reference):
                    path = directory / 'output.mp4'
                    listing = decoded_output.probe(path, self.ffprobe, self.env)
                    self.assertIsNotNone(listing)
                    self.assertNotIn('duration_ts', listing['streams'][0])
                    listings.append(listing)
                    code, data, err = decoded_output.invoke(
                        [self.ffmpeg, '-nostdin', '-v', 'error', *decoded_output.AUDIO_DECODE_INPUT,
                         '-i', str(path), '-map', '0:0', '-c:a', 'pcm_f64le', '-f', 'f64le', '-'], self.env)
                    self.assertEqual((code, err), (0, b''))
                    self.assertTrue(data)
                    samples.append(data)
                self.assertTrue(decoded_output.metadata(listings[0]['streams'][0], listings[1]['streams'][0]))
                self.assertNotEqual([f['best_effort_timestamp'] for f in listings[0]['frames']],
                                    [f['best_effort_timestamp'] for f in listings[1]['frames']])
                self.assertEqual(samples[0], samples[1])

    def test_raw_audio_success_is_verified_but_one_wrong_sample_fails(self):
        for channels in (1, 2):
            with self.subTest(channels=channels), tempfile.TemporaryDirectory() as tmp:
                work = pathlib.Path(tmp)
                candidate, reference, scratch = (work / name for name in ('candidate', 'reference', 'scratch'))
                for directory in (candidate, reference, scratch):
                    directory.mkdir()
                source = work / 'input.wav'
                samples = [1, 2, 3, 4, 5, 6, 7, 8]
                pcm = struct.pack('<8h', *samples)
                with wave.open(str(source), 'wb') as writer:
                    writer.setparams((channels, 2, 48000, 0, 'NONE', 'not compressed'))
                    writer.writeframes(pcm)
                output = candidate / 'output.mp4'
                output.write_bytes(pcm)
                args = ['-i', 'INPUT', '-f', 's16le', '-acodec', 'pcm_s16le', 'OUTPUT']
                self.assertEqual(current_ci.verify(args, {'INPUT': source}, candidate, reference, self.env,
                                                    self.ffmpeg, self.ffprobe, scratch)[0], 'verified')
                for path in reference.iterdir():
                    path.unlink()
                output.write_bytes(struct.pack('<8h', *samples[:-1], 9))
                self.assertEqual(current_ci.verify(args, {'INPUT': source}, candidate, reference, self.env,
                                                    self.ffmpeg, self.ffprobe, scratch),
                                 ('failed', 'decoded samples'))

    def test_byte_different_images_pass_but_one_wrong_pixel_fails(self):
        with tempfile.TemporaryDirectory() as tmp:
            work = pathlib.Path(tmp)
            left, right = work / 'left.png', work / 'right.png'
            self.png(left, b'\x01\x02\x03', 0)
            self.png(right, b'\x01\x02\x03', 9)
            self.assertNotEqual(left.read_bytes(), right.read_bytes())
            self.assertEqual(decoded_output.compare(left, right, self.ffmpeg, self.ffprobe, self.env, work)[0], 'verified')
            self.png(left, b'\x01\x02\x04', 0)
            self.assertEqual(decoded_output.compare(left, right, self.ffmpeg, self.ffprobe, self.env, work),
                             ('failed', 'decoded pixels'))


if __name__ == '__main__':
    unittest.main()
