"""scripts/av1_conformance.py: reading the reference commands, the archive's
members, the shards, and what the report fails on."""

import contextlib
import io
import json
import pathlib
import subprocess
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

    def test_threads_must_print_what_one_thread_does(self):
        def done(status, text):
            return subprocess.CompletedProcess([], status, text.encode())
        one = done(0, 'frame a\noutput b\n')
        self.assertEqual(av1_conformance.threads_differ(one, done(0, 'frame a\noutput b\n')), [])
        for other in (done(1, 'frame a\noutput b\n'), done(0, 'frame a\noutput c\n'), done(0, 'frame a\n')):
            problem, = av1_conformance.threads_differ(one, other)
            self.assertFalse(self.recordable([problem]))

    def test_streams_cut_at_temporal_units(self):
        td = bytes([0x12, 0x00])
        frame = bytes([0x32, 0x02, 0xAA, 0xBB])
        section5 = td + frame + td + frame + td + frame
        self.assertEqual(av1_conformance.unit_offsets(section5, False), [0, 6, 12])
        self.assertEqual(av1_conformance.segments(section5, False, [2]), [section5[:12], section5[12:]])
        annexb = bytes([3, 2, 0x12, 0x00, 1, 7, 0x81, 0x00]) + bytes(1)
        self.assertEqual(av1_conformance.unit_offsets(annexb, True), [0, 4, 6])
        self.assertEqual(av1_conformance.segments(annexb, True, [0, 1]), [annexb[:4], annexb[4:]])

    def test_equal_frames_and_frames_without_an_md5(self):
        a = [(8, 8, 'yuv420p', 'x'), (8, 8, 'yuv420p', 'y')]
        self.assertEqual(av1_conformance.compare_frames(a, a), [])
        self.assertEqual(av1_conformance.compare_frames(a, [(8, 8, 'yuv420p', None)] * 2), [])
        self.assertFalse(self.recordable(av1_conformance.compare_frames(a, [(8, 9, 'yuv420p', None)] * 2)))

    def test_an_omission_needs_every_other_frame_equal(self):
        a = [(8, 8, 'yuv420p', c) for c in 'abcde']
        omits = av1_conformance.compare_frames(a, a[:1] + a[2:])
        self.assertEqual(omits, ["the oracle omits output frame 1 of 5: (8, 8, 'yuv420p', 'b')"])
        self.assertEqual(len(av1_conformance.compare_frames(a, a[1:4])), 2)
        for theirs in (a[:1] + a[2:4] + [(8, 8, 'yuv420p', 'z')], a + a[:1], a[::-1], a[:4] + [(8, 8, 'gray', 'e')]):
            problems = av1_conformance.compare_frames(a, theirs)
            self.assertEqual(len(problems), 1)
            self.assertFalse(self.recordable(problems))

    def recordable(self, problems):
        return all(p.startswith((av1_conformance.OMITS, av1_conformance.NO_MD5)) for p in problems)


class Oracle(unittest.TestCase):
    def test_the_neutral_color_keeps_identity_matrix_coefficients(self):
        self.assertNotIn('matrix_coefficients', av1_conformance.neutral_color(True)[1])
        self.assertIn('matrix_coefficients=2', av1_conformance.neutral_color(False)[1])
        for identity in (True, False):
            self.assertIn('color_range=pc', av1_conformance.neutral_color(identity)[1])


class Report(unittest.TestCase):
    OMITS = av1_conformance.OMITS + '3 of 9'
    PLAN = {'source': av1_conformance.SOURCE, 'streams': [
        {'group': 'g', 'stream': f's{i}', 'error': i == 5, 'member': ['m', 0, 0, 0, 1000 + i, 0],
         'configurations': [{'command': 'c.sh', 'operating_point': 0}, {'command': 'd.sh', 'operating_point': 1}]}
        for i in range(6)]}

    def shards(self, select=None, split=2, problems=None):
        """The shard results of PLAN; `problems` by stream and operating
        point."""
        assignment = av1_conformance.shard_of(self.PLAN['streams'], split)
        shards = [{'shard': i, 'shards': split, 'select': select, 'results': []} for i in range(split)]
        for s in self.PLAN['streams']:
            if select and select not in f'{s["group"]}/{s["stream"]}':
                continue
            for op, c in enumerate(s['configurations'][:1 if s['error'] else 2]):
                shards[assignment[('g', s['stream'])]]['results'].append(
                    {'group': 'g', 'stream': s['stream'], 'command': c['command'], 'variant': f'op {op}', 'frames': 2,
                     'problems': (problems or {}).get((s['stream'], op), [])})
        return shards

    def divergence(self, problem, variants=('op 1',), stream='s1'):
        return [{'group': 'g', 'stream': stream, 'reason': 'r',
                 'problems': [{'problem': problem, 'variants': list(variants)}]}]

    def report(self, shards, divergences=(), select=None):
        with tempfile.TemporaryDirectory() as d:
            paths = {}
            for name, value in [('plan', self.PLAN), ('divergences', list(divergences)),
                                *((f'shard-{i}', s) for i, s in enumerate(shards))]:
                paths[name] = str(pathlib.Path(d, f'{name}.json'))
                pathlib.Path(paths[name]).write_text(json.dumps(value))
            args = type('Args', (), {'plan': paths.pop('plan'), 'divergences': paths.pop('divergences'),
                                     'select': select, 'results': list(paths.values())})
            with contextlib.redirect_stdout(io.StringIO()):
                try:
                    av1_conformance.report(args)
                    return True
                except SystemExit:
                    return False

    def test_the_results_are_the_plans(self):
        self.assertTrue(self.report(self.shards()))
        self.assertTrue(self.report(self.shards(split=3)))
        self.assertFalse(self.report(self.shards()[:1]))
        self.assertFalse(self.report(self.shards()[:1] * 2))
        self.assertFalse(self.report(self.shards(split=2)[:1] + self.shards(split=3)[1:]))

    def test_a_missing_repeated_or_misplaced_result_fails(self):
        for change in (lambda a, b: a.pop(), lambda a, b: a.append(a[0]), lambda a, b: b.append(a.pop()),
                       lambda a, b: a[0].update(command='e.sh')):
            shards = self.shards()
            change(shards[0]['results'], shards[1]['results'])
            self.assertFalse(self.report(shards))

    def test_a_filtered_run_is_not_a_full_one(self):
        self.assertTrue(self.report(self.shards(select='s1'), select='s1'))
        self.assertFalse(self.report(self.shards(select='s1')))
        self.assertFalse(self.report(self.shards(), select='s1'))
        self.assertTrue(self.report(self.shards(select='s2'), self.divergence(self.OMITS), select='s2'))

    def test_a_problem_fails_unless_recorded_for_its_variant(self):
        shards = self.shards(problems={('s1', 1): [self.OMITS]})
        self.assertFalse(self.report(shards))
        self.assertTrue(self.report(shards, self.divergence(self.OMITS)))
        self.assertFalse(self.report(shards, self.divergence(self.OMITS, ['op 0'])))
        self.assertFalse(self.report(shards, self.divergence(self.OMITS, stream='s2')))
        self.assertFalse(self.report(shards, self.divergence(self.OMITS, ['op 0', 'op 1'])))

    def test_a_divergence_that_disappears_or_changes_fails(self):
        recorded = self.divergence(self.OMITS)
        self.assertFalse(self.report(self.shards(), recorded))
        self.assertFalse(self.report(self.shards(problems={('s1', 1): [av1_conformance.OMITS + '4 of 9']}), recorded))
        self.assertFalse(self.report(self.shards(), self.divergence(self.OMITS, ['op 7'])))

    def test_only_what_the_oracle_does_not_give_can_be_recorded(self):
        for problem in ('output MD5 a, reference b', 'native exit status 1: e', 'the oracle gives no frames: e',
                        *av1_conformance.compare_frames([(8, 8, 'gray', 'a')], [(8, 8, 'gray', 'b')])):
            shards = self.shards(problems={('s1', 1): [problem]})
            self.assertFalse(self.report(shards, self.divergence(problem)))
        no_md5 = av1_conformance.NO_MD5 + 'piece 0: e'
        self.assertTrue(self.report(self.shards(problems={('s1', 1): [no_md5]}), self.divergence(no_md5)))

    LINK = "Link 'graph -1 input from stream 0:0.default' -> 'auto_scale_0.default':"
    CAUSE = f'{av1_conformance.NO_MD5}piece 1: {LINK} / src: / dst: unknown gbr bt709'
    FILTER, OPEN, FINISHED, STOPPED, EMPTY = (
        '[vf#0:0] Terminating thread with return code -38 (Function not implemented)',
        '[vost#0:0/rawvideo] [enc:rawvideo] Could not open encoder before EOF',
        '[vost#0:0/rawvideo] Task finished with error code: -22 (Invalid argument)',
        '[vost#0:0/rawvideo] Terminating thread with return code -22 (Invalid argument)',
        '[out#0/framemd5] Nothing was written into output file, because at least one of its streams received no '
        'packets.')

    def negotiation(self, *closing, cause=CAUSE):
        return self.shards(problems={('s1', 1): [' / '.join([cause, *closing])]})

    def test_a_failed_negotiation_is_the_same_in_any_closing_order(self):
        for closing in ((self.OPEN, self.FINISHED, self.STOPPED, self.EMPTY),
                        (self.FINISHED, self.STOPPED, self.FILTER, self.EMPTY),
                        (self.FINISHED, self.FILTER, self.STOPPED, self.EMPTY)):
            self.assertTrue(self.report(self.negotiation(*closing), self.divergence(self.CAUSE)))

    def test_a_failed_negotiation_with_another_cause_fails(self):
        closing = (self.FINISHED, self.STOPPED, self.EMPTY)
        recorded = self.divergence(self.CAUSE)
        for change in (('bt709', 'bt2020nc'), ('auto_scale_0', 'auto_scale_1'), ('piece 1', 'piece 2'),
                       ('src:', 'src: ycgco'), (self.LINK, 'no link')):
            self.assertFalse(self.report(self.negotiation(*closing, cause=self.CAUSE.replace(*change)), recorded))
        for line in ('[av1] Error parsing OBU data', self.FINISHED.replace('-22 (Invalid', '-12 (Cannot allocate'),
                     self.FILTER.replace('vf#0:0', 'vf#0:1')):
            self.assertFalse(self.report(self.negotiation(line, *closing), recorded))
        self.assertFalse(self.report(self.negotiation(*closing, cause=av1_conformance.NO_MD5 + 'piece 1: e'),
                                     self.divergence(av1_conformance.NO_MD5 + 'piece 1: e')))


if __name__ == '__main__':
    unittest.main()
