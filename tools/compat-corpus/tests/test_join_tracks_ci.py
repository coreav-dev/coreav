import json
import os
from pathlib import Path
import sys
import unittest
from unittest import mock

sys.path.insert(0, str(Path(__file__).resolve().parents[1]))
import join_tracks_ci as checker

join_check = checker.join_check
NAMES = ('compare_packets', 'edit_evidence', 'check_ends', 'several_audio')


def at(num, den=48000):
    return {'num': num, 'den': den}


class Scope(unittest.TestCase):
    def test_only_the_audio_of_joined_files_is_judged_at_another_offset(self):
        entry = {'inputs': [{'offset': at(0), 'audio_offset': at(0)}, {'offset': at(2), 'audio_offset': at(1)},
                            {'offset': at(5)}]}
        seen = []
        with mock.patch.object(join_check, 'compare_packets', lambda kind, lists, offsets: seen.append((kind, offsets))):
            with checker.audio_at_its_own_offset(entry):
                for kind in ('video', 'audio'):
                    join_check.compare_packets(kind, [], 'given')
        self.assertEqual(seen, [('video', 'given'), ('audio', [join_check.cc.fraction(at(n)) for n in (0, 1, 5)])])

    def test_audio_stated_a_tick_or_more_from_its_video_fails(self):
        entry = {'output': 'out.mp4', 'inputs': [{'offset': at(100), 'audio_offset': at(100 - by)}
                                                 for by in (0, 79, 80, -1, 4800)]}
        with mock.patch.object(checker, 'REGISTERED', return_value=(['other'], [], [], {})), \
                mock.patch.object(join_check.cc, 'headers', return_value={'traks': [{'mdhd': (600, 0)}]}):
            problems, *rest = checker.current_check(entry, 'ffprobe')
        self.assertEqual([p.split(' is ')[0] for p in problems], ['other', *(f'audio: input {n}' for n in (2, 3, 4))])
        self.assertEqual(rest, [[], [], {}])

    def test_the_segments_of_a_source_stay_with_the_registered_oracle(self):
        before = [getattr(join_check, name) for name in NAMES]

        def registered(*_, **__):
            self.assertEqual([getattr(join_check, name) for name in NAMES], before)
            return 'registered'
        with mock.patch.object(checker, 'REGISTERED', registered):
            self.assertEqual(checker.current_check({'source': 'in.mp4', 'inputs': []}, 'ffprobe'), 'registered')

    def test_the_registered_oracle_is_back_after_an_error(self):
        before = [getattr(join_check, name) for name in NAMES]
        with mock.patch.object(checker, 'REGISTERED', side_effect=ValueError), self.assertRaises(ValueError):
            checker.current_check({'inputs': []}, 'ffprobe')
        self.assertEqual([getattr(join_check, name) for name in NAMES], before)


@unittest.skipUnless(os.environ.get('COREAV_CURRENT_CI_ORACLE') == '1', 'needs generated current-CI records')
class GeneratedRecords(unittest.TestCase):
    @classmethod
    def setUpClass(cls):
        import test_oracle
        pair = test_oracle.require()
        cls.tools = str(pair.ffprobe), str(pair.ffmpeg), None
        manifest = json.loads((Path(os.environ['COREAV_JOIN_OUT']) / 'manifest.json').read_text())
        cls.entry = next(e for e in manifest if e['label'] == 'basic.mp4+edit_list.mp4')

    def judge(self, check, **changes):
        first, last = self.entry['inputs']
        return check({**self.entry, 'inputs': [first, {**last, **changes}]}, *self.tools)[0]

    def test_audio_between_two_video_ticks_passes_here_and_fails_the_registered_oracle(self):
        last = self.entry['inputs'][1]
        self.assertNotEqual(last['offset'], last['audio_offset'])
        self.assertEqual(self.judge(checker.current_check), [])
        self.assertTrue(self.judge(checker.REGISTERED))

    def test_another_offset_of_either_track_fails(self):
        for name in ('offset', 'audio_offset'):
            given = join_check.cc.fraction(self.entry['inputs'][1][name])
            for ticks in (-3, 3):
                moved = given + join_check.Fraction(ticks, 1000)
                with self.subTest(moved=name, ticks=ticks):
                    self.assertTrue(self.judge(checker.current_check, **{name: at(moved.numerator, moved.denominator)}))


if __name__ == '__main__':
    unittest.main()
