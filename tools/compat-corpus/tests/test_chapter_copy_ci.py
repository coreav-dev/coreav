import json
import os
from pathlib import Path
import sys
import tempfile
import unittest
from unittest import mock

sys.path.insert(0, str(Path(__file__).resolve().parents[1]))
import chapter_copy_ci as checker
import copy_check
import flac_concat_ci
import timecode_copy_ci

CHAPTERS = [('0.000000', '1.000000', {'title': 'one'})]


def record(**changes):
    return {'id': 'C01', 'job': 'remux', 'status': 'written', 'source': 'in.mp4', 'output': 'out.mp4',
            'args': ['-i', 'INPUT', '-c', 'copy', 'OUTPUT'], 'detail': {}, **changes}


class Scope(unittest.TestCase):
    def test_only_whole_iso_copies_with_chapters_leave_the_registered_oracle(self):
        cleared = ['-i', 'INPUT', '-map_metadata', '-1', '-c', 'copy', 'OUTPUT']
        cases = [(record(), CHAPTERS, True), (record(job='extract-audio'), CHAPTERS, True), (record(), [], False),
                 (record(source='in.mkv'), CHAPTERS, False), (record(status='refused'), CHAPTERS, False),
                 (record(args=cleared), CHAPTERS, False),
                 *((record(job=job), CHAPTERS, False) for job in ('clip', 'split', 'join'))]
        for row, found, expected in cases:
            with self.subTest(record=row, chapters=found), mock.patch.object(checker, 'chapters', return_value=found):
                self.assertEqual(checker.applies(row, {'ffprobe': 'ffprobe'}), expected)


@unittest.skipUnless(os.environ.get('COREAV_CURRENT_CI_ORACLE') == '1', 'needs generated current-CI records')
class GeneratedRecords(unittest.TestCase):
    @classmethod
    def setUpClass(cls):
        import test_oracle
        pair = test_oracle.require()
        cls.tools = {'ffmpeg': str(pair.ffmpeg), 'ffprobe': str(pair.ffprobe), 'mediainfo': None}
        records = json.loads((Path(os.environ['COREAV_FFMPEG_OUT']) / 'records.json').read_text())
        cls.records = [next(r for r in records if r['status'] == 'written' and r['job'] == job
                            and Path(r['source']).name == 'chapters_track_only.mp4')
                       for job in ('remux', 'extract-audio')]

    def judge(self, record, data):
        with tempfile.TemporaryDirectory() as temporary:
            output = Path(temporary) / Path(record['output']).name
            output.write_bytes(data)
            return flac_concat_ci.current_oracle({**record, 'output': str(output)}, self.tools)

    def test_a_copy_with_its_chapters_passes_here_and_fails_the_registered_oracle(self):
        for record in self.records:
            with self.subTest(job=record['job']):
                self.assertEqual(flac_concat_ci.current_oracle(record, self.tools), [])
                self.assertTrue(copy_check.oracle(record, self.tools))

    def test_a_copy_without_the_chapters_fails(self):
        for record in self.records:
            with self.subTest(job=record['job']):
                data = Path(record['output']).read_bytes()
                self.assertIn('0 chapter tracks', self.judge(
                    record, timecode_copy_ci.without_tracks(data, b'text', b'chap')))

    def test_changed_titles_times_headers_and_media_bytes_fail(self):
        for record in self.records:
            data = Path(record['output']).read_bytes()
            media = data.index(b'mdat') + 4
            track = data.rindex(b'trak', 0, data.index(b'gmhd'))
            title = int.from_bytes(data[media:media + 2], 'big')
            self.assertEqual(data[media + 2 + title + 4:media + 2 + title + 8], b'encd')
            header, edit = (data.index(kind, track) + 4 for kind in (b'tkhd', b'elst'))
            self.assertEqual(data[edit], 0)
            faults = {'title': media + 2, 'encoding': media + 2 + title + 11, 'last media byte': len(data) - 1,
                      'sample duration': data.index(b'stts', track) + 4 + 14, 'track duration': header + 22,
                      'track flags': header + 3, 'alternate group': header + 35, 'width': header + 77,
                      'media duration': data.index(b'mdhd', track) + 4 + 18, 'edit length': edit + 10,
                      'edit start': edit + 15, 'edit rate': edit + 17, 'graphics mode': data.index(b'gmin') + 9,
                      'sample entry': data.index(b'text', data.index(b'stsd', track)) + 15,
                      'reference': data.index(b'chap', data.index(b'tref')) + 7}
            for name, at in faults.items():
                with self.subTest(job=record['job'], fault=name):
                    changed = bytearray(data)
                    changed[at] ^= 1
                    self.assertTrue(self.judge(record, changed))


if __name__ == '__main__':
    unittest.main()
