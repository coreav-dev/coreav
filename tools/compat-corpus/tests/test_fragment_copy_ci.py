import os
from pathlib import Path
import struct
import subprocess
import sys
import tempfile
import unittest

ROOT = Path(__file__).resolve().parents[3]
sys.path.insert(0, str(Path(__file__).resolve().parents[1]))
import fragment_copy_ci as checker
import remux_check


class Ends(unittest.TestCase):
    def test_the_frame_shown_last_ends_the_media(self):
        cases = [('no reordering', [(0, 10), (10, 10), (20, 30)], 50),
                 ('reordering', [(10, 10), (40, 10), (20, 10), (30, 10)], 50),
                 ('a gap after an earlier frame', [(10, 10), (50, 900), (930, 10), (940, 10)], 950),
                 ('a gap where the last frame is decoded', [(10, 10), (950, 900), (930, 10), (940, 10)], 960),
                 ('rounded times', [(33, 33), (133, 34), (67, 33), (100, 33)], 167),
                 ('a last sample without a duration', [(10, 10), (20, 10), (30, 0)], 40),
                 ('no duration at all', [(10, 0)], 10)]
        for name, samples, end in cases:
            with self.subTest(name):
                self.assertEqual(checker.presented_end(samples), end)


def declared(data, ticks):
    """`data`, a file of one track, with an edit, a track and a movie of
    `ticks` in its version 0 headers."""
    data = bytearray(data)
    for kind, at in ((b'elst', 12), (b'tkhd', 24), (b'mvhd', 20)):
        struct.pack_into('>I', data, data.index(kind) + at, ticks)
    return bytes(data)


@unittest.skipUnless(os.environ.get('COREAV_CURRENT_CI_ORACLE') == '1', 'needs the pinned ffmpeg and a build')
class Copies(unittest.TestCase):
    # The third value is the length in ms known from how the source is made, not
    # from the checker's rule: 20 frames of 100 ms, and in the second source 10 s
    # more before the 13th. The last value is a length that is too long.
    SOURCES = (('even', 'null', 2_000, 1_800),
               ('gap', 'setpts=PTS+if(gte(N\\,12)\\,100\\,0)', 12_000, 21_600))

    def test_a_copy_must_state_the_time_its_frames_are_shown(self):
        import test_oracle
        pair = test_oracle.require()
        tools = {'ffmpeg': str(pair.ffmpeg), 'ffprobe': str(pair.ffprobe)}
        coreav = os.environ.get('COREAV_BINARY', str(ROOT / 'target/release/coreav'))
        with tempfile.TemporaryDirectory() as temporary:
            for name, times, length, wrong in self.SOURCES:
                source, output = (str(Path(temporary) / f'{name}-{kind}.mp4') for kind in ('source', 'copy'))
                subprocess.run([tools['ffmpeg'], '-nostdin', '-v', 'error', '-f', 'lavfi', '-i', 'testsrc2=s=64x48:r=10',
                                '-vf', times, '-fps_mode', 'passthrough', '-frames:v', '20', '-c:v', 'libx264',
                                '-threads', '1', '-g', '100', '-bf', '2', '-x264-params', 'b-adapt=0',
                                '-movflags', '+frag_keyframe+empty_moov+delay_moov', source], check=True)
                subprocess.run([coreav, 'ffmpeg', '-v', 'error', '-i', source, '-c', 'copy', output], check=True,
                               env={**os.environ, 'COREAV_FALLBACK': 'none'})
                data = Path(output).read_bytes()
                with self.subTest(source=name):
                    self.assertEqual(remux_check.trak_fields(output, 0)['edits'][0][0], length)
                    self.assertEqual(data, declared(data, length))
                    self.assertEqual(checker.problems(source, output, tools), [])
                # The decode durations end 200 ms early with two B-frames, and
                # the gap counted for the last frame makes the copy too long.
                for ticks in (length - 200, length - 1, length + 1, wrong):
                    Path(output).write_bytes(declared(data, ticks))
                    with self.subTest(source=name, ticks=ticks):
                        found = checker.problems(source, output, tools)
                        self.assertTrue(any('edit list' in problem for problem in found), found)


if __name__ == '__main__':
    unittest.main()
