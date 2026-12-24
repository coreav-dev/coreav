import json
import os
from pathlib import Path
import sys
import tempfile
import unittest
from unittest import mock

sys.path.insert(0, str(Path(__file__).resolve().parents[1]))
import copy_check
import flac_concat_ci
import timecode_copy_ci as checker

VIDEO = {'index': 0, 'codec_type': 'video', 'tags': {'timecode': '01:00:00:00'}}
AUDIO = {'index': 1, 'codec_type': 'audio', 'tags': {}}


def record(kept=(0, 1), **changes):
    return {'id': 'C01', 'job': 'remux', 'status': 'written', 'source': 'in.mov', 'output': 'out.mp4',
            'args': ['-i', 'INPUT', '-c', 'copy', 'OUTPUT'],
            'detail': {'streams': [{'stream_index': index} for index in kept]}, **changes}


class Scope(unittest.TestCase):
    def test_only_whole_iso_copies_of_a_video_with_a_timecode_leave_the_registered_oracle(self):
        plain = {**VIDEO, 'tags': {}}
        cover = {**plain, 'disposition': {'attached_pic': 1}}
        cases = [(record(), [VIDEO, AUDIO], '', True), (record(kept=[1]), [VIDEO, AUDIO], '', False),
                 (record(), [plain, AUDIO], '', False), (record(), None, '', False),
                 (record(), [plain, AUDIO], '01:00:00:00', True), (record(), [cover, AUDIO], '01:00:00:00', False),
                 (record(kept=[1]), [plain, AUDIO], '01:00:00:00', False),
                 (record(source='in.mkv'), [VIDEO, AUDIO], '', False),
                 (record(detail={'stream': {}}), [VIDEO], '', False),
                 *((record(job=job), [VIDEO, AUDIO], '', False) for job in ('clip', 'split', 'join'))]
        for row, streams, common, expected in cases:
            with self.subTest(record=row, streams=streams, file=common), \
                    mock.patch.object(copy_check, 'streams', return_value=streams), \
                    mock.patch.object(checker, 'file_timecode', return_value=common):
                self.assertEqual(checker.applies(row, {'ffprobe': 'ffprobe'}), expected)


class Boxes(unittest.TestCase):
    def test_only_timecode_references_are_taken_out(self):
        def box(kind, payload):
            return (8 + len(payload)).to_bytes(4, 'big') + kind + payload

        chapters, timecode, free = (box(kind, bytes(3) + b'\2') for kind in (b'chap', b'tmcd', b'free'))
        for children, kind, expected in ((timecode, b'free', free), (chapters, b'tref', chapters),
                                         (chapters + timecode, b'tref', chapters + free)):
            with self.subTest(children=children):
                self.assertEqual(checker.without_timecode(box(b'moov', box(b'trak', box(b'tref', children)))),
                                 box(b'moov', box(b'trak', box(kind, expected))))


@unittest.skipUnless(os.environ.get('COREAV_CURRENT_CI_ORACLE') == '1', 'needs generated current-CI records')
class GeneratedRecords(unittest.TestCase):
    @classmethod
    def setUpClass(cls):
        import test_oracle
        pair = test_oracle.require()
        cls.tools = {'ffmpeg': str(pair.ffmpeg), 'ffprobe': str(pair.ffprobe), 'mediainfo': None}
        records = json.loads((Path(os.environ['COREAV_FFMPEG_OUT']) / 'records.json').read_text())
        cls.record = next(r for r in records if r['status'] == 'written' and Path(r['source']).name == 'timecode.mov'
                          and '-c' in r['args'] and r['job'] == 'remux')
        cls.output = Path(cls.record['output']).read_bytes()

    def judge(self, data):
        with tempfile.TemporaryDirectory() as temporary:
            output = Path(temporary) / 'out.mp4'
            output.write_bytes(data)
            return flac_concat_ci.current_oracle({**self.record, 'output': str(output)}, self.tools)

    def test_a_copy_with_its_timecode_passes_here_and_fails_the_registered_oracle(self):
        self.assertEqual(flac_concat_ci.current_oracle(self.record, self.tools), [])
        self.assertTrue(copy_check.oracle(self.record, self.tools))

    def test_a_timecode_no_stream_refers_to_is_judged_too(self):
        source = Path(self.record['source']).read_bytes()
        self.assertEqual(source.count(b'tref'), 1)
        with tempfile.TemporaryDirectory() as temporary:
            alone = Path(temporary) / 'alone.mov'
            alone.write_bytes(source.replace(b'tref', b'free'))
            row = {**self.record, 'source': str(alone), 'input': str(alone)}
            self.assertEqual(checker.file_timecode(self.tools['ffprobe'], alone),
                             checker.description(self.tools['ffprobe'], self.record['source'])['tags'][0])
            self.assertEqual(flac_concat_ci.current_oracle(row, self.tools), [])

    def test_a_copy_without_the_timecode_fails(self):
        self.assertIn('no timecode track', self.judge(checker.without_timecode(self.output)))

    def test_another_timecode_and_other_media_bytes_fail(self):
        media = self.output.index(b'mdat') + 4
        for at in (media + 3, media + 40):
            with self.subTest(byte=at - media):
                data = bytearray(self.output)
                data[at] ^= 1
                self.assertTrue(self.judge(data))

    def test_wrong_headers_of_the_timecode_track_fail(self):
        track = self.output.rindex(b'trak', 0, self.output.index(b'nmhd'))

        def field(kind, offset):
            at = self.output.index(kind, track) + 4 + offset
            return at, 2 * int.from_bytes(self.output[at:at + 4], 'big')

        edit = self.output.index(b'elst', track) + 4
        self.assertEqual(self.output[edit], 0)
        rate, null = edit + 16, self.output.index(b'nmhd')
        header = self.output.index(b'tkhd', track) + 4
        reference = self.output.index(b'tmcd', self.output.index(b'tref'))
        faults = {'track duration': field(b'tkhd', 20), 'media duration': field(b'mdhd', 16),
                  'edit length': field(b'elst', 8), 'edit rate': (rate, 1 << 15),
                  'layer': (header + 32, 1 << 16), 'alternate group': (header + 32, 1),
                  'volume': (header + 36, 1 << 24), 'matrix': (header + 40, 1 << 15),
                  'width': (header + 76, 1 << 16), 'height': (header + 80, 1 << 16),
                  'null media header': (null, int.from_bytes(b'free', 'big')),
                  'reference': (reference, int.from_bytes(b'chap', 'big'))}
        for name, (at, value) in faults.items():
            with self.subTest(fault=name):
                data = bytearray(self.output)
                data[at:at + 4] = value.to_bytes(4, 'big')
                self.assertTrue(self.judge(data))


if __name__ == '__main__':
    unittest.main()
