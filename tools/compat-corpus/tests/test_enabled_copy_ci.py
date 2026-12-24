import json
import os
from pathlib import Path
import sys
import tempfile
import unittest
from unittest import mock

sys.path.insert(0, str(Path(__file__).resolve().parents[1]))
import copy_check
import enabled_copy_ci as checker
import flac_concat_ci

STREAMS = [{'index': 0, 'codec_type': 'video'}, {'index': 1, 'codec_type': 'audio'},
           {'index': 2, 'codec_type': 'audio'}, {'index': 3, 'codec_type': 'subtitle'}]


def record(kept=(0, 1), **changes):
    return {'id': 'C03', 'job': 'remux', 'status': 'written', 'source': 'in.mp4', 'output': 'out.mp4',
            'args': ['-i', 'INPUT', '-c', 'copy', 'OUTPUT'],
            'detail': {'streams': [{'stream_index': index} for index in kept]}, **changes}


class Scope(unittest.TestCase):
    def test_only_whole_iso_copies_with_a_type_no_kept_track_enables_leave_the_registered_oracle(self):
        cases = [(record(), (1, 0, 0, 0), True), (record(), (0, 1, 0, 0), True),
                 (record(), (1, 1, 0, 0), False), (record([0, 2]), (1, 1, 0, 0), True),
                 (record([0, 1, 2]), (1, 0, 1, 0), False), (record([0, 3]), (1, 1, 0, 0), False),
                 (record(source='in.mkv'), (0, 0, 0, 0), False),
                 (record(detail={'stream': {}}), (0, 0, 0, 0), False),
                 *((record(job=job), (0, 0, 0, 0), False) for job in ('clip', 'split', 'join'))]
        for row, flags, expected in cases:
            with self.subTest(record=row, flags=flags), \
                    mock.patch.object(copy_check, 'streams', return_value=STREAMS), \
                    mock.patch.object(checker, 'enabled', side_effect=lambda _, index: flags[index]):
                self.assertEqual(checker.applies(row, {'ffprobe': 'ffprobe'}), expected)


@unittest.skipUnless(os.environ.get('COREAV_CURRENT_CI_ORACLE') == '1', 'needs generated current-CI records')
class GeneratedRecords(unittest.TestCase):
    @classmethod
    def setUpClass(cls):
        import test_oracle
        pair = test_oracle.require()
        cls.tools = {'ffmpeg': str(pair.ffmpeg), 'ffprobe': str(pair.ffprobe), 'mediainfo': None}
        records = json.loads((Path(os.environ['COREAV_FFMPEG_OUT']) / 'records.json').read_text())
        cls.record = next(r for r in records if r['status'] == 'written' and Path(r['source']).name == 'multitrack.mp4'
                          and '-0:m:language:eng' in r['args'])
        cls.output = Path(cls.record['output']).read_bytes()

    def judge(self, data):
        with tempfile.TemporaryDirectory() as temporary:
            output = Path(temporary) / 'out.mp4'
            output.write_bytes(data)
            return flac_concat_ci.current_oracle({**self.record, 'output': str(output)}, self.tools)

    def test_a_copy_with_the_references_flags_passes_here_and_fails_the_registered_oracle(self):
        self.assertEqual(flac_concat_ci.current_oracle(self.record, self.tools), [])
        self.assertTrue(copy_check.oracle(self.record, self.tools))

    def test_another_enabled_flag_on_any_track_fails(self):
        for index in range(len(self.record['detail']['streams'])):
            with self.subTest(track=index):
                other = 1 - checker.enabled(self.record['output'], index)
                self.assertTrue(self.judge(checker.with_enabled(self.output, {index: other})))

    def test_other_header_flags_and_media_bytes_fail(self):
        for name, at in (('in movie', self.output.rindex(b'tkhd') + 7), ('media', self.output.index(b'mdat') + 44)):
            with self.subTest(fault=name):
                data = bytearray(self.output)
                data[at] ^= 2
                self.assertTrue(self.judge(data))


if __name__ == '__main__':
    unittest.main()
