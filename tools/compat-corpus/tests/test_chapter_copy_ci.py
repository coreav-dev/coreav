from fractions import Fraction
import functools
import json
import os
from pathlib import Path
import subprocess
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
    def test_only_iso_copies_and_cuts_with_chapters_leave_the_registered_oracle(self):
        cleared = ['-i', 'INPUT', '-map_metadata', '-1', '-c', 'copy', 'OUTPUT']
        cases = [(record(), CHAPTERS, True), (record(job='extract-audio'), CHAPTERS, True),
                 (record(job='clip'), CHAPTERS, True), (record(), [], False),
                 (record(source='in.mkv'), CHAPTERS, False), (record(status='refused'), CHAPTERS, False),
                 (record(args=cleared), CHAPTERS, False),
                 *((record(job=job), CHAPTERS, False) for job in ('split', 'join'))]
        for row, found, expected in cases:
            with self.subTest(record=row, chapters=found), mock.patch.object(checker, 'chapters', return_value=found):
                self.assertEqual(checker.applies(row, {'ffprobe': 'ffprobe'}), expected)


class CutsBeforeTheRange(unittest.TestCase):
    def test_the_chapters_of_a_cut_count_from_where_it_starts(self):
        ticks = {'ticks': {'num': 1, 'den': 1}, 'timescale': 1}
        cut = record(job='clip', args=['-ss', '1.25', '-i', 'INPUT', 'OUTPUT'],
                     detail={'start': {'requested': {'num': 5, 'den': 4}, 'snapped': ticks}})
        self.assertEqual(checker.lead(cut), Fraction(1, 4))
        self.assertEqual(checker.lead(record()), 0)
        theirs = [('0.000000', '0.500000', 'a'), ('0.500000', '1.000000', 'b')]
        ours = [('0.000000', '0.750000', 'a'), ('0.750000', '1.250010', 'b')]
        self.assertEqual(checker.moved_problems(ours, theirs, Fraction(1, 4)), [])
        for changed in (theirs, ours[:1], [ours[0], (*ours[1][:2], 'c')],
                        [('0.250000', *ours[0][1:]), ours[1]], [ours[0], ('0.750000', '1.250200', 'b')]):
            with self.subTest(chapters=changed):
                self.assertTrue(checker.moved_problems(changed, theirs, Fraction(1, 4)))


@unittest.skipUnless(os.environ.get('COREAV_CURRENT_CI_ORACLE') == '1', 'needs generated current-CI records')
class GeneratedRecords(unittest.TestCase):
    @classmethod
    def setUpClass(cls):
        import test_oracle
        pair = test_oracle.require()
        cls.tools = {'ffmpeg': str(pair.ffmpeg), 'ffprobe': str(pair.ffprobe), 'mediainfo': None}
        records = json.loads((Path(os.environ['COREAV_FFMPEG_OUT']) / 'records.json').read_text())
        cls.all = records
        cls.records = [next(r for r in records if r['status'] == 'written' and r['job'] == job
                            and Path(r['source']).name == 'chapters_track_only.mp4')
                       for job in ('remux', 'extract-audio', 'clip')]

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

    def test_a_mapped_chapter_track_is_no_missing_stream(self):
        maps = ['-map', '0', '-map', '-0:s', '-c', 'copy']
        mapped = {**self.records[0], 'args': ['-i', 'INPUT', *maps, 'OUTPUT']}
        mapped['detail'] = {'streams': [{'stream_index': n} for n in (0, 1)]}
        select = functools.partial(flac_concat_ci.current_selection, self.tools['ffprobe'])
        self.assertTrue(copy_check.selection(mapped, self.tools['ffmpeg']))
        self.assertIsNone(select(mapped, self.tools['ffmpeg']))
        for wrong in ([0], [1, 0], []):
            with self.subTest(streams=wrong):
                listed = {'streams': [{'stream_index': n} for n in wrong]}
                self.assertTrue(select({**mapped, 'detail': listed}, self.tools['ffmpeg']))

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

    def test_a_changed_header_of_a_cut_before_its_range_fails(self):
        record = next(r for r in self.all if r['status'] == 'written' and r['job'] == 'clip'
                      and Path(r['source']).name == 'chapters_track_only.mp4' and checker.lead(r))
        data = Path(record['output']).read_bytes()
        self.assertEqual(self.judge(record, data), [])
        track = data.rindex(b'trak', 0, data.index(b'gmhd'))
        for name, at in {'graphics mode': data.index(b'gmin') + 9, 'track flags': data.index(b'tkhd', track) + 7,
                         'sample entry': data.index(b'text', data.index(b'stsd', track)) + 15,
                         'reference': data.index(b'chap', data.index(b'tref')) + 7}.items():
            with self.subTest(fault=name):
                changed = bytearray(data)
                changed[at] ^= 1
                self.assertTrue(self.judge(record, changed))

    def test_a_wrong_or_missing_nero_list_fails(self):
        def first(job, name, late):
            return next(r for r in self.all if r['status'] == 'written' and r['job'] == job
                        and Path(r['source']).name == name and bool(checker.lead(r)) == late)

        # The list of the first two is the source's own, and the cuts have a new one.
        for record in (first('remux', 'chapters.mp4', False), first('extract-audio', 'chapters.mp4', False),
                       first('clip', 'chapters.mp4', False), first('clip', 'chapters.mp4', True),
                       first('clip', 'chapters_track_only.mp4', True)):
            data = Path(record['output']).read_bytes()
            at = data.index(b'chpl')
            size = int.from_bytes(data[at - 4:at], 'big')
            with self.subTest(job=record['job'], source=record['source']):
                self.assertEqual(self.judge(record, data), [])
            for name, place, new in (('version', at + 4, b'\0'), ('flags', at + 7, b'\1'),
                                     ('reserved', at + 11, b'\1'), ('title', at + 22, b'#'),
                                     ('start', at + 18, b'\1'), ('count', at + 12, b'\0'),
                                     ('box', at, b'free')):
                with self.subTest(job=record['job'], source=record['source'], fault=name):
                    changed = bytearray(data)
                    self.assertNotEqual(changed[place:place + len(new)], new)
                    changed[place:place + len(new)] = new
                    self.assertTrue(self.judge(record, changed))
            self.assertGreater(size, 22)
        # A cut after the last chapter has none, in both programs.
        self.assertEqual(checker.nero_problems(None, None, 0, True), [])
        self.assertTrue(checker.nero_problems(None, (b'', [(0, b'one')]), 0, True))
        self.assertTrue(checker.nero_problems((b'', [(0, b'one')]), None, 0, True))
        # The first chapter can start after 0, which a wrong start of 0 would hide.
        late, wrong = (b'', [(0.5, b'one')]), (b'', [(0, b'one')])
        self.assertEqual(checker.nero_problems(late, late, 0, True), [])
        self.assertTrue(checker.nero_problems(wrong, late, 0, True))

    def test_chapters_of_equal_size_beside_a_timecode(self):
        with tempfile.TemporaryDirectory() as temporary:
            source, output, listed = (Path(temporary) / name for name in ('in.mp4', 'out.mp4', 'chapters.txt'))
            listed.write_text(';FFMETADATA1\n' + ''.join(
                f'[CHAPTER]\nTIMEBASE=1/1000\nSTART={n * 200}\nEND={n * 200 + 200}\ntitle=ch{n}\n' for n in (0, 1)))
            quiet = [self.tools['ffmpeg'], '-nostdin', '-v', 'error', '-y', '-i']
            maps = ['-map', '0:v:0', '-map', '0:a:0', '-c', 'copy']
            video = Path(self.records[0]['source']).with_name('split_vp9.mp4')
            subprocess.run([*quiet, str(video), '-i', str(listed), *maps, '-map_chapters', '1',
                            '-timecode', '10:00:00:12', str(source)], check=True)
            subprocess.run([*quiet, str(source), *maps, '-movflags', '+faststart', str(output)], check=True)
            made = {**self.records[0], 'input': str(source), 'source': str(source), 'output': str(output),
                    'args': ['-i', 'INPUT', *maps, 'OUTPUT'],
                    'detail': {'streams': [{'stream_index': n, 'track_id': n + 1, 'source_track_id': n + 1}
                                           for n in (0, 1)]}}
            data = output.read_bytes()
            sizes = data.index(b'stsz', data.index(b'gmhd')) + 8
            self.assertEqual(data[sizes:sizes + 8], bytes([0, 0, 0, 17, 0, 0, 0, 2]))

            def problems(data):
                # ffmpeg leaves a free box before the media, which our copies never have.
                return [p for p in self.judge(made, data) if not p.startswith('layout: ')]

            self.assertEqual(problems(data), [])
            encoding = data.index(b'\0\0\0\x0cencd') + 11
            for name, at in {'first encoding': encoding, 'second title': encoding + 5,
                             'timecode': data.index(b'tmcd', data.index(b'stsd', data.index(b'nmhd'))) + 19}.items():
                with self.subTest(fault=name):
                    changed = bytearray(data)
                    changed[at] ^= 1
                    self.assertTrue(problems(changed))


if __name__ == '__main__':
    unittest.main()
