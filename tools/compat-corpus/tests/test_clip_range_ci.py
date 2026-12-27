import copy
from fractions import Fraction
import json
import os
from pathlib import Path
import struct
import sys
import tempfile
import unittest
from unittest import mock

sys.path.insert(0, str(Path(__file__).resolve().parents[1]))
import clip_range_ci as checker
import copy_check
import flac_concat_ci

TICK = Fraction(1, 1000)


def ratio(value):
    value = Fraction(value)
    return {'num': value.numerator, 'den': value.denominator}


def record(requested=0, snapped=0, end=1, **changes):
    detail = {'streams': [{'kind': 'video', 'stream_index': 0}, {'kind': 'audio', 'stream_index': 1}],
              'start': {'requested': ratio(requested), 'snapped': {'ticks': ratio(snapped), 'timescale': 1}},
              'end': {'requested': None if end is None else ratio(end)}}
    return {'id': 'C05', 'job': 'clip', 'status': 'written', 'source': 'in.mp4', 'output': 'out.mp4',
            'args': ['-i', 'INPUT', '-t', '1', '-c', 'copy', 'OUTPUT'], 'detail': detail, **changes}


class Ranges(unittest.TestCase):
    def patched(self, video, audio, written):
        shown = {0: ('video', *map(Fraction, video), TICK), 1: ('audio', *map(Fraction, audio), TICK)}
        edits = [None if edit is None else tuple(map(Fraction, edit)) for edit in written]
        return (mock.patch.object(checker, 'shown', return_value=shown),
                mock.patch.object(checker, 'edits', return_value=edits),
                mock.patch.object(checker, 'against_ffmpeg', return_value=[]),
                mock.patch.object(copy_check, 'input_seek_operation', return_value=None))

    def judge(self, row, video, audio, written, oracle=()):
        a, b, c, d = self.patched(video, audio, written)
        with a, b, c, d:
            tools = {'ffprobe': 'ffprobe'}
            applied = checker.applies(row, tools)
            return applied, checker.problems(row, tools, lambda *_: list(oracle)) if applied else None

    def test_only_a_range_that_the_video_does_not_cover_leaves_the_registered_oracle(self):
        whole = ((0, 3), (0, 3), ((0, 1), (0, 1)))
        late = (('0.5', 3), (0, 3), (('0.5', '0.5'), (0, 1)))
        short = ((0, '0.5'), (0, 3), ((0, '0.5'), (0, 1)))
        for row, case, expected in (
                (record(), whole, False), (record(), late, True), (record(), short, True),
                (record(job='remux'), late, False), (record(source='in.mkv'), late, False),
                (record(detail=None), late, False), (record(), (*late[:2], (None, (0, 1))), False)):
            with self.subTest(record=row, case=case):
                self.assertEqual(self.judge(row, *case)[0], expected)

    def test_each_stream_is_shown_as_the_source_shows_it(self):
        video, audio = ('0.5', 3), (0, 3)
        right = (('0.5', '0.5'), (0, 1))
        self.assertEqual(self.judge(record(), video, audio, right), (True, []))
        for written, wrong in (
                (((0, '0.5'), (0, 1)), ['video starts', 'video ends']),
                ((('0.4', '0.6'), (0, 1)), ['video starts']), ((('0.5', '0.4'), (0, 1)), ['video ends']),
                ((('0.5', '0.5'), ('0.1', '0.9')), ['audio starts']),
                ((('0.5', '0.5'), (0, '0.5')), ['audio ends']), ((('0.5', '0.5'), (0, 2)), ['audio ends']),
                ((('0.5', '0.5'), (0, 1 - TICK)), ['audio ends'])):
            with self.subTest(written=written):
                found = self.judge(record(), video, audio, written)[1]
                self.assertEqual([' '.join(message.split()[:2]) for message in found], wrong)
        ends = ((0, 1), (0, 2), ((0, 1), (0, 2)))
        self.assertEqual(self.judge(record(end=None), *ends), (True, []))
        self.assertEqual(self.judge(record(end=9), *ends), (True, []))

    def test_a_clip_that_skips_the_start_of_its_range_fails(self):
        applied, found = self.judge(record(snapped='0.5'), ('0.5', 3), (0, 3), ((0, '0.5'), (0, '0.5')))
        self.assertTrue(applied)
        self.assertEqual(found, ['the clip starts after the start of its range'])

    def test_only_the_length_of_the_edits_leaves_the_registered_oracle(self):
        case = (('0.5', 3), (0, 3), (('0.5', '0.5'), (0, 1)))
        length = ['video edit 0.5 s, clip 1.0 s',
                  'audio edit: empty 0, media time 1024, duration 48000; from the source 0, 1024, 24000']
        others = ['audio edit: empty 0, media time 1024, duration 48000; from the source 0, 0, 48000',
                  'video framemd5 differs at frame 0', 'audio: packets differ at [0] of 48']
        self.assertEqual(self.judge(record(), *case, oracle=length)[1], [])
        self.assertEqual(self.judge(record(), *case, oracle=[*length, *others])[1], others)


@unittest.skipUnless(os.environ.get('COREAV_CURRENT_CI_ORACLE') == '1', 'needs generated current-CI records')
class GeneratedRecords(unittest.TestCase):
    @classmethod
    def setUpClass(cls):
        import test_oracle
        pair = test_oracle.require()
        cls.tools = {'ffmpeg': str(pair.ffmpeg), 'ffprobe': str(pair.ffprobe), 'mediainfo': None}
        rows = json.loads((Path(os.environ['COREAV_FFMPEG_OUT']) / 'records.json').read_text())
        rows = [r for r in rows if r['status'] == 'written' and r['job'] == 'clip' and r['args'][2:5:2] == ['-ss', '-t']]
        cls.late = next(r for r in rows if Path(r['source']).name == 'clip_video_late.mp4' and r['args'][3] == '100ms')
        cls.long = next(r for r in rows if Path(r['source']).name == 'chapters.mp4' and r['args'][3] == '0')

    def test_a_clip_of_the_whole_range_passes_here_and_fails_the_registered_oracle(self):
        for row in (self.late, self.long):
            with self.subTest(source=row['source']):
                self.assertEqual(flac_concat_ci.current_oracle(row, self.tools), [])
                self.assertTrue(copy_check.oracle(row, self.tools))

    def test_a_clip_with_other_packets_than_ffmpegs_fails(self):
        self.assertEqual(checker.against_ffmpeg(self.late, self.tools), [])
        for option, value in ((3, '50ms'), (3, '150ms'), (5, '500ms')):
            with self.subTest(option=self.late['args'][option - 1], value=value):
                other = {**self.late, 'args': [value if i == option else a for i, a in enumerate(self.late['args'])]}
                found = checker.against_ffmpeg(other, self.tools)
                self.assertTrue(any(message.startswith('audio: ') for message in found), found)

    def test_a_clip_starts_where_its_own_audio_stream_does(self):
        import subprocess
        make = [self.tools['ffmpeg'], '-nostdin', '-v', 'error']
        args = ['-i', 'INPUT', '-ss', '0.145', '-map', '0:v', '-map', '0:a:1', '-c', 'copy', 'OUTPUT']
        with tempfile.TemporaryDirectory() as temporary:
            source, output = (str(Path(temporary) / name) for name in ('in.mp4', 'out.mp4'))
            tones = [part for rate in (32000, 48000) for part in ('-f', 'lavfi', '-i', f'sine=r={rate}:d=2')]
            subprocess.run([*make, '-itsoffset', '0.5', '-f', 'lavfi', '-i', 'testsrc2=s=96x64:r=25:d=2', *tones,
                            '-map', '0', '-map', '1', '-map', '2', '-c:v', 'mpeg4', '-c:a', 'aac', source], check=True)
            subprocess.run([*make, *({'INPUT': source, 'OUTPUT': output}.get(a, a) for a in args)], check=True)
            start = ratio('0.145')
            row = record('0.145', '0.145', None, source=source, output=output, args=args)
            row['detail'] = {
                'streams': [{'kind': kind, 'stream_index': index, 'first_sample': first,
                             'samples': len(checker.times(self.tools['ffprobe'], output, f'{kind[0]}:0')[0])}
                            for kind, index, first in (('video', 0, 0), ('audio', 2, 8))],
                'start': {'requested': start, 'snapped': {'ticks': start, 'timescale': 1}},
                'end': {'requested': None, 'written': {'ticks': ratio('2.5'), 'timescale': 1}}}
            self.assertTrue(checker.applies(row, self.tools))
            self.assertEqual(flac_concat_ci.current_oracle(row, self.tools), [])
            row['detail']['streams'][1]['stream_index'] = 1
            found = flac_concat_ci.current_oracle(row, self.tools)
            self.assertTrue(any(message.startswith('audio starts at') for message in found), found)

    def test_a_clip_with_other_edits_or_bytes_fails(self):
        import clip_check
        for row in (self.late, self.long):
            original = Path(row['output']).read_bytes()
            sample = original.index(b'mdat') + 40
            faults = [('sample', sample, bytes([original[sample] ^ 1]))]
            for track in range(2):
                clock, _, entries = clip_check.full_edit_list(row['output'], track)
                tick = clock // clip_check.headers(row['output'])['traks'][track]['mdhd'][0]
                self.assertGreater(tick, 0)
                stored = [struct.pack('>Iii', *entry) for entry in entries]
                self.assertEqual(original.count(b''.join(stored)), 1)
                at = original.index(b''.join(stored))
                for i, (length, media, rate) in enumerate(entries):
                    moved = struct.pack('>Iii', length - tick, media, rate)
                    faults.append((f'length of edit {i} of track {track}', at + 12 * i, moved))
            with tempfile.TemporaryDirectory() as temporary:
                for name, at, value in faults:
                    with self.subTest(source=row['source'], fault=name):
                        changed = copy.deepcopy(row)
                        changed['output'] = str(Path(temporary) / 'fault.mp4')
                        Path(changed['output']).write_bytes(original[:at] + value + original[at + len(value):])
                        self.assertTrue(flac_concat_ci.current_oracle(changed, self.tools))


if __name__ == '__main__':
    unittest.main()
