import copy
import json
import os
from pathlib import Path
import shutil
import struct
import sys
import tempfile
import unittest
from unittest import mock

sys.path.insert(0, str(Path(__file__).resolve().parents[1]))
import copy_check
import flac_concat_ci
import late_copy_ci as checker


def record(**changes):
    return {'id': 'C01', 'job': 'remux', 'status': 'written', 'source': 'late.mp4', 'output': 'out.mp4',
            'args': ['-i', 'INPUT', '-c', 'copy', 'OUTPUT'], 'detail': {'streams': []}, **changes}


EXTRACTION = record(job='extract-audio', output='out.m4a', detail={'stream': {'stream_index': 1}})


class Scope(unittest.TestCase):
    def test_only_whole_iso_copies_that_start_after_zero_leave_the_registered_oracle(self):
        cases = [(record(), 1, True), (record(), 0, False), (record(), -1, False),
                 (record(source='late.mkv'), 1, False), (record(detail={'stream': {}}), 1, False),
                 (EXTRACTION, 1, True), (EXTRACTION, 0, False),
                 *((record(job=job), 1, False) for job in ('clip', 'split', 'join'))]
        for row, start, expected in cases:
            with self.subTest(record=row, start=start), \
                    mock.patch.object(copy_check, 'start_time', return_value=start):
                self.assertEqual(checker.applies(row, {'ffprobe': 'ffprobe'}), expected)

    def judge(self, fields, times=()):
        import remux_check
        found = [{'field': field, 'message': field} for field in fields]
        with mock.patch.object(copy_check, 'streams', return_value=[]), \
                mock.patch.object(copy_check, 'entry', return_value={}), \
                mock.patch.object(remux_check, 'check', return_value=(found, [], {})), \
                mock.patch.object(checker, 'pinned_copy'), \
                mock.patch.object(checker, 'time_problems', return_value=list(times)):
            return checker.problems(record(), {'ffmpeg': '', 'ffprobe': '', 'mediainfo': None})

    def test_only_times_are_judged_by_the_reference(self):
        moved = ['stream:0:packet:0', 'stream:1:start_pts', 'box:0:edits', 'box:1:duration', 'mediainfo:0:Duration',
                 'mediainfo:1:FrameCount']
        self.assertEqual(self.judge(moved), [])
        self.assertEqual(self.judge(moved, ['stream 0 start_pts']), ['stream 0 start_pts'])
        for field in ('stream:0:packets:count', 'stream:0:framemd5:header', 'stream:0:codec_name', 'box:0:matrix',
                      'mediainfo:0:Width', 'format:tag:title', 'layout'):
            with self.subTest(field=field):
                self.assertEqual(self.judge([*moved, field]), [field])

    def test_only_times_of_an_extraction_are_judged_by_the_reference(self):
        import extract_check
        moved = ["stream start_pts: source 21026, output 0", "stream start_time: source '0.5', output '0.0'",
                 'packets differ at [0, 1] (88 source, 88 output packets)',
                 'framemd5 differs (88 source, 88 output frames)', "MediaInfo Duration: source '2.5', output '2.0'",
                 "MediaInfo FrameCount: source '108', output '88'"]
        others = ['packets differ at [0, 1] (88 source, 87 output packets)',
                  'framemd5 differs (88 source, 87 output frames)', "stream codec_name: source 'aac', output 'mp3'",
                  'audio samples: 1 differ']
        for found, times, expected in ((moved, [], []), (moved, ['late'], ['late']), *(([*moved, x], [], [x]) for x in others),
                                       ([], [], ['the copy of a late file keeps its times'])):
            with self.subTest(found=found), mock.patch.object(copy_check, 'streams', return_value=[]), \
                    mock.patch.object(extract_check, 'check', return_value=(found, [], [])), \
                    mock.patch.object(checker, 'pinned_copy'), \
                    mock.patch.object(checker, 'time_problems', return_value=times):
                self.assertEqual(checker.problems(EXTRACTION, {'ffmpeg': '', 'ffprobe': '', 'mediainfo': None}), expected)

    def test_a_copy_that_keeps_the_late_times_fails(self):
        self.assertEqual(self.judge([]), ['the copy of a late file keeps its times'])


def edit_list(data, track):
    """The position of a track's version 0 edit list box."""
    def child(start, end, kind, nth=0):
        while start < end:
            size = int.from_bytes(data[start:start + 4], 'big')
            if data[start + 4:start + 8] == kind:
                if nth == 0:
                    return start, start + size
                nth -= 1
            start += size
        raise ValueError(kind)
    at, end = child(0, len(data), b'moov')
    for kind, nth in ((b'trak', track), (b'edts', 0), (b'elst', 0)):
        at, end = child(at + 8, end, kind, nth)
    return at


@unittest.skipUnless(os.environ.get('COREAV_CURRENT_CI_ORACLE') == '1', 'needs generated current-CI records')
class GeneratedRecords(unittest.TestCase):
    @classmethod
    def setUpClass(cls):
        import test_oracle
        pair = test_oracle.require()
        cls.tools = {'ffmpeg': str(pair.ffmpeg), 'ffprobe': str(pair.ffprobe), 'mediainfo': None}
        records = json.loads((Path(os.environ['COREAV_FFMPEG_OUT']) / 'records.json').read_text())
        cls.record = next(r for r in records if r['status'] == 'written' and Path(r['source']).name == 'edit_list.mp4'
                          and r['args'] == ['-i', 'INPUT', '-c', 'copy', 'OUTPUT'])
        cls.extraction = next(r for r in records if r['status'] == 'written' and Path(r['source']).name == 'edit_list.mp4'
                              and r['args'] == ['-i', 'INPUT', '-vn', '-c:a', 'copy', 'OUTPUT'])

    def test_a_late_copy_passes_here_and_fails_the_registered_oracle(self):
        self.assertEqual(flac_concat_ci.current_oracle(self.record, self.tools), [])
        self.assertTrue(copy_check.oracle(self.record, self.tools))

    def test_a_late_extraction_passes_here_and_fails_with_other_times_or_bytes(self):
        self.assertEqual(flac_concat_ci.current_oracle(self.extraction, self.tools), [])
        self.assertTrue(copy_check.oracle(self.extraction, self.tools))
        original = Path(self.extraction['output']).read_bytes()
        length = edit_list(original, 0) + 16
        with tempfile.TemporaryDirectory() as temporary:
            for name, at, value in (('sample', original.index(b'mdat') + 40, original[original.index(b'mdat') + 40] ^ 1),
                                    ('media time', length + 7, original[length + 7] ^ 1),
                                    ('length', length + 2, original[length + 2] ^ 1)):
                with self.subTest(fault=name):
                    changed = copy.deepcopy(self.extraction)
                    changed['output'] = str(Path(temporary) / 'fault.m4a')
                    Path(changed['output']).write_bytes(original[:at] + bytes([value]) + original[at + 1:])
                    self.assertTrue(flac_concat_ci.current_oracle(changed, self.tools))

    def test_a_copy_with_other_times_or_bytes_fails(self):
        with tempfile.TemporaryDirectory() as temporary:
            for name in ('late', 'damaged'):
                changed = copy.deepcopy(self.record)
                changed['output'] = str(Path(temporary) / f'{name}.mp4')
                shutil.copyfile(self.record['source' if name == 'late' else 'output'], changed['output'])
                if name == 'damaged':
                    data = bytearray(Path(changed['output']).read_bytes())
                    data[data.index(b'mdat') + 40] ^= 1
                    Path(changed['output']).write_bytes(data)
                with self.subTest(output=name):
                    self.assertTrue(flac_concat_ci.current_oracle(changed, self.tools))

    def test_a_copy_with_a_damaged_edit_list_fails(self):
        import remux_check
        source = Path(self.record['output'])
        original = source.read_bytes()
        clock = remux_check.movie_header(str(source))[0]
        with tempfile.TemporaryDirectory() as temporary:
            for track in range(remux_check.trak_count(str(source))):
                length, media_time, rate = remux_check.trak_fields(str(source), track)['edits'][-1]
                stored = struct.pack('>Iii', length, media_time, rate)
                at = edit_list(original, track) + 16 + 12 * (len(remux_check.trak_fields(str(source), track)['edits']) - 1)
                self.assertEqual(original[at:at + 12], stored)
                for fault in ((length, media_time, 0), (length, media_time, rate // 2),
                              (length, media_time + 1, rate), (length + 10 * clock, media_time, rate),
                              (length - clock // 100, media_time, rate)):
                    with self.subTest(track=track, edit=fault):
                        changed = copy.deepcopy(self.record)
                        changed['output'] = str(Path(temporary) / 'fault.mp4')
                        Path(changed['output']).write_bytes(
                            original[:at] + struct.pack('>Iii', *fault) + original[at + 12:])
                        self.assertTrue(flac_concat_ci.current_oracle(changed, self.tools))


if __name__ == '__main__':
    unittest.main()
