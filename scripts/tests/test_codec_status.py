import json
import os
from pathlib import Path
import re
import stat
import sys
import tempfile
import time
import unittest

SCRIPTS = Path(__file__).resolve().parents[1]
sys.path.insert(0, str(SCRIPTS))
import codec_status as cs  # noqa: E402

WORKFLOW = SCRIPTS.parent / '.github/workflows/codec-status.yml'
SHA = re.compile(r'[0-9a-f]{64}')


def entry(sha, size=1000, holdout=False, set_='real', key=None):
    return {'sha256': sha, 'size': size, 'holdout': holdout, 'set': set_, 'ext': 'mp4', 'key': key or f'{sha}.mp4'}


def executable(directory, name, body):
    path = directory / name
    path.write_text('#!/bin/sh\n' + body, encoding='utf-8')
    path.chmod(path.stat().st_mode | stat.S_IEXEC)
    return path


class Selection(unittest.TestCase):
    def test_every_class_has_enough_public_development_candidates(self):
        pairs = cs.classified()
        for cls in cs.CANDIDATES:
            self.assertGreaterEqual(sum(c == cls for c, _ in pairs), cs.INPUTS, cls)

    def test_choose_keeps_rank_order_and_skips_held_out_oversized_and_missing_files(self):
        shas = [f'{i:064x}' for i in range(12)]
        pairs = [('av1', s) for s in shas]
        manifest = [entry(s) for s in shas[:8]]
        manifest[0]['holdout'] = True
        manifest[1]['size'] = cs.SIZE_CAP['video'] + 1
        manifest[2]['set'] = 'derived'
        manifest[3]['key'] = 'corpus/v1/already.mp4'
        picked = cs.choose(pairs, {'v1': manifest, 'v1-ts-audio': [entry(shas[9])]})
        self.assertEqual([p['sha256'] for p in picked], sorted(shas[3:8] + [shas[9]], key=cs.rank))
        keys = {p['sha256']: p['key'] for p in picked}
        self.assertEqual(keys[shas[3]], 'corpus/v1/already.mp4')
        self.assertEqual(keys[shas[4]], f'corpus/v1/{shas[4]}.mp4')
        self.assertEqual(keys[shas[9]], f'corpus/v1-ts-audio/{shas[9]}.mp4')

    def test_audio_classes_take_larger_files_than_video_classes(self):
        sha = 'a' * 64
        big = [entry(sha, size=cs.SIZE_CAP['video'] + 1)]
        self.assertEqual(cs.choose([('av1', sha)], {'v1': big}), [])
        self.assertEqual(len(cs.choose([('mp3', sha)], {'v1': big})), 1)

    def test_choose_stops_at_the_class_limit(self):
        shas = [f'{i:064x}' for i in range(40)]
        picked = cs.choose([('h264', s) for s in shas] + [('vp8', s) for s in shas], {'v1': [entry(s) for s in shas]})
        self.assertEqual(sum(p['family'] == 'h264' for p in picked), cs.CANDIDATES['h264'])
        self.assertEqual(sum(p['family'] == 'vp8' for p in picked), cs.CANDIDATES['vp8'])


def facts(video=None, audio=None, duration=5.0):
    return {'video': video, 'audio': audio, 'duration': duration, 'streams': 2}


ROW = {row.id: row for row in cs.ROWS}


class Eligibility(unittest.TestCase):
    def test_aac_requires_low_complexity(self):
        self.assertTrue(cs.eligible(ROW['aac-decode-native'], facts(audio={'codec_name': 'aac', 'profile': 'LC'})))
        self.assertFalse(cs.eligible(ROW['aac-decode-native'], facts(audio={'codec_name': 'aac', 'profile': 'HE-AAC'})))

    def test_ffv1_takes_only_short_progressive_8_bit_planar_video_up_to_1080p(self):
        good = {'codec_name': 'h264', 'pix_fmt': 'yuv420p', 'width': 1920, 'height': 1080, 'field_order': 'progressive'}
        row = ROW['ffv1-encode-native']
        self.assertTrue(cs.eligible(row, facts(video=good)))
        for change in ({'pix_fmt': 'yuv420p10le'}, {'width': 2560, 'height': 1440}, {'field_order': 'tt'}):
            self.assertFalse(cs.eligible(row, facts(video=dict(good, **change))), change)
        self.assertFalse(cs.eligible(row, facts(video=good, duration=cs.FFV1_SECONDS + 1)))

    def test_audio_rows_take_their_own_codec_within_the_duration_cap(self):
        row = ROW['opus-decode-native']
        self.assertTrue(cs.eligible(row, facts(audio={'codec_name': 'opus', 'channels': 2})))
        self.assertFalse(cs.eligible(row, facts(audio={'codec_name': 'vorbis', 'channels': 2})))
        self.assertFalse(cs.eligible(row, facts(audio={'codec_name': 'opus'}, duration=cs.AUDIO_SECONDS + 1)))


class Commands(unittest.TestCase):
    def test_ffmpeg_style_rows_give_both_programs_the_same_arguments(self):
        for row in cs.ROWS:
            if row.kind in ('audio', 'aac'):
                continue
            for arm in row.arms:
                core, ref, _ = cs.commands(row, arm, Path('/c'), Path('/f'), Path('/in'), Path('/w'))
                self.assertEqual(core[:2], ['/c', 'ffmpeg'])
                self.assertEqual(core[2:], cs.native(ref[1:]), row.id)
                at = ref.index('-i')
                self.assertEqual(tuple(ref[at - len(cs.AUDIO_DECODE_INPUT):at]), cs.AUDIO_DECODE_INPUT)
                self.assertEqual(len(core) + len(cs.AUDIO_DECODE_INPUT), len(ref) + 1)

    def test_one_thread_arm_limits_the_decoder_of_both_programs(self):
        core, ref, _ = cs.commands(ROW['h264-decode-native'], '1', Path('/c'), Path('/f'), Path('/in'), Path('/w'))
        for command in (core[1:], cs.native(ref)):
            before, after = command.index('-i'), command.index('-f')
            self.assertEqual(command[before - 2:before], ['-threads', '1'])
            self.assertEqual(command[after - 2:after], ['-threads', '1'])
        core, ref, _ = cs.commands(ROW['mp3-decode-native'], '1', Path('/c'), Path('/f'), Path('/in'), Path('/w'))
        self.assertEqual(core[2:4], ['--threads', '1'])
        core, ref, _ = cs.commands(ROW['mp3-decode-native'], 'default', Path('/c'), Path('/f'), Path('/in'), Path('/w'))
        self.assertNotIn('--threads', core)
        self.assertNotIn('-threads', ref)


class Timing(unittest.TestCase):
    def test_a_refusal_reason_is_a_fixed_label_never_the_message(self):
        self.assertEqual(cs.reason(b'coreav ffmpeg: clip_from_publisher.mov: unsupported colour declarations'),
                         'colour declaration')
        self.assertEqual(cs.reason(b'container label sample_publisher_clip.mov not recognized'), 'other')
        labels = {label for label, _ in cs.REASONS} | {'other'}
        for message in (b'', b'\xff\xfe', b'FFV1: source presentation trims a partial frame /x/y.mp4'):
            self.assertIn(cs.reason(message), labels)

    def setUp(self):
        self.dir = Path(tempfile.mkdtemp())

    def test_a_probe_or_derivation_that_hangs_or_prints_nonsense_skips_the_file(self):
        bad = executable(self.dir, 'ffprobe', 'echo not json\n')
        self.assertIsNone(cs.probe(bad, self.dir / 'x'))
        original = cs.subprocess.run

        def hang(*args, **kwargs):
            raise cs.subprocess.TimeoutExpired(args[0], kwargs.get('timeout'))
        cs.subprocess.run = hang
        try:
            self.assertIsNone(cs.probe(bad, self.dir / 'x'))
            self.assertFalse(cs.unless_timeout(lambda: cs.derive_wav(bad, self.dir / 'x', self.dir / 'y.wav', {})))
        finally:
            cs.subprocess.run = original

    def test_wall_time_is_not_rounded_up_to_a_polling_interval(self):
        def plain():
            start = time.perf_counter()
            cs.subprocess.run(['sleep', '0.04'], check=True)
            return time.perf_counter() - start
        walls = [cs.call(['sleep', '0.04'], None, {})[0] for _ in range(5)]
        self.assertLess(min(walls), min(plain() for _ in range(5)) + 0.008, walls)

    def test_no_child_starts_or_outlives_the_run_budget(self):
        log = self.dir / 'log'
        slow = executable(self.dir, 'slow', f'echo run >> {log}; sleep 2; echo out\n')
        original = cs._deadline
        cs._deadline = time.monotonic() + 0.3
        try:
            start = time.monotonic()
            self.assertEqual(cs.time_pair([str(slow)], [str(slow)], None, {}, rounds=5), (None, 'time budget'))
            self.assertLess(time.monotonic() - start, 1.5)
            self.assertEqual(log.read_text().split(), ['run'])
            self.assertIsNone(cs.probe(slow, self.dir / 'x'))
        finally:
            cs._deadline = original

    def test_a_descendant_holding_the_output_cannot_outlive_the_budget(self):
        original = cs._deadline
        cs._deadline = time.monotonic() + 0.2
        try:
            start = time.monotonic()
            result = cs.call(['/bin/sh', '-c', 'sleep 2 & printf x'], None, {}, count=True)
            self.assertEqual(result[1:], ('time budget', None))
            self.assertLess(time.monotonic() - start, 1.5)
        finally:
            cs._deadline = original

    def test_nothing_a_call_started_keeps_running_after_it(self):
        marker = self.dir / 'late'
        wall, error, _ = cs.call(['/bin/sh', '-c', f'(sleep 0.3; touch {marker}) & exit 0'], None, {})
        self.assertIsNone(error)
        time.sleep(0.5)
        self.assertFalse(marker.exists())

    def test_budget_spent_before_a_call(self):
        log = self.dir / 'log'
        slow = executable(self.dir, 'slow2', f'echo run >> {log}\n')
        original = cs._deadline
        cs._deadline = time.monotonic() - 1
        try:
            self.assertEqual(cs.call([str(slow)], None, {})[1], 'time budget')
            self.assertFalse(log.exists())
        finally:
            cs._deadline = original

    def test_a_watchdog_ends_a_call_that_runs_too_long(self):
        original = cs.CALL_TIMEOUT
        cs.CALL_TIMEOUT = 0.2
        try:
            self.assertEqual(cs.call(['sleep', '5'], None, {})[1:], ('timeout', None))
        finally:
            cs.CALL_TIMEOUT = original

    def test_standard_output_must_be_written_by_both_and_about_the_same_size(self):
        ref = executable(self.dir, 'ref', 'head -c 1000 /dev/zero\n')
        for body, failure in (('head -c 1005 /dev/zero\n', None), ('head -c 500 /dev/zero\n', 'output size differs'),
                              ('exit 0\n', 'no output')):
            core = executable(self.dir, 'core', body)
            self.assertEqual(cs.time_pair([str(core)], [str(ref)], None, {}, rounds=1)[1], failure, body)

    def test_a_refusal_is_recorded_not_timed(self):
        core = executable(self.dir, 'core', 'exit 4\n')
        ref = executable(self.dir, 'ref', 'exit 0\n')
        self.assertEqual(cs.time_pair([str(core)], [str(ref)], None, {}, rounds=1), (None, 'coreav refused (other)'))

    def test_an_encoder_call_must_write_its_output(self):
        target = self.dir / 'out.flac'
        core = executable(self.dir, 'core', f'echo x > {target}\n')
        ref = executable(self.dir, 'ref', 'exit 0\n')
        self.assertEqual(cs.time_pair([str(core)], [str(ref)], target, {}, rounds=1), (None, 'ffmpeg no output'))

    def test_paired_calls_alternate_and_give_medians(self):
        log = self.dir / 'log'
        core = executable(self.dir, 'core', f'echo c >> {log}; echo out\n')
        ref = executable(self.dir, 'ref', f'echo f >> {log}; echo out\n')
        medians, failure = cs.time_pair([str(core)], [str(ref)], None, {}, rounds=4)
        self.assertIsNone(failure)
        self.assertEqual(set(medians), {'coreav', 'ffmpeg'})
        self.assertEqual(log.read_text().split(), list('cf' + 'cf' 'fc' 'cf' 'fc'))

    def test_measure_runs_without_credentials_or_fallback_and_writes_no_hashes(self):
        media = self.dir / 'media'
        media.mkdir()
        files = []
        for i, cls in enumerate(['h264', 'h264', 'vp8', 'flac']):
            sha = f'{i:x}' * 64
            path = media / f'{sha}.mkv'
            path.write_bytes(b'x')
            files.append({'family': cls, 'sha256': sha, 'key': f'corpus/v1/{sha}', 'ext': 'mkv', 'path': str(path)})
        listing = self.dir / 'files.json'
        listing.write_text(json.dumps(files))
        oracle = self.dir / 'oracle'
        oracle.mkdir()
        probe = {'h264': {'codec_type': 'video', 'codec_name': 'h264', 'width': 320, 'height': 240,
                          'pix_fmt': 'yuv420p'},
                 'aac': {'codec_type': 'audio', 'codec_name': 'aac', 'profile': 'LC', 'sample_rate': '48000',
                         'channels': 2},
                 'vp8': {'codec_type': 'video', 'codec_name': 'vp8', 'width': 640, 'height': 360},
                 'flac': {'codec_type': 'audio', 'codec_name': 'flac', 'sample_rate': '44100', 'channels': 2}}
        cases = '\n'.join(
            f'  *{sha}*) echo \'{json.dumps({"streams": [probe["h264"], probe["aac"]] if cls == "h264" else [probe[cls]], "format": {"duration": "4.0"}})}\' ;;'
            for f in files for sha, cls in [(f['sha256'], f['family'])])
        derived = json.dumps({'streams': [probe['flac']], 'format': {'duration': '60.0'}})
        executable(oracle, 'ffprobe', f'for last; do :; done\ncase "$last" in\n{cases}\n  *derived-*) echo \'{derived}\' ;;\nesac\n')
        executable(oracle, 'ffmpeg', 'if [ "$1" = -version ]; then echo "ffmpeg version test"; exit 0; fi\necho out\n'
                                     'for last; do :; done\ncase "$last" in *.flac|*.mkv|*.wav) echo x > "$last";; esac\n')
        envlog = self.dir / 'env'
        coreav = executable(self.dir, 'coreav', f'env >> {envlog}\necho out\n'
                                                'for last; do :; done\ncase "$last" in *.flac|*.mkv) echo x > "$last";; esac\n'
                                                'case "$*" in *-c:v\\ ffv1*) echo "FFV1: unsupported chroma sample location in $last" >&2; exit 4;; esac\n')
        out = self.dir / 'timing.json'
        os.environ['R2_SECRET_ACCESS_KEY'] = 'secret'
        try:
            cs.main_args(['measure', '--files', str(listing), '--coreav', str(coreav), '--oracle', str(oracle),
                          '--work', str(self.dir / 'work'), '--out', str(out)])
        finally:
            del os.environ['R2_SECRET_ACCESS_KEY']
        env = envlog.read_text()
        self.assertNotIn('R2_SECRET_ACCESS_KEY', env)
        self.assertIn(f"COREAV_FALLBACK={self.dir / 'work' / 'no-fallback'}", env)
        text = out.read_text()
        self.assertIsNone(SHA.search(text))
        floors = json.loads(text)['startup_s']
        self.assertEqual(set(floors), {'coreav', 'ffmpeg'})
        self.assertTrue(all(isinstance(v, float) for v in floors.values()))
        arm = json.loads(text)['rows'][0]['arms']['1']
        self.assertTrue(arm['near_startup'])
        self.assertGreater(arm['ffmpeg_s'], 0)
        rows = {r['id']: r for r in json.loads(text)['rows']}
        self.assertEqual(rows['h264-decode-native']['arms']['1']['inputs'], 2)
        self.assertEqual(rows['aac-decode-native']['arms']['default']['inputs'], 2)
        self.assertEqual(rows['flac-encode-native']['arms']['default']['inputs'], 3)
        self.assertEqual(rows['pcm-decode-native']['arms']['default']['inputs'], 3)
        self.assertEqual([i.get('derived') is not None for i in rows['flac-decode-native']['inputs']], [False, True, True])
        self.assertEqual(rows['ffv1-encode-native']['skipped'], {'coreav refused (chroma sample location)': 2})
        self.assertEqual(rows['vp8-decode-libvpx']['arms']['default']['inputs'], 1)
        self.assertEqual(rows['av1-decode-dav1d']['arms'], {})
        self.assertEqual([i['label'] for i in rows['h264-decode-native']['inputs']], ['h264-1', 'h264-2'])


def x264_results():
    """Every arm has its own time, size and count, so a figure read from another arm differs."""
    timing, quality = [], []
    for label in ('A', 'B', 'C', 'D', 'E'):
        for q in (22, 28):
            for threads, slower in (('1', 1.0), ('default', 1.25)):
                for arm, wall in (('native-candidate-crf', 2.0 * slower), ('native-candidate', 1.5), ('x264-medium', 1.0),
                                  ('x264-medium-psnr', 0.8), ('x264-matched', 0.5), ('x264-medium-avx2', 1.1),
                                  ('x264-matched-avx2', 0.6)):
                    for warmup in (True, False, False):
                        timing.append({'input': label, 'q': q, 'threads': threads, 'arm': arm, 'wall': wall,
                                       'encode': None, 'warmup': warmup, 'stream_matches': True})
        for q in (22, 28, 34, 40):
            for arm, size in (('native-candidate-crf', 1.2), ('native-candidate', 1.5), ('x264-medium', 1.0),
                              ('x264-medium-psnr', 0.8), ('x264-matched', 2.0)):
                quality += [{'input': label, 'q': q, 'arm': arm, 'threads': threads, 'bytes': round(1e6 * size * 2 ** (-q / 6)),
                             'planes': {p: {'sse': 1, 'psnr': 60 - q / 2} for p in 'yuv'}} for threads in ('1', 'default')]
    instructions = [{'input': label, 'q': q, 'arm': arm, 'instructions': count}
                    for label in 'ABCDE' for q in (22, 28)
                    for arm, count in (('native-candidate-crf', 300), ('native-candidate', 200), ('x264-medium', 100), ('x264-matched', 50))]
    return {'candidate': 'a' * 40, 'baseline': None, 'host': {'cpu': 'Test CPU', 'logical_cpus': 4},
            'quality': quality, 'timing': timing, 'instructions': instructions, 'gop': 'default', 'complete': True}


def timing_doc():
    return {'measured_utc': '2026-12-22T19:00:00Z', 'ffmpeg': 'ffmpeg version 9.0.2', 'host': {'cpu': 'Test CPU'},
            'startup_s': {'coreav': 0.002, 'ffmpeg': 0.03},
            'rows': [{'id': 'h264-decode-native', 'codec': 'H.264', 'direction': 'decode', 'work': 'w',
                      'arms': {'1': {'ratio': 0.9, 'range': [0.8, 1.0], 'inputs': 4, 'faster': 3,
                                     'coreav_s': 0.9, 'ffmpeg_s': 1.0, 'near_startup': False},
                               'default': {'ratio': 0.8, 'range': [0.7, 0.9], 'inputs': 4, 'faster': 4,
                                           'coreav_s': 0.4, 'ffmpeg_s': 0.5, 'near_startup': False}},
                      'inputs': [], 'skipped': {}},
                     {'id': 'vp8-decode-libvpx', 'codec': 'VP8', 'direction': 'decode', 'work': 'w',
                      'arms': {}, 'inputs': [], 'skipped': {'coreav refused': 8}}]}


RUN = {'workflow': 'ci-full.yml', 'event': 'schedule', 'conclusion': 'success', 'run_id': 7,
       'head_sha': 'b' * 40, 'date': '2026-12-22T00:00:00Z'}


class Document(unittest.TestCase):
    def setUp(self):
        self.dir = Path(tempfile.mkdtemp())
        (self.dir / 'x.json').write_text(json.dumps(x264_results()))
        (self.dir / 't.json').write_text(json.dumps(timing_doc()))
        (self.dir / 'r.json').write_text(json.dumps({'ci-full.yml': RUN, 'h264-encoder.yml': None}))

    def assemble(self, run_id=99, **paths):
        args = dict(x264=str(self.dir / 'x.json'), timing=str(self.dir / 't.json'), runs=str(self.dir / 'r.json'))
        args.update(paths)
        argv = ['assemble', '--main-sha', 'c' * 40, '--run-id', str(run_id), '--out', str(self.dir / 's.json')]
        for k, v in args.items():
            argv += [f'--{k}', v]
        cs.main_args(argv)
        return json.loads((self.dir / 's.json').read_text())

    def test_rows_carry_the_measured_speed_x264_numbers_and_the_latest_run(self):
        doc = self.assemble()
        rows = {r['id']: r for r in doc['rows']}
        self.assertEqual(rows['h264-encode-native']['speed']['ratio'], 2.0)
        self.assertEqual(rows['h264-encode-native']['speed']['ratio_instructions'], 3.0)
        self.assertEqual(rows['h264-encode-native']['speed']['rate'], 'CRF on both sides')
        self.assertEqual(rows['h264-encode-native']['speed']['fixed_qp'],
                         {'vs_medium_1t': {'ratio': 1.5, 'rate': 'native at a fixed QP, x264 at a CRF'},
                          'vs_matched_1t': {'ratio': 3.0, 'rate': 'fixed QP on both sides'}})
        compression = rows['h264-encode-native']['compression']
        self.assertEqual((compression['rate'], compression['fixed_qp']['rate']), ('CRF on both sides', 'fixed QP on both sides'))
        for figures, percent in ((compression['bd_rate_pct'], 50), (compression['vs_medium_default_pct'], 20),
                                 (compression['fixed_qp']['vs_matched_pct'], -25)):
            self.assertEqual(set(figures), {'y', 'u', 'v', 'weighted'})
            for value in figures.values():
                self.assertAlmostEqual(value, percent, delta=0.1)
        self.assertEqual(rows['h264-encode-native']['speed']['ratio_vs_medium_psnr_1t'], 2.5)
        self.assertIn('| h264-encode-native | 2.000 | 1 | 2.500 | CRF on both sides |', cs.table(doc))
        self.assertEqual(rows['h264-decode-native']['speed']['ratio'], 0.9)
        self.assertEqual(rows['h264-decode-native']['speed']['threads'], 1)
        self.assertEqual(rows['h264-decode-native']['speed']['ratio_default_threads'], 0.8)
        self.assertEqual((rows['h264-decode-native']['speed']['coreav_s'], rows['h264-decode-native']['speed']['ffmpeg_s'],
                          rows['h264-decode-native']['speed']['near_startup']), (0.9, 1.0, False))
        self.assertEqual(rows['h264-decode-native']['latest_run'], RUN)
        self.assertNotIn('vp8-decode-libvpx', rows)
        metrics = sorted((h['metric'], h['codec'], str(h.get('threads'))) for h in doc['history'])
        self.assertEqual(metrics, [('bd_rate_pct_vs_x264_medium_psnr_y', 'H.264', 'None'), ('speed_vs_ffmpeg', 'H.264', '1'), ('speed_vs_ffmpeg', 'H.264', 'default'),
                                   ('speed_vs_x264_medium_1t', 'H.264', 'None')])
        self.assertEqual(rows['h264-encode-native']['speed']['timed'], cs.X264_TIMED)
        self.assertEqual([h['rate'] for h in doc['history'] if h['metric'].startswith('bd_rate')], [cs.X264_RATE])
        self.assertEqual([(h.get('timed'), h.get('rate')) for h in doc['history'] if h['metric'] == 'speed_vs_x264_medium_1t'],
                         [(cs.X264_TIMED, cs.X264_RATE)])
        for h in doc['history']:
            self.assertEqual((h['run_id'], h['main_sha'], h['commit']), (99, 'c' * 40, 'c' * 8))

    def test_missing_parts_leave_their_rows_out(self):
        doc = self.assemble(x264=str(self.dir / 'absent.json'), timing=str(self.dir / 'absent.json'))
        self.assertEqual([r['id'] for r in doc['rows']], ['h264-decode-native'])
        self.assertEqual(set(doc['rows'][0]), {'id', 'latest_run'})
        self.assertIn('ci-full.yml success', cs.table(doc))

    def dashboard(self):
        return {'updated_utc': 'old', 'main_sha': 'd' * 40, 'rows': [
            {'id': 'h264-decode-native', 'codec': 'H.264', 'direction': 'decode',
             'correctness': {'status': 'bit-exact', 'detail': 'kept'},
             'speed': {'ratio': 0.959, 'threads': 1, 'measured_utc': '2026-11-04', 'source': 'old'},
             'notes': 'kept'},
            {'id': 'h264-encode-native', 'codec': 'H.264', 'direction': 'encode', 'speed': {'ratio': None}}],
            'history': [{'codec': 'H.264', 'direction': 'encode', 'metric': 'speed_vs_x264_medium_1t', 'ratio': 1.9}]}

    def test_merge_replaces_speed_keeps_descriptions_and_appends_history_once(self):
        status = self.assemble()
        merged = cs.merge(self.dashboard(), status)
        row = merged['rows'][0]
        self.assertEqual(row['speed']['ratio'], 0.9)
        self.assertEqual(row['correctness'], {'status': 'bit-exact', 'detail': 'kept', 'latest_run': RUN})
        self.assertEqual(row['notes'], 'kept')
        self.assertEqual((merged['main_sha'], merged['weekly_run_id']), ('c' * 40, 99))
        earlier = [h for h in merged['history'] if h.get('basis') == 'earlier measurement']
        self.assertEqual([(h['ratio'], h['date']) for h in earlier], [(0.959, '2026-11-04')])
        self.assertEqual(len(merged['history']), 1 + 1 + 4)
        self.assertEqual([h.get('timed') for h in merged['history'] if h['metric'] == 'speed_vs_x264_medium_1t'],
                         [None, cs.X264_TIMED])
        again = cs.merge(merged, status)
        self.assertEqual(again['history'], merged['history'])
        later = cs.merge(merged, self.assemble(run_id=100))
        self.assertEqual(len(later['history']), len(merged['history']) + 4)

    def test_merge_marks_a_weekly_row_without_a_new_result_stale(self):
        merged = cs.merge(self.dashboard(), self.assemble())
        merged['rows'].append({'id': 'av1-decode-native', 'codec': 'AV1', 'direction': 'decode',
                               'speed': {'ratio': 1.7, 'stale': False}})
        rows = lambda doc: {r['id']: r for r in doc['rows']}
        later = rows(cs.merge(merged, self.assemble(run_id=100, x264=str(self.dir / 'absent.json'))))
        for part in ('speed', 'compression'):
            carried = later['h264-encode-native'][part]
            self.assertIs(carried['stale'], True)
            self.assertEqual(carried['stale_reason'], f"codec-status run 100 at main {'c' * 8}: the run against x264 left no results")
            self.assertEqual({**carried, 'stale': False, 'stale_reason': None},
                             {**merged['rows'][1][part], 'stale': False, 'stale_reason': None})
        self.assertIs(later['h264-decode-native']['speed']['stale'], False)
        self.assertIs(later['av1-decode-native']['speed']['stale'], False)
        renewed = rows(cs.merge({**merged, 'rows': list(later.values())}, self.assemble(run_id=101)))
        self.assertIs(renewed['h264-encode-native']['speed']['stale'], False)
        self.assertNotIn('stale_reason', renewed['h264-encode-native']['speed'])
        self.assertNotIn('stale', renewed['h264-encode-native']['compression'])

    def test_a_result_with_a_missing_cell_leaves_the_row_out_and_says_which(self):
        def without(kind, arm):
            results = x264_results()
            results[kind] = [c for c in results[kind] if not (c['arm'] == arm and c['input'] == 'E')]
            return results

        apart = x264_results()
        for c in apart['quality']:
            if c['arm'] == 'x264-medium-psnr' and c['input'] == 'B':
                c['planes'] = {p: {'sse': 1, 'psnr': 200 - c['q']} for p in 'yuv'}
        for results, reason in [
                (without('timing', 'native-candidate-crf'), 'no timing result for native-candidate-crf E 22 1 (4 cells missing)'),
                (without('quality', 'native-candidate-crf'), 'no quality result for native-candidate-crf E 22 1 (8 cells missing)'),
                (without('instructions', 'native-candidate-crf'), 'no instruction result for native-candidate-crf E 22 (2 cells missing)'),
                (apart, 'no BD-rate against x264-medium-psnr@1 for B')]:
            with self.subTest(reason=reason):
                (self.dir / 'y.json').write_text(json.dumps(results))
                doc = self.assemble(run_id=100, x264=str(self.dir / 'y.json'))
                self.assertNotIn('h264-encode-native', [r['id'] for r in doc['rows']])
                self.assertFalse([h for h in doc['history'] if 'x264' in h['metric']])
                self.assertIn(f'h264-encode-native has no new result: {reason}.', cs.table(doc))
                carried = cs.merge(cs.merge(self.dashboard(), self.assemble()), doc)['rows'][1]
                self.assertEqual((carried['speed']['ratio'], carried['speed']['stale']), (2.0, True))
                self.assertIn(reason, carried['speed']['stale_reason'])

    def test_merge_refuses_rows_it_cannot_place(self):
        status = self.assemble()
        dashboard = self.dashboard()
        del dashboard['rows'][1]['id']
        with self.assertRaisesRegex(SystemExit, 'has no id'):
            cs.merge(dashboard, status)
        dashboard = self.dashboard()
        dashboard['rows'].pop(1)
        with self.assertRaisesRegex(SystemExit, 'no dashboard row has id h264-encode-native'):
            cs.merge(dashboard, status)


class Runs(unittest.TestCase):
    def test_a_scheduled_run_comes_first_then_a_main_push(self):
        asked = []

        def fetch(path):
            asked.append(path)
            if 'event=schedule' in path:
                return {'workflow_runs': []}
            return {'workflow_runs': [{'id': 5, 'conclusion': 'failure', 'head_sha': 'e' * 40,
                                       'created_at': '2026-12-21T00:00:00Z'}]}
        run = cs.latest_run(fetch, 'o/r', 'h264-encoder.yml')
        self.assertEqual((run['event'], run['conclusion'], run['run_id']), ('push', 'failure', 5))
        self.assertTrue(all('branch=main' in p and 'status=completed' in p for p in asked))

    def test_every_listed_workflow_exists_and_every_row_id_is_known(self):
        ids = {r.id for r in cs.ROWS} | {'h264-encode-native', 'hevc-decode-native', 'av1-encode-svt',
                                          'vp9-decode-native', 'images-encode-native'}
        for workflow, rows in cs.CORRECTNESS.items():
            self.assertTrue((WORKFLOW.parent / workflow).exists(), workflow)
            self.assertLessEqual(set(rows), ids)


class Workflow(unittest.TestCase):
    def test_credentials_reach_only_the_fetch_step(self):
        text = WORKFLOW.read_text(encoding='utf-8')
        steps = re.split(r'\n      - ', text)
        holders = [s.splitlines()[0] for s in steps if 'secrets.' in s]
        self.assertEqual(holders, ['name: Choose and fetch the inputs'])
        fetch = next(s for s in steps if s.startswith('name: Choose and fetch the inputs'))
        self.assertNotIn('coreav', fetch.split('run:', 1)[1].replace('codec_status.py', ''))
        self.assertIn('secrets: inherit', text)

    def test_the_measured_commit_is_main_and_the_schedule_is_monday_evening(self):
        text = WORKFLOW.read_text(encoding='utf-8')
        self.assertIn("cron: '0 18 * * 1'", text)
        self.assertIn('refs/heads/main', text)
        self.assertIn('candidate: ${{ needs.main.outputs.sha }}', text)
        self.assertIn('workflow_call:', (WORKFLOW.parent / 'h264-x264-reference.yml').read_text(encoding='utf-8'))

    def test_the_weekly_x264_row_measures_only_the_default_gop_basis(self):
        self.assertIn('gop32: false', WORKFLOW.read_text(encoding='utf-8'))
        self.assertIn("fromJSON(inputs.gop32 && '[\"default\", \"32\"]' || '[\"default\"]')",
                      (WORKFLOW.parent / 'h264-x264-reference.yml').read_text(encoding='utf-8'))


if __name__ == '__main__':
    unittest.main()
