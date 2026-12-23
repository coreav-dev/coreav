"""scripts/av1_conformance.py: reading the reference commands, the archive's
members, the shards, and what the report fails on."""

import contextlib
import io
import json
import pathlib
import sys
import tempfile
import unittest
import zipfile
import zlib

sys.path.insert(0, str(pathlib.Path(__file__).resolve().parents[1]))
import av1_conformance  # noqa: E402


def script(line):
    return f'#!/bin/bash\nset -eu\n{line}\n'.encode()


class Commands(unittest.TestCase):
    def test_plain_and_quoted_commands_read_the_same(self):
        plain = script('$LIBAV1/aomdec $ARGON_STREAMS_INPUT/test1.obu --rawvideo -o '
                       '$ARGON_STREAMS_OUTPUT/out.yuv --annexb --all-layers --oppoint=3')
        quoted = script('"$LIBAV1/aomdec" "$ARGON_STREAMS_INPUT/test1.obu" --rawvideo -o '
                        '"$ARGON_STREAMS_OUTPUT/out.yuv" --annexb --all-layers --oppoint=3')
        want = ('test1.obu', {'annexb': True, 'all_layers': True, 'operating_point': 3})
        self.assertEqual(av1_conformance.configuration(plain), want)
        self.assertEqual(av1_conformance.configuration(quoted), want)

    def test_defaults_are_section_5_operating_point_0_and_one_layer(self):
        stream, options = av1_conformance.configuration(
            script('$LIBAV1/aomdec $ARGON_STREAMS_INPUT/a.obu --rawvideo -o out.yuv'))
        self.assertEqual(options, {'annexb': False, 'all_layers': False, 'operating_point': 0})

    def test_an_unknown_option_or_command_fails(self):
        for line in ('$LIBAV1/aomdec $ARGON_STREAMS_INPUT/a.obu --skip-film-grain',
                     '$LIBAV1/other $ARGON_STREAMS_INPUT/a.obu',
                     '$LIBAV1/aomdec a.obu'):
            with self.assertRaises(SystemExit):
                av1_conformance.configuration(script(line))


class Members(unittest.TestCase):
    def archive(self, data, method):
        buffer = io.BytesIO()
        with zipfile.ZipFile(buffer, 'w', compression=method) as z:
            z.writestr('pad', b'x' * 7)
            z.writestr('member', data)
            info = z.getinfo('member')
        return buffer.getvalue(), info

    def test_a_member_reads_from_a_span_and_checks_its_crc(self):
        data = b'AV1 ' * 100
        for method in (zipfile.ZIP_STORED, zipfile.ZIP_DEFLATED):
            archive, info = self.archive(data, method)
            member = av1_conformance.Member('member', method, info.CRC, info.compress_size,
                                            info.file_size, info.header_offset)
            self.assertEqual(member.read(archive[3:], 3), data)
            broken = av1_conformance.Member('member', method, info.CRC ^ 1, info.compress_size,
                                            info.file_size, info.header_offset)
            with self.assertRaises(SystemExit):
                broken.read(archive, 0)
            self.assertEqual(zlib.crc32(data), info.CRC)


class Shards(unittest.TestCase):
    def test_every_stream_has_one_shard_and_the_same_one_each_time(self):
        streams = [{'group': 'g', 'stream': f's{i}', 'member': ['m', 0, 0, 0, 1000 + i * 37, 0],
                    'configurations': [{'operating_point': i % 3}]} for i in range(50)]
        first = av1_conformance.shard_of(streams, 7)
        self.assertEqual(first, av1_conformance.shard_of(list(reversed(streams)), 7))
        self.assertEqual(set(first.values()), set(range(7)))
        self.assertEqual(len(first), 50)


class Frames(unittest.TestCase):
    def test_native_lines(self):
        text = ('operating-points 2\nframe 64 48 10 1 1 0 2 Key 0 0 0 ab\nformat-change 3\n'
                'frame 8 8 8 0 0 0 0 Inter 1 1 0 cd\nframe 8 8 12 1 1 1 2 IntraOnly 0 0 1 ef\noutput 12\n'
                'output-luma 34\nerror unsupported: x\n')
        out = av1_conformance.native_output(text)
        self.assertEqual(out['frames'], [(64, 48, 'yuv420p10le', 'ab'), (8, 8, 'gbrp', 'cd'),
                                         (8, 8, 'gray12le', 'ef')])
        self.assertEqual(out['kinds'], ['Key T0S0', 'Inter shown again T1S0', 'IntraOnly T0S1'])
        self.assertEqual((out['operating_points'], out['format_changes'], out['output'], out['output-luma'],
                          out['error']), ([2], [3], '12', '34', 'unsupported: x'))

    def test_streams_cut_at_temporal_units(self):
        td = bytes([0x12, 0x00])
        frame = bytes([0x32, 0x02, 0xAA, 0xBB])
        section5 = td + frame + td + frame + td + frame
        self.assertEqual(av1_conformance.unit_offsets(section5, False), [0, 6, 12])
        self.assertEqual(av1_conformance.segments(section5, False, [2]), [section5[:12], section5[12:]])
        annexb = bytes([3, 2, 0x12, 0x00, 1, 7, 0x81, 0x00]) + bytes(1)
        self.assertEqual(av1_conformance.unit_offsets(annexb, True), [0, 4, 6])
        self.assertEqual(av1_conformance.segments(annexb, True, [0, 1]), [annexb[:4], annexb[4:]])

    def test_frames_differ_in_count_or_any_field(self):
        a = [(8, 8, 'yuv420p', 'x')]
        self.assertEqual(av1_conformance.compare_frames(a, a), [])
        self.assertEqual(len(av1_conformance.compare_frames(a, a + a)), 1)
        self.assertEqual(len(av1_conformance.compare_frames(a, [(8, 8, 'yuv420p', 'y')])), 1)


class Oracle(unittest.TestCase):
    def test_the_neutral_color_keeps_identity_matrix_coefficients(self):
        self.assertNotIn('matrix_coefficients', av1_conformance.neutral_color(True)[1])
        self.assertIn('matrix_coefficients=2', av1_conformance.neutral_color(False)[1])
        for identity in (True, False):
            self.assertIn('color_range=pc', av1_conformance.neutral_color(identity)[1])


class Report(unittest.TestCase):
    def report(self, results, divergences):
        with tempfile.TemporaryDirectory() as d:
            r = pathlib.Path(d, 'r.json')
            r.write_text(json.dumps(results))
            v = pathlib.Path(d, 'v.json')
            v.write_text(json.dumps(divergences))
            args = type('Args', (), {'results': [str(r)], 'divergences': str(v)})
            out = io.StringIO()
            with contextlib.redirect_stdout(out):
                try:
                    av1_conformance.report(args)
                    return 0, out.getvalue()
                except SystemExit as e:
                    return e.code, out.getvalue()

    def result(self, problems):
        return {'group': 'g', 'stream': 's', 'command': 'c.sh', 'frames': 2, 'problems': problems}

    def test_a_problem_fails_unless_recorded(self):
        self.assertEqual(self.report([self.result([])], [])[0], 0)
        self.assertEqual(self.report([self.result(['x'])], [])[0], 1)
        recorded = [{'group': 'g', 'stream': 's', 'problems': ['x'], 'reason': 'r'}]
        self.assertEqual(self.report([self.result(['x'])], recorded)[0], 0)
        self.assertEqual(self.report([self.result(['x']), {**self.result(['x']), 'command': 'd.sh'}],
                                     recorded)[0], 0)

    def test_a_divergence_that_disappears_or_changes_fails(self):
        recorded = [{'group': 'g', 'stream': 's', 'problems': ['x'], 'reason': 'r'}]
        self.assertEqual(self.report([self.result([])], recorded)[0], 1)
        self.assertEqual(self.report([self.result(['y'])], recorded)[0], 1)
        self.assertEqual(self.report([], recorded)[0], 1)

    def test_a_decoder_problem_fails_even_when_recorded(self):
        for problem in ['output MD5 a, reference b', 'native exit status 1: e']:
            recorded = [{'group': 'g', 'stream': 's', 'problems': [problem], 'reason': 'r'}]
            self.assertEqual(self.report([self.result([problem])], recorded)[0], 1)


if __name__ == '__main__':
    unittest.main()
