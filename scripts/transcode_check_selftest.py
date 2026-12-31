#!/usr/bin/env python3
"""Self-test of the pure parts of scripts/transcode_check.py and scripts/transcode_speed.py: the salted order and
the budgeted selection, the exact timestamp comparisons, the PSNR log parser, the bootstrap, the round order, the
speed run's top-up and its gate. No FFmpeg, no corpus, no CoreAV.

    python3 -I scripts/transcode_check_selftest.py
"""
import argparse
import hashlib
import json
import os
import pathlib
import sys
import tarfile
import tempfile
import unittest
from fractions import Fraction
from types import SimpleNamespace
from unittest import mock

HERE = os.path.dirname(os.path.abspath(__file__))
sys.path.insert(0, HERE)
import transcode_check as tc  # noqa: E402
import transcode_speed as ts  # noqa: E402


def entry(i):
    return {'sha256': hashlib.sha256(str(i).encode()).hexdigest(), 'ext': 'mp4', 'size': 1, 'key': f'k{i}'}


class Selection(unittest.TestCase):
    def test_salted_order(self):
        sha = '0' * 64
        self.assertEqual(tc.salted(sha), hashlib.sha256(('coreav-transcode-v1:' + sha).encode()).hexdigest())
        self.assertNotEqual(tc.salted(sha), tc.salted(sha, ts.SALT))
        es = [entry(i) for i in range(50)]
        a = [e['sha256'] for e in sorted(es, key=lambda e: tc.salted(e['sha256']))]
        b = [e['sha256'] for e in sorted(reversed(es), key=lambda e: tc.salted(e['sha256']))]
        self.assertEqual(a, b)

    def probes(self, specs):
        """specs: {i: (codec, seconds, pixel_frames)}."""
        table = {entry(i)['sha256']: s for i, s in specs.items()}

        def probe_of(e):
            codec, seconds, pf = table[e['sha256']]
            if codec is None:
                return {'status': 'probe_failed'}
            return {'status': 'ok', 'codec': codec, 'seconds': seconds, 'pixel_frames': pf, 'height': 720}
        return probe_of

    def test_budget_skips_and_goes_on(self):
        specs = {i: ('h264', 10, 40) for i in range(10)}
        es = [entry(i) for i in range(10)]
        order = sorted(es, key=lambda e: tc.salted(e['sha256']))
        # The third file in order is too big for what is left; a later small one still fits.
        big = order[2]['sha256']
        specs = {i: ('h264', 10, 90 if entry(i)['sha256'] == big else 40) for i in range(10)}
        chosen, apart, rest = tc.select_class(es, self.probes(specs), 'h264', max_files=3, budget=130)
        self.assertEqual([e['sha256'] for e, _ in chosen], [order[0]['sha256'], order[1]['sha256'],
                                                              order[3]['sha256']])
        self.assertEqual(apart['over budget'], 1)
        self.assertEqual([e['sha256'] for e, _ in rest], [big])  # probing stops at max_files

    def test_reasons_and_other_classes(self):
        specs = {0: ('h264', 121, 1), 1: ('hevc', 10, 1), 2: ('mpeg4', 10, 1), 3: (None, 0, 0), 4: ('h264', 120, 1),
                 5: ('h264', 0.5, 1)}
        es = [entry(i) for i in specs]
        chosen, apart, _ = tc.select_class(es, self.probes(specs), 'h264')
        self.assertEqual(len(chosen), 2)            # 120 s is in, 121 s is out
        self.assertEqual(apart['video longer than 120 s'], 1)
        self.assertEqual(apart['not_allowlisted:mpeg4'], 1)
        self.assertEqual(apart['probe_failed'], 1)
        self.assertNotIn('hevc', str(apart))        # counted in its own class
        chosen, apart, _ = tc.select_class(es, self.probes(specs), 'h264', min_seconds=1)
        self.assertEqual(len(chosen), 1)
        self.assertEqual(apart['video shorter than 1 s'], 1)

    def test_probe_rest_collects_every_eligible_file(self):
        specs = {i: ('vp9', 10, 10) for i in range(8)}
        es = [entry(i) for i in range(8)]
        chosen, _, rest = tc.select_class(es, self.probes(specs), 'vp9', max_files=3, budget=1e9, probe_rest=True)
        self.assertEqual((len(chosen), len(rest)), (3, 5))


class Timestamps(unittest.TestCase):
    def test_same_time_base_is_exact(self):
        r = tc.compare_frames('1/12800', [512, 1024, 1536], '1/12800', [0, 512, 1024])
        self.assertTrue(r['ok'])
        r = tc.compare_frames('1/12800', [512, 1024, 1536], '1/12800', [0, 512, 1025])
        self.assertFalse(r['ok'])

    def test_repeated_times_are_expected_moved(self):
        # WebM blocks whose millisecond times repeat: each repeat one tick after the frame before, while
        # that is below the next source time.
        self.assertEqual(tc.moved_repeats([9580, 9580, 9580, 9929]), ([9580, 9581, 9582, 9929], 2, 0))
        self.assertEqual(tc.moved_repeats([0, 1, 1, 2, 3, 3, 4]), ([0, 1, 2, 3, 4], 0, 2))
        self.assertEqual(tc.moved_repeats([0, 10, 10, 10]), ([0, 10, 11, 12], 2, 0))
        # A time below the one before is not moved: the counts or the times differ.
        self.assertEqual(tc.moved_repeats([0, 5, 3]), ([0, 5, 3], 0, 0))
        r = tc.compare_frames('1/1000', [7863, 9580, 9580, 9929], '1/1000', [0, 1717, 1718, 2066])
        self.assertTrue(r['ok'])
        self.assertEqual((r['moved'], r['not_expected']), (1, 0))
        r = tc.compare_frames('1/1000', [7863, 9580, 9580, 9929], '1/1000', [0, 1717, 1717, 2066])
        self.assertFalse(r['ok'])

    def test_other_time_base_within_half_a_tick(self):
        # Source 1/1000, output 1/90000: half a source tick is 45 output ticks.
        src = [0, 33, 67, 100]
        ok = [0, 33 * 90 + 45, 67 * 90 - 45, 9000]
        self.assertTrue(tc.compare_frames('1/1000', src, '1/90000', ok)['ok'])
        bad = [0, 33 * 90 + 46, 67 * 90, 9000]
        r = tc.compare_frames('1/1000', src, '1/90000', bad)
        self.assertFalse(r['ok'])
        self.assertEqual(r['worst'], '23/45000')
        self.assertEqual(r['worst_frame'], 1)

    def test_counts_and_missing(self):
        self.assertEqual(tc.compare_frames('1/25', [0, 1], '1/25', [0])['reason'], 'frame counts differ')
        self.assertFalse(tc.compare_frames('1/25', [0, None], '1/25', [0, 1])['ok'])
        self.assertFalse(tc.compare_frames('1/25', [], '1/25', [])['ok'])

    def test_av_offset(self):
        f = Fraction
        self.assertTrue(tc.compare_offset(f(1, 2), f(0), f(1, 2) + f(1, 1000), f(0))['ok'])
        self.assertFalse(tc.compare_offset(f(1, 2), f(0), f(1, 2) + f(1001, 1000000), f(0))['ok'])
        self.assertFalse(tc.compare_offset(None, f(0), f(0), f(0))['ok'])

    def test_audio(self):
        src = ('1/44100', [{'pts': -1024, 'dts': -1024, 'duration': 1024, 'data_hash': 'MD5:a'},
                           {'pts': 0, 'dts': 0, 'duration': 1024, 'data_hash': 'MD5:b'}])
        out = ('1/44100', [dict(p) for p in src[1]])
        remux = ('1/88200', [{'pts': -2048, 'dts': -2048, 'duration': 2048}, {'pts': 0, 'dts': 0, 'duration': 2048}])
        self.assertTrue(tc.compare_audio(src, out, remux)['ok'])
        out[1][1]['data_hash'] = 'MD5:c'
        self.assertEqual(tc.compare_audio(src, out, remux)['reason'], 'packet data differs')
        out[1][1]['data_hash'] = 'MD5:b'
        remux[1][1]['duration'] = 2047
        r = tc.compare_audio(src, out, remux)
        self.assertEqual((r['reason'], r['packet']), ('duration differs from coreav remux', 1))
        self.assertFalse(tc.compare_audio(src, out, None)['ok'])

    def test_a_copied_sound_stream_moves_on_the_clocks_of_its_files(self):
        f = Fraction
        self.assertEqual(tc.nearest(f(7, 10), f(1)), [1])
        self.assertEqual(tc.nearest(f(-7, 10), f(1)), [-1])
        self.assertEqual(tc.nearest(f(1, 2), f(1)), [0, 1])
        self.assertEqual(tc.nearest(f(3), f(1)), [3])

        def ticks(tick, source_start, start, cut):
            return [t * 44100 for t in tc.moved_starts((tick, source_start), start, '1/44100', f(cut, 44100))]
        # MP4, whose sound clock holds every start.
        self.assertEqual(ticks('1/44100', f(21026, 44100), f('0.476780'), 0), [0])
        # Matroska, sound first, with 1024 samples cut before its start: also at 5 ms, halfway between two ticks.
        self.assertEqual(ticks('1/1000', f(477, 1000), f(477, 1000), 1024), [-1024])
        self.assertEqual(ticks('1/1000', f(5, 1000), f(5, 1000), 1024), [-1024])
        # Sound after the picture: the output plays from its first packet, 400 ms less those samples, in milliseconds.
        self.assertEqual(ticks('1/1000', f(900, 1000), f(500, 1000), 1024), [16626])
        # The start lies between the first packet and the sound that is played: 9 ms, less 1024 samples.
        self.assertEqual(ticks('1/1000', f(690, 1000), f(681, 1000), 1024), [-627])

    def test_an_edit_list_states_the_delay_of_its_own_stream(self):
        movie = {'movie_timescale': 1000, 'tracks': [{'edits': None}, {'edits': [(20, -1, 1), (3, -1, 1), (9, 0, 1)]}]}
        with mock.patch.object(tc.track_boxes, 'read_movie', return_value=movie):
            self.assertEqual(tc.stated_delay('a.mp4', 0), (0, Fraction(1, 1000)))
            self.assertEqual(tc.stated_delay('a.mp4', 1), (Fraction(23, 1000), Fraction(1, 1000)))
            self.assertEqual(tc.stated_delay('a.mp4', 2), (0, None))

    def judge(self, frames, pts, printed='0.476780', passthrough=True, duration=1024, video=6400,
              sound=('1/44100', 21026, 21026), remux=(21026, 21026), movie=90000,
              edits=None, out_edits=((1, -1, 65536),), numbered=False, rate='25/1',
              average='25/1', source=None, oracle=None):
        """B2 and B3 of an output of a source whose video starts at tick `video` of 1/12800 s and whose `sound` has a
        time base, a start and a first packet; `remux`: the last two in the remux. `movie`: the ticks in a second of
        the output's movie clock. `edits`: the edit list of the source's video, in ticks of 1/90000 s, and
        `out_edits` that of the output's. `rate` and `average`: the source's `r_frame_rate` and
        `avg_frame_rate`. `source`: the times of its frames, where they are not 512 ticks apart. `numbered`: the
        command numbers the frames, and `oracle` has the times in FFmpeg's output of it, by default those of
        `frames`."""
        def packets(first, tick='1/44100', length=1024):
            return tick, [{'pts': first + 1024 * i, 'dts': first + 1024 * i, 'duration': length,
                           'data_hash': f'MD5:{i}'} for i in range(3)]

        def jrun(cmd, timeout=None):
            if 'remux' in cmd:
                return SimpleNamespace(returncode=0, stderr=b''), remuxed
            return SimpleNamespace(returncode=0, stderr=b''), documents[os.path.basename(cmd[-1])]

        def read_movie(path):
            timescale, video_edits = (90000, edits) if path == 'in.mp4' else (movie, out_edits)
            if timescale is None:
                raise tc.track_boxes.Unreadable('no moov')
            return {'movie_timescale': timescale, 'tracks': [{'edits': video_edits}, {'edits': None}]}

        videos = {'in.mp4': source or [video + 512 * i for i in range(3)], 'out.mp4': frames,
                  'ffmpeg.mp4': frames if oracle is None else oracle}
        sounds = {'in.mp4': packets(sound[2], sound[0]), 'out.mp4': packets(pts, length=duration),
                  'remux.mp4': packets(remux[1])}
        document = {'format': {'start_time': printed},
                    'streams': [{'index': 0, 'codec_type': 'video', 'time_base': '1/12800', 'start_pts': video,
                                 'r_frame_rate': rate, 'avg_frame_rate': average},
                                {'index': 1, 'codec_type': 'audio', 'time_base': sound[0], 'start_pts': sound[1]}]}
        remux_document = {'streams': [{'index': 1, 'time_base': '1/44100', 'start_pts': remux[0]}]}
        documents = {'in.mp4': document, 'out.mp4': document, 'remux.mp4': remux_document}
        remuxed = {'streams': [{'kind': 'video', 'stream_index': 0}, {'kind': 'audio', 'stream_index': 1}]}
        args = SimpleNamespace(ffprobe='ffprobe', coreav='coreav', decode_oracle=None)
        with tempfile.TemporaryDirectory() as temp, mock.patch.object(tc, 'jrun', side_effect=jrun), \
                mock.patch.object(tc, 'run', return_value=SimpleNamespace(returncode=0, stderr=b'')), \
                mock.patch.object(tc, 'video_bytes_and_rate', return_value=(1, 1)), \
                mock.patch.object(tc.track_boxes, 'read_movie', side_effect=read_movie), \
                mock.patch.object(tc, 'frames', side_effect=lambda _, path, select: ('1/12800', videos[path])), \
                mock.patch.object(tc, 'packets', side_effect=lambda _, path, select, data_hash=False:
                                  sounds[os.path.basename(path)]):
            layout = {'video': 0, 'audio': [1], 'videos': 1, 'streams': 2}
            res = tc.judge_output(args, tc.Source(args, 'in.mp4'), 'out.mp4', layout, 0, [1], pathlib.Path(temp),
                                  passthrough=passthrough, numbered='ffmpeg.mp4' if numbered else None)
        return res['B2']['ok'], res['B3']['ok']

    def test_passthrough_counts_from_the_start_of_the_file(self):
        self.assertEqual(self.judge([297, 809, 1321], 0), (True, True))
        # The times of the source, as every other command keeps them.
        self.assertEqual(self.judge([6400, 6912, 7424], 21026), (False, False))
        self.assertEqual(self.judge([6400, 6912, 7424], 21026, passthrough=False), (True, True))
        self.assertEqual(self.judge([297, 809, 1321], 0, passthrough=False), (True, False))
        # Both moved by one packet of sound too little, and the sound by one sample.
        self.assertEqual(self.judge([594, 1106, 1618], 1024), (False, False))
        self.assertEqual(self.judge([297, 809, 1321], 1), (True, False))
        # Moved apart: by less than B2's millisecond, and by a frame.
        self.assertEqual(self.judge([298, 810, 1322], 0), (False, True))
        self.assertEqual(self.judge([809, 1321, 1833], 0), (False, True))
        self.assertEqual(self.judge([297, 809, 1321], 0, duration=1023), (True, False))
        # The picture's nearest tick is the one after its time: 301.86 ticks.
        later = dict(printed='0.476417', sound=('1/44100', 21010, 21010), remux=(21010, 21010))
        self.assertEqual(self.judge([302, 814, 1326], 0, **later), (True, True))
        self.assertEqual(self.judge([301, 813, 1325], 0, **later), (False, True))
        # A movie clock of milliseconds holds 23 ms of the 23.22 ms: tick 294, not 297.
        self.assertEqual(self.judge([294, 806, 1318], 0, movie=1000), (True, True))
        for wrong in (293, 295, 297):
            self.assertEqual(self.judge([wrong, wrong + 512, wrong + 1024], 0, movie=1000), (False, True))
        self.assertEqual(self.judge([294, 806, 1318], 0), (False, True))
        # Without an empty edit the movie clock holds nothing: the frame's own clock does.
        for unedited in (None, ((90000, 0, 65536),)):
            self.assertEqual(self.judge([297, 809, 1321], 0, movie=1000, out_edits=unedited), (True, True))
            for wrong in (294, 296, 298):
                self.assertEqual(self.judge([wrong, wrong + 512, wrong + 1024], 0, movie=1000, out_edits=unedited),
                                 (False, True))
        for unreadable in (None, 0):
            self.assertEqual(self.judge([297, 809, 1321], 0, movie=unreadable), (False, True))
        # The source's edit list states 75339/90000 s, which ffprobe prints as tick 10715: 4419 ticks after the start.
        stated = dict(printed='0.788000', video=10715, sound=('1/1000', 788, 788), remux=(34751, 34751))
        delayed = [(75339, -1, 65536), (90000, 0, 65536)]
        self.assertEqual(self.judge([628, 1140, 1652], 0, edits=delayed, **stated), (True, True))
        self.assertEqual(self.judge([629, 1141, 1653], 0, edits=delayed, **stated), (False, True))
        self.assertEqual(self.judge([629, 1141, 1653], 0, edits=[(75339, 0, 65536)], **stated), (True, True))
        # A file that starts before 0 keeps its times.
        early = dict(printed='-0.023220', sound=('1/44100', -1024, -1024), remux=(-1024, -1024))
        self.assertEqual(self.judge([6400, 6912, 7424], -1024, **early), (True, True))
        self.assertEqual(self.judge([6697, 7209, 7721], 0, **early), (False, False))
        # Matroska's milliseconds: 477 is tick 21036 of the remux, and the output still starts at 0.
        matroska = dict(printed='0.477000', sound=('1/1000', 477, 454), remux=(21036, 20012))
        self.assertEqual(self.judge([294, 806, 1318], -1024, **matroska), (True, True))
        for wrong in (-1025, -1023):
            self.assertEqual(self.judge([294, 806, 1318], wrong, **matroska), (True, False))
        for wrong in (0, 20012):
            self.assertEqual(self.judge([294, 806, 1318], wrong, **matroska), (False, False))
        # 5 ms lies halfway between two ticks, and the remux still says how many samples were cut.
        half = dict(printed='0.005000', video=11482, sound=('1/1000', 5, -18), remux=(221, -803))
        self.assertEqual(self.judge([11418, 11930, 12442], -1024, **half), (True, True))
        self.assertEqual(self.judge([11418, 11930, 12442], -1023, **half), (True, False))
        self.assertEqual(self.judge([11418, 11930, 12442], -1024, **dict(half, remux=(None, -803))), (True, False))
        # A start that no stream has is not judged as 0.
        self.assertEqual(self.judge([297, 809, 1321], 0, printed='0.4'), (False, False))
        self.assertEqual(self.judge([6400, 6912, 7424], 21026, printed=None), (False, False))

    def test_a_late_video_gets_the_numbers_of_ffmpeg(self):
        def judge(frames, pts, **options):
            return self.judge(frames, pts, passthrough=False, numbered=True, **options)

        # 0.02322 s is 0.58 frames of 1/25 s, so the first frame gets number 1.
        self.assertEqual(judge([512, 1024, 1536], 0), (True, True))
        self.assertEqual(self.judge([512, 1024, 1536], 0, passthrough=False), (False, False))
        # The times of the source, those of passthrough, and the numbers beside it.
        self.assertEqual(judge([6400, 6912, 7424], 21026), (False, False))
        self.assertEqual(judge([297, 809, 1321], 0), (False, True))
        self.assertEqual(judge([0, 512, 1024], 0), (False, True))
        self.assertEqual(judge([1024, 1536, 2048], 0), (False, True))
        self.assertEqual(judge([513, 1025, 1537], 0), (False, True))
        self.assertEqual(judge([512, 1024, 1536], 1), (True, False))
        # The number depends on the rate.
        self.assertEqual(judge([0, 640, 1280], 0, rate='20/1'), (True, True))
        self.assertEqual(judge([512, 1024, 1536], 0, rate='0/0'), (False, True))
        # Above 210 listed frames a second and below 70 on average, it is the average: 5.57 frames of 1/240 s.
        fast = dict(rate='240/1', average='50/1')
        self.assertEqual(judge([256, 768, 1280], 0, **fast), (True, True))
        self.assertEqual(judge([320, 832, 1344], 0, **fast), (False, True))
        for shifted in (0, 512):
            self.assertEqual(judge([shifted, shifted + 512, shifted + 1024], 0, **fast), (False, True))
        for near in (dict(fast, average='70/1'), dict(fast, average='0/0')):
            self.assertEqual(judge([320, 800, 1280], 0, **near), (True, True))
            self.assertEqual(judge([256, 768, 1280], 0, **near), (False, True))
        self.assertEqual(judge([320, 832, 1344], 0, rate='200/1', average='50/1'), (True, True))
        self.assertEqual(judge([512, 1024, 1536], 0, printed='0.4'), (False, False))
        # A video that starts at 0 keeps its times.
        self.assertEqual(judge([0, 512, 1024], 21026, video=0), (True, True))
        self.assertEqual(judge([512, 1024, 1536], 21026, video=0), (False, True))

    def test_every_frame_gets_its_number_in_ffmpegs_output(self):
        def judge(frames, source, oracle, pts=0, **options):
            return self.judge(frames, pts, passthrough=False, numbered=True, source=source, oracle=oracle, **options)

        # Every fourth frame of the source is 0.33 frames late. FFmpeg's output has none of that.
        uneven = [6400 + 512 * i + (169 if i % 4 == 2 else 0) for i in range(8)]
        numbers = [512 * i for i in range(1, 9)]
        self.assertEqual(judge(numbers, uneven, numbers), (True, True))
        # The same first frame with the distances of the source.
        cadence = [t - uneven[0] + numbers[0] for t in uneven]
        self.assertEqual(judge(cadence, uneven, numbers), (False, True))
        # One frame at another number, one tick off, and one too few or too many.
        for at in range(8):
            for wrong in (numbers[at] + 512, numbers[at] + 1, numbers[at] - 1):
                self.assertEqual(judge(numbers[:at] + [wrong] + numbers[at + 1:], uneven, numbers), (False, True))
        self.assertEqual(judge(numbers[:-1], uneven, numbers), (False, True))
        self.assertEqual(judge(numbers + [4608], uneven, numbers), (False, True))
        # A number that FFmpeg left out, and all frames one number late in both outputs: the source gives the first.
        gap = numbers[:4] + [t + 512 for t in numbers[4:]]
        self.assertEqual(judge(gap, uneven, gap), (True, True))
        self.assertEqual(judge(numbers, uneven, gap), (False, True))
        late = [t + 512 for t in numbers]
        self.assertEqual(judge(late, uneven, late), (False, True))
        # An output of FFmpeg that is missing, or not at the rate.
        self.assertEqual(judge(numbers, uneven, []), (False, True))
        self.assertEqual(judge(cadence, uneven, cadence), (False, True))
        # The same for a video that starts at 0.
        start = [t - 6400 for t in uneven]
        first = [t - 512 for t in numbers]
        self.assertEqual(judge(first, start, first, 21026, video=0), (True, True))
        self.assertEqual(judge(start, start, first, 21026, video=0), (False, True))
        # Evenly spaced frames from 0 on keep their times, whatever FFmpeg does with them.
        self.assertEqual(judge(first, first, gap, 21026, video=0), (True, True))

    def test_half_a_frame_gets_the_next_number(self):
        for start, first in ((255, 0), (256, 512), (257, 512)):
            moved = tc.compare_first_number('1/12800', [start], '1/12800', [first], Fraction(0), Fraction(1, 25))
            self.assertTrue(moved['ok'], moved)


class NotCarried(unittest.TestCase):
    def test_only_codec_refusals_count(self):
        u = 'unsupported_feature'
        for message in ('unsupported: MP4 has no standard sample entry for Vorbis',
                        'unsupported: PCM audio is not copied to MP4',
                        'unsupported: AC-3 and E-AC-3 are not copied to MP4 by this remux',
                        'unsupported: audio other than AAC, MP3 or Opus in their MP4 sample entries'):
            self.assertTrue(tc.carried_none({'kind': u, 'message': message}), message)
        # A refusal for any other reason, or another kind, is a failure of the remux.
        self.assertFalse(tc.carried_none({'kind': u, 'message': 'unsupported: the edit list has more than one edit'}))
        self.assertFalse(tc.carried_none({'kind': u, 'message': 'no stream 3'}))
        self.assertFalse(tc.carried_none({'kind': 'invalid_structure', 'message': 'no standard sample entry'}))


class Parsing(unittest.TestCase):
    LOG = '\n'.join([
        '[Parsed_psnr_4 @ 0x1] PSNR y:42.026779 u:39.307836 v:39.058789 average:40.859132 min:39.818440 max:45.17',
        '[out#0/null @ 0x2]   Output stream #0:0 (video): 40 frames encoded; 40 packets muxed (17600 bytes); ',
        '[out#1/null @ 0x3]   Output stream #1:0 (video): 50 frames encoded; 50 packets muxed (22000 bytes); ',
        '[out#2/null @ 0x4]   Output stream #2:0 (video): 40 frames encoded; 40 packets muxed (17600 bytes); '])

    def test_psnr(self):
        self.assertEqual(tc.parse_psnr(self.LOG), (40.859132, [40, 50, 40]))
        self.assertEqual(tc.parse_psnr('PSNR y:inf u:inf v:inf average:inf min:inf max:inf')[0], float('inf'))
        self.assertEqual(tc.parse_psnr('nothing'), (None, [None, None, None]))

    def test_error_object(self):
        r = mock.Mock(stderr=b'warning\n{"schema":"coreav.error/1","kind":"unsupported"}\n', returncode=1)
        self.assertEqual(tc.error_of(r)['kind'], 'unsupported')
        r = mock.Mock(stderr=b'panic', returncode=101)
        self.assertEqual(tc.error_of(r), {'raw': 'panic', 'exit': 101})

    def test_arms(self):
        p = argparse.ArgumentParser()
        arms = tc.parse_arms(['x264=--encoder x264 --x264 "/a b/x264"'], p)
        self.assertEqual(arms, [('x264', ['--encoder', 'x264', '--x264', '/a b/x264'])])
        with self.assertRaises(SystemExit), mock.patch('sys.stderr'):
            tc.parse_arms(['baseline=--encoder ffmpeg'], p)


class Statistics(unittest.TestCase):
    def test_bootstrap(self):
        self.assertEqual(tc.bootstrap([1.0] * 7), (1.0, 1.0, 1.0))
        vals = [0.9, 1.0, 1.02, 1.03, 1.1, 1.2]
        a, b = tc.bootstrap(vals), tc.bootstrap(list(vals))
        self.assertEqual(a, b)
        self.assertLessEqual(a[1], a[0])
        self.assertLessEqual(a[0], a[2])
        self.assertEqual(tc.bootstrap([]), (None, None, None))

    def test_rotation(self):
        names = ['a', 'b', 'baseline']
        self.assertEqual([ts.rotation(names, r) for r in range(3)],
                         [['a', 'b', 'baseline'], ['b', 'baseline', 'a'], ['baseline', 'a', 'b']])


class SpeedRun(unittest.TestCase):
    """The top-up and the gate of transcode_speed.run, with the timing replaced."""

    def run_with(self, statuses, gates, files=2, reserve=6, not_uploaded=0):
        d = tempfile.mkdtemp()
        rows = lambda n, tag: [{'sha256': f'{tag}{i:063d}', 'ext': 'mp4', 'pixel_frames': 1, 'seconds': 2}
                               for i in range(n)]
        sel = {'params': {}, 'classes': {'vp8': {'files': rows(files, 'f'), 'reserve': rows(reserve, 'r'),
                                                 'apart': {}, 'reserve_not_uploaded': not_uploaded}}}
        pathlib.Path(d, 'sel.json').write_text(json.dumps(sel))
        for f in sel['classes']['vp8']['files'] + sel['classes']['vp8']['reserve']:
            pathlib.Path(d, f'{f["sha256"]}.mp4').write_bytes(b'')
        it = iter(statuses)

        def fake_time(args, f, path, tmp):
            s = next(it)
            ratio = {'timed': 1.0, 'arm_failed': float('inf')}.get(s)
            r = {'sha256': f['sha256'], 'status': 'timed' if ratio else s, 'ratios': {'a': ratio} if ratio else {},
                 'median_seconds': {'a': 1.0}, 'information_seconds': 1.0}
            if s == 'arm_failed':
                r['failed'] = {'a': {'exit': 101}}
            return r
        g = iter(gates)
        args = argparse.Namespace(selection=os.path.join(d, 'sel.json'), files=d, out=os.path.join(d, 'out'),
                                  tmp=os.path.join(d, 'tmp'), classes=['vp8'], arms=[('a', [])], ffmpeg='ffmpeg',
                                  ffprobe='ffprobe', coreav='coreav', gate='g', decode_oracle=None,
                                  preflight=None, allow_non_tmpfs=False)
        with mock.patch.object(ts, 'time_file', fake_time), mock.patch.object(ts, 'preflight', lambda a, t: None), \
                mock.patch.object(ts, 'gate', lambda a, t, w: {'which': w, 'times': [], 'median': next(g)}), \
                mock.patch.object(ts, 'host', lambda a: {'tmp_filesystem': 'tmpfs'}), mock.patch('builtins.print'):
            rc = ts.run(args)
        rep = json.loads(pathlib.Path(d, 'out', 'summary.json').read_text())
        return rc, rep

    def test_topup_until_five_timed(self):
        rc, rep = self.run_with(['timed', 'refused', 'timed', 'baseline_failed', 'timed', 'timed', 'timed',
                                 'timed'], [1.0, 1.03])
        self.assertEqual(rc, 0)
        v = rep['arms']['a']['vp8']
        self.assertEqual((v['timed'], v['topup']), (5, 4))  # 1 of the 2 selected, 4 of 5 reserve
        self.assertEqual(v['apart'], {'refused: None': 1, 'baseline_failed: None': 1})

    def test_failed_arm_is_judged_at_infinity(self):
        # A failure of the arm is not replaced by the top-up: it is a timed file whose ratio is +inf.
        rc, rep = self.run_with(['timed', 'arm_failed', 'arm_failed', 'arm_failed', 'timed', 'timed'],
                                [1.0, 1.0], files=2, reserve=6)
        v = rep['arms']['a']['vp8']
        self.assertEqual((v['timed'], v['topup'], v['failed']), (5, 3, 3))
        self.assertEqual(v['median_ratio'], float('inf'))
        self.assertFalse(v['met'])
        self.assertEqual(rc, 1)

    def test_reserve_used_up(self):
        rc, rep = self.run_with(['timed', 'refused', 'timed'], [1.0, 1.0], files=2, reserve=1)
        v = rep['arms']['a']['vp8']
        self.assertEqual(v['timed'], 2)
        self.assertTrue(v['reserve_used_up'])
        self.assertNotIn('topup_not_honoured', v)
        rc, rep = self.run_with(['timed', 'refused', 'timed'], [1.0, 1.0], files=2, reserve=1, not_uploaded=4)
        self.assertEqual(rep['arms']['a']['vp8']['topup_not_honoured'], {'eligible_files_not_here': 4})
        self.assertEqual(rc, 1)

    def test_gate_drift_voids(self):
        rc, rep = self.run_with(['timed'] * 5, [1.0, 1.051], files=5, reserve=0)
        self.assertEqual(rc, 3)
        self.assertTrue(rep['void'])


class Layout(unittest.TestCase):
    def test_encoded_stream_keeps_its_place(self):
        summary = {'video': {'stream_index': 2}, 'audio': [{'stream_index': 1}, {'stream_index': 4}],
                   'other': [{'stream_index': 0, 'kind': 'video'}, {'stream_index': 3, 'kind': 'subtitle'}]}
        self.assertEqual(tc.output_layout(summary), {'video': 2, 'audio': [1, 4], 'videos': 2, 'streams': 5})
        self.assertEqual(tc.output_layout({'video': {'stream_index': 0}, 'audio': []}),
                         {'video': 0, 'audio': [], 'videos': 1, 'streams': 1})
        self.assertEqual(tc.baseline_layout([3, 5]), {'video': 0, 'audio': [1, 2], 'videos': 1, 'streams': 3})

    def test_attached_picture_is_no_track(self):
        # A copied `udta` with a cover image: ffprobe lists the image as a second video stream.
        layout = {'video': 0, 'audio': [], 'videos': 1, 'streams': 1}
        h264 = {'index': 0, 'codec_type': 'video', 'codec_name': 'h264', 'disposition': {'attached_pic': 0}}
        cover = {'index': 1, 'codec_type': 'video', 'codec_name': 'mjpeg', 'disposition': {'attached_pic': 1}}
        self.assertTrue(tc.streams_read([h264, cover], layout, 0))
        self.assertTrue(tc.streams_read([h264], layout, 0))
        # A second video track is still one too many, and a cover image still has to be read.
        self.assertFalse(tc.streams_read([h264, dict(cover, disposition={'attached_pic': 0})], layout, 0))
        self.assertFalse(tc.streams_read([h264, dict(cover, codec_name=None)], layout, 0))
        # Audio beside the cover image keeps its place.
        aac = {'index': 2, 'codec_type': 'audio', 'codec_name': 'aac', 'disposition': {'attached_pic': 0}}
        with_audio = {'video': 0, 'audio': [2], 'videos': 1, 'streams': 2}
        self.assertTrue(tc.streams_read([h264, cover, aac], with_audio, 1))
        self.assertFalse(tc.streams_read([h264, cover, dict(aac, index=1), dict(cover, index=2)], with_audio, 1))
        # The encoded stream is never the cover image.
        self.assertFalse(tc.streams_read([dict(h264, disposition={'attached_pic': 1})], layout, 0))

    def test_misconfigured_arm_is_no_refusal(self):
        self.assertTrue(tc.misconfigured({'message': 'unsupported: no x264 program: install one, or name it'}))
        self.assertTrue(tc.misconfigured({'message': 'no encoder program: install x264 or ffmpeg with libx264'}))
        self.assertFalse(tc.misconfigured({'message': 'the encoder takes planar 4:2:0, 4:2:2 or 4:4:4 at 8 or 10 '
                                                      'bits, not Gray'}))


class EncodedAudio(unittest.TestCase):
    fields = {'codec_name': 'aac', 'profile': 'LC', 'sample_fmt': 'fltp', 'sample_rate': '44100',
              'channels': 2, 'channel_layout': 'stereo', 'time_base': '1/44100',
              'start_pts': 0, 'duration_ts': 88200}

    def compare(self, candidate=None, candidate_hash=b'a' * 64, status=0, stderr=b''):
        args = SimpleNamespace(ffmpeg='ffmpeg', ffprobe='ffprobe')
        with mock.patch.object(tc, 'jrun', side_effect=[
                (SimpleNamespace(returncode=0), {'streams': [candidate or dict(self.fields)]}),
                (SimpleNamespace(returncode=0), {'streams': [dict(self.fields)]})]), \
                mock.patch.object(tc, 'run', side_effect=[
                    SimpleNamespace(returncode=status, stdout=b'SHA256=' + candidate_hash, stderr=stderr),
                    SimpleNamespace(returncode=0, stdout=b'SHA256=' + b'a' * 64, stderr=b'')]) as decoder:
            result = tc.compare_encoded_audio(args, 'candidate.mp4', 1, 'baseline.mp4', 1)
            command = decoder.call_args_list[0].args[0]
            self.assertLess(command.index('-threads:a'), command.index('-i'))
            self.assertIn('pcm_f32le', command)
        return result

    def test_exact_samples_and_fields_pass(self):
        self.assertTrue(self.compare()['ok'])

    def test_wrong_samples_or_properties_fail(self):
        self.assertFalse(self.compare(candidate_hash=b'b' * 64)['ok'])
        for key, value in [('codec_name', 'opus'), ('channels', 1), ('sample_rate', '48000'),
                           ('start_pts', 1024), ('duration_ts', 89224)]:
            self.assertFalse(self.compare(candidate=dict(self.fields, **{key: value}))['ok'], key)

    def test_failed_empty_or_warned_decodes_fail(self):
        self.assertFalse(self.compare(status=1)['ok'])
        self.assertFalse(self.compare(stderr=b'decoder error')['ok'])
        self.assertFalse(self.compare(candidate_hash=hashlib.sha256(b'').hexdigest().encode())['ok'])

    def compat(self, origins, encoded_ok, baseline_ok=True, key='x01', has_audio=True):
        args = SimpleNamespace(ffmpeg='ffmpeg', ffprobe='ffprobe', coreav='coreav', arms=[('test', [])])
        source = mock.Mock()
        source.streams = [{'index': 0, 'codec_type': 'video'}]
        kinds = [('video', 'h264')] + ([('audio', 'aac')] if has_audio else [])
        audios = [1] if has_audio else []
        judged = {'B1': {'ok': True}, 'B2': {'ok': True}, 'B3': {'ok': True},
                  'video': {'width': 64, 'height': 64, 'bytes': 100}}
        with tempfile.TemporaryDirectory() as temp, mock.patch.object(tc, 'Source', return_value=source), \
                mock.patch.object(pathlib.Path, 'is_file', return_value=True), \
                mock.patch.object(tc, 'run', return_value=SimpleNamespace(
                    returncode=0 if baseline_ok else 1, stderr=b'baseline error')), \
                mock.patch.object(tc, 'written', return_value=(kinds, 0, audios)), \
                mock.patch.object(tc, 'audio_origin', side_effect=origins), \
                mock.patch.object(tc, 'compat_run', return_value={'status': 'ok'}), \
                mock.patch.object(tc, 'judge_output', return_value=judged) as judge, \
                mock.patch.object(tc, 'compare_encoded_audio', return_value={'ok': encoded_ok}) as encoded, \
                mock.patch.object(tc, 'display_matrix', return_value=[]), \
                mock.patch.object(tc, 'psnr', return_value={'ok': True, 'average': 40}), \
                mock.patch.object(tc, 'probe_size', return_value=(64, 64)), \
                mock.patch.object(tc, 'video_bytes_and_rate', return_value=(100, 800)):
            result = tc.check_compat(args, 'source.mp4', key, 'h264', pathlib.Path(temp))
            return result['arms']['test'], judge.call_args, encoded.call_count

    def test_compat_rejects_wrong_encoded_audio(self):
        result, judged, calls = self.compat([None, None], False)
        self.assertEqual(calls, 1)
        self.assertFalse(result['B3']['ok'])
        self.assertEqual(judged.kwargs['extra_audio'], 1)

    def test_compat_preserves_copied_audio_judgment(self):
        result, judged, calls = self.compat([1, 1], False)
        self.assertEqual(calls, 0)
        self.assertTrue(result['B3']['ok'])
        self.assertEqual(judged.args[5], [1])
        self.assertEqual(judged.kwargs['expected_audio'], [1])
        self.assertEqual(judged.kwargs['extra_audio'], 0)
        self.assertFalse(judged.kwargs['passthrough'])
        self.assertTrue(self.compat([1, 1], False, key='x11')[1].kwargs['passthrough'])

    def test_failed_baseline_retains_remux_audio_expectation(self):
        result, judged, calls = self.compat([1], False, baseline_ok=False)
        self.assertEqual(calls, 0)
        self.assertEqual(judged.args[5], [1])
        self.assertIsNone(judged.kwargs['expected_audio'])
        self.assertFalse(result['Q1']['ok'])
        self.assertFalse(result['Q2']['ok'])

    def test_failed_baseline_retains_explicit_no_audio_expectation(self):
        result, judged, calls = self.compat([], False, baseline_ok=False, key='x12', has_audio=False)
        self.assertEqual(calls, 0)
        self.assertEqual(judged.args[5], [])
        self.assertEqual(judged.kwargs['expected_audio'], [])
        self.assertFalse(result['Q1']['ok'])
        self.assertFalse(result['Q2']['ok'])

    def test_failed_baseline_cannot_hide_unexpected_audio(self):
        for origin in [1, None]:
            result, judged, calls = self.compat([origin], False, baseline_ok=False, key='x12')
            self.assertEqual(result['status'], 'failed')
            self.assertIsNone(judged)
            self.assertEqual(calls, 0)


class Summary(unittest.TestCase):
    def test_missing_results_give_no_verdict(self):
        d = tempfile.mkdtemp()
        r = {'config': 'default', 'class': 'h264', 'file': 'a', 'complete': True,
             'arms': {'x': {'status': 'refused', 'reason': 'unsupported_feature', 'error': {'message': 'm'}}}}
        tc._write(tc.result_path(d, 'default', 'a'), r)
        tc._write(tc.result_path(d, 'default', 'b'), {'config': 'default', 'class': 'h264', 'complete': False})
        rep = tc.summarize(d, False, {'default': {'a': 'h264', 'b': 'h264', 'c': 'h264'}}, ['x'])
        self.assertEqual(rep['missing'], {'default': {'h264': 2, 'all': 2}})
        v = rep['configs']['default']['x']['h264']
        self.assertEqual(v['missing'], 2)
        self.assertIsNone(v['B2']['met'])
        with mock.patch('builtins.print'):
            self.assertEqual(tc.verdict_status(rep), 1)

    def test_b9_evidence_has_no_absolute_paths(self):
        d = pathlib.Path(tempfile.mkdtemp())
        fixtures, out, tools = d / 'fixtures', d / 'out', d / 'tools'
        for p in (fixtures, tools):
            p.mkdir()
        (fixtures / 'a.mp4').write_bytes(b'a')
        stderr = f'coreav ffmpeg: {fixtures}/a.mp4: truncated structure at offset 1'
        r = {'config': 'x01', 'class': 'h264', 'file': 'a.mp4', 'complete': True, 'command': '-i IN',
             'baseline': {'status': 'ok', 'exit': 0},
             'arms': {'x264': {'status': 'refused', 'exit': 1, 'reason': 'rejected: ' + stderr, 'stderr': stderr}}}
        tc._write(tc.result_path(out, 'x01', 'a.mp4'), r)
        tc._write(out / 'run.json', {'arms': {'x264': [['COREAV_X264', f'{tools}/x264']]}})
        tc._write(out / 'summary.json', {})
        args = argparse.Namespace(fixtures=str(fixtures), out=str(out), tmp=None, coreav=f'{tools}/coreav',
                                  ffmpeg=f'{tools}/ffmpeg', ffprobe=f'{tools}/ffprobe',
                                  arms=[('x264', [('COREAV_X264', f'{tools}/x264')])])
        tc.export_evidence(args, out, {'tools': {}, 'ffmpeg_version': []})
        ev = out / 'evidence'
        rows = [json.loads(line) for line in (ev / 'calls.jsonl').read_text().splitlines()]
        self.assertEqual([(x['arm'], x['status']) for x in rows], [('baseline', 'ok'), ('x264', 'refused')])
        self.assertEqual(rows[1]['reason'], 'rejected: coreav ffmpeg: a.mp4: truncated structure at offset 1')
        manifest = json.loads((ev / 'manifest.json').read_text())
        self.assertEqual(manifest['arms'], {'x264': ['COREAV_X264=x264']})
        self.assertEqual(list(manifest['fixtures']), ['a.mp4'])
        with tarfile.open(ev / 'results.tar.gz') as tar:
            text = ''.join(tar.extractfile(m).read().decode() for m in tar.getmembers())
        self.assertNotIn(str(d), text)
        self.assertNotIn(str(d), (ev / 'calls.jsonl').read_text() + (ev / 'manifest.json').read_text())

    def test_b9_run_without_a_baseline_misses(self):
        # B9 compares a command that ran with FFmpeg running it: a failed baseline leaves Q1 and Q2 missed.
        ok = {'ok': True}
        r = {'config': 'x01', 'class': 'h264', 'file': 'a.mp4', 'command': '-i IN', 'has_audio': False,
             'baseline': {'status': 'failed', 'exit': 1},
             'arms': {'x264': {'status': 'ok', 'B1': ok, 'B2': ok,
                               'Q1': {'ok': False, 'reason': 'no baseline or no output size'},
                               'Q2': {'ok': False, 'reason': 'no baseline or no output size'}}}}
        v = tc.class_verdict([r], 'x264', 1.0, True, compat=True)
        self.assertEqual((v['B1']['met'], v['Q1']['met'], v['Q2']['met']), (True, False, False))
        self.assertEqual(v['apart'], {})


if __name__ == '__main__':
    unittest.main()
