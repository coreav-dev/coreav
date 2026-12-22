"""The record normalization of scripts/av1_headers.py: what the oracle's
trace prints otherwise than the native reader, and what must fail."""

import contextlib
import io
import json
import pathlib
import subprocess
import sys
import tempfile
import types
import unittest
from unittest import mock

sys.path.insert(0, str(pathlib.Path(__file__).resolve().parents[1]))
import av1_headers  # noqa: E402

PREFIX = '[trace_headers @ 0x55d0c0ffee00] '


def oracle(*lines):
    return '\n'.join(PREFIX + line for line in ('Sequence Header', 'Packet: 9 bytes, key frame', *lines))


def intra(text):
    return [f[0] for f in av1_headers.oracle_trace(text)[2]]


def native(*elements):
    return '\n'.join(['unit 0', 'obu frame_header 9'] + [f'element {e}' for e in elements])


class Elements(unittest.TestCase):
    def check(self, native_text, oracle_text):
        mine, _, _, _, _, _ = av1_headers.native_output(native_text)
        theirs, _, _, _ = av1_headers.oracle_trace(oracle_text)
        return av1_headers.compare_elements(mine, theirs)

    def test_elements_before_the_first_packet_are_extradata(self):
        text = PREFIX + '0 seq_profile 000 = 0\n' + oracle('0 show_existing_frame 0 = 0')
        self.assertEqual(self.check(native('0 show_existing_frame 1 0 0'), text), None)

    def test_a_value_difference_fails(self):
        self.assertIn('element 0', self.check(native('0 refresh_frame_flags 8 255 255'),
                                              oracle('0 refresh_frame_flags 11111110 = 254')))

    def test_a_missing_element_fails(self):
        result = self.check(native('0 show_frame 1 1 1'), oracle('0 show_frame 1 = 1', '1 showable_frame 0 = 0'))
        self.assertEqual(result, '1 native elements, 2 in the oracle trace')

    def test_the_extra_restoration_shift_is_folded_into_the_shift(self):
        self.assertEqual(self.check(native('7 lr_unit_shift 1 1 1', '8 lr_unit_extra_shift 1 0 0'),
                                    oracle('7 lr_unit_shift 10 = 1')), None)

    def test_the_shift_bits_still_count(self):
        self.assertIsNotNone(self.check(native('7 lr_unit_shift 1 1 1', '8 lr_unit_extra_shift 1 1 1'),
                                        oracle('7 lr_unit_shift 10 = 1')))

    def test_subexponential_runs_are_joined_without_their_indices(self):
        mine = native('3 subexp_more_bits[1][2] 1 1 1', '4 subexp_more_bits[1][2] 1 1 1',
                      '5 subexp_more_bits[1][2] 1 0 0', '6 subexp_bits[1][2] 4 5 5',
                      '10 subexp_more_bits[1][3] 1 0 0')
        theirs = oracle('3 subexp_more_bits 110 = 2', '6 subexp_bits 0101 = 5', '= 21',
                        '10 subexp_more_bits 0 = 0')
        self.assertEqual(self.check(mine, theirs), None)

    def test_runs_of_different_parameters_are_not_joined(self):
        mine = native('3 subexp_more_bits[1][2] 1 1 1', '4 subexp_more_bits[1][3] 1 0 0')
        self.assertIsNotNone(self.check(mine, oracle('3 subexp_more_bits 10 = 1')))

    def test_delimiters_are_dropped_only_when_asked(self):
        text = 'unit 0\nobu temporal_delimiter 2\nelement 1 obu_type 4 2 2\nobu frame_header 9\nelement 1 obu_type 4 3 3'
        self.assertEqual(len(av1_headers.native_output(text)[0]), 2)
        self.assertEqual(av1_headers.native_output(text, delimiters=False)[0], [(1, 'obu_type', '0011', 3, 4)])


class FrameSummaries(unittest.TestCase):
    def test_subsampling_and_tiles_are_read_in_the_native_form(self):
        line = 'Frame 0:  size 1280x720  upscaled 1280  render 1280x720  subsample 2x1  bitdepth 10  tiles 2x4.'
        _, frames, _, _ = av1_headers.oracle_trace(oracle(line))
        self.assertEqual(frames, [(1280, 720, 1280, 1280, 720, 1, 0, 10, 4, 2)])

    SUMMARY = 'Frame 0:  size 64x48  upscaled 64  render 64x48  subsample 2x2  bitdepth 8  tiles 1x1.'

    def test_each_frame_is_intra_by_its_frame_type(self):
        lines = []
        for frame_type in ('00 = 0', '01 = 1', '10 = 2', '11 = 3'):
            lines += [f'0 frame_type {frame_type}', self.SUMMARY]
        self.assertEqual(intra(oracle(*lines)), [True, False, True, False])

    def test_a_reduced_still_picture_is_intra_and_a_header_copy_is_the_frame_before(self):
        reduced = oracle('0 reduced_still_picture_header 1 = 1', self.SUMMARY, self.SUMMARY)
        self.assertEqual(intra(reduced), [True, True])
        copied = oracle('0 frame_type 01 = 1', self.SUMMARY, self.SUMMARY)
        self.assertEqual(intra(copied), [False, False])
        self.assertEqual(intra(oracle(self.SUMMARY)), [None])


    def test_each_frame_is_shown_by_its_show_frame_and_every_reduced_still_picture_is_shown(self):
        summary = self.SUMMARY
        text = oracle('25 frame_type 00 = 0', '26 show_frame 1 = 1', summary,
                      '25 frame_type 10 = 2', '26 show_frame 0 = 0', summary, summary,
                      '25 frame_type 10 = 2', summary)
        self.assertEqual([f[1] for f in av1_headers.oracle_trace(text)[2]], [True, False, False, None])
        reduced = oracle('0 reduced_still_picture_header 1 = 1', summary)
        self.assertEqual([f[1] for f in av1_headers.oracle_trace(reduced)[2]], [True])

    def test_only_the_last_frame_a_packet_shows_is_output(self):
        summary = self.SUMMARY
        text = oracle('25 frame_type 00 = 0', '26 show_frame 1 = 1', summary,
                      '25 frame_type 00 = 0', '26 show_frame 1 = 1', summary,
                      'Packet: 9 bytes', '25 frame_type 10 = 2', '26 show_frame 1 = 1', summary, summary)
        self.assertEqual([f[1] for f in av1_headers.oracle_trace(text)[2]], [False, True, True, True])

    def test_a_hidden_frame_a_later_show_existing_frame_names_is_output_only_by_it(self):
        summary = self.SUMMARY
        hidden = ['24 show_existing_frame 0 = 0', '25 frame_type 00 = 0', '27 show_frame 0 = 0',
                  '43 refresh_frame_flags 00000100 = 4', summary,
                  '24 show_existing_frame 0 = 0', '25 frame_type 10 = 2', '27 show_frame 0 = 0',
                  '43 refresh_frame_flags 00001000 = 8', summary]
        existing = av1_headers.SHOWN_EXISTING
        for slot, facts in ((2, [(True, existing), (True, False)]), (3, [(True, False), (True, existing)]),
                            (5, [(True, False), (True, False)])):
            text = oracle(*hidden, 'Packet: 5 bytes', '16 show_existing_frame 1 = 1',
                          f'17 frame_to_show_map_idx {slot:03b} = {slot}')
            self.assertEqual(av1_headers.oracle_trace(text)[2], facts, slot)

    def test_showing_an_existing_key_frame_refreshes_every_slot_with_it(self):
        summary = self.SUMMARY
        text = oracle('25 frame_type 00 = 0', '27 show_frame 0 = 0', '43 refresh_frame_flags 00000001 = 1', summary,
                      'Packet: 5 bytes', '16 show_existing_frame 1 = 1', '17 frame_to_show_map_idx 000 = 0',
                      'Packet: 9 bytes', '25 frame_type 01 = 1', '27 show_frame 1 = 1', summary,
                      'Packet: 5 bytes', '16 show_existing_frame 1 = 1', '17 frame_to_show_map_idx 110 = 6')
        self.assertEqual(av1_headers.oracle_trace(text)[2], [(True, av1_headers.SHOWN_EXISTING), (False, True)])

    def test_a_shown_frame_before_a_show_existing_frame_of_its_packet_is_not_output(self):
        summary = self.SUMMARY
        text = oracle('25 frame_type 10 = 2', '27 show_frame 0 = 0', '43 refresh_frame_flags 00000001 = 1', summary,
                      'Packet: 9 bytes', '25 frame_type 10 = 2', '27 show_frame 1 = 1',
                      '43 refresh_frame_flags 00000010 = 2', summary,
                      '16 show_existing_frame 1 = 1', '17 frame_to_show_map_idx 000 = 0')
        self.assertEqual(av1_headers.oracle_trace(text)[2], [(True, av1_headers.SHOWN_EXISTING), (True, False)])


class FrameTypes(unittest.TestCase):
    def test_decoded_frames_are_counted_by_the_oracle_frame_type(self):
        dispositions = {0: 'decoded', 1: 'decoded', 2: 'decoded'}
        self.assertEqual(av1_headers.frame_dispositions(dispositions, [True, False, True]), (2, 1, []))

    def test_a_frame_not_decoded_or_of_unknown_type_is_a_problem(self):
        for dispositions, intra in (({0: 'inter-frame'}, [False]), ({0: 'decoded'}, [None]),
                                    ({0: 'decoded', 1: 'decoded'}, [True])):
            _, _, problems = av1_headers.frame_dispositions(dispositions, intra)
            self.assertTrue(problems, (dispositions, intra))


class TileGroups(unittest.TestCase):
    def test_each_group_is_counted_against_the_frame_it_follows(self):
        text = ('frame 64 48 64 64 48 1 1 8 1 1\ntiles 0 0 decoded\n'
                'frame 64 48 64 64 48 1 1 8 2 1\ntiles 0 0 screen-content-tools\ntiles 1 1 screen-content-tools\n'
                'frame 64 48 64 64 48 1 1 8 2 1\ntiles 0 1 inter-frame')
        tiles = av1_headers.native_output(text)[3]
        self.assertEqual(tiles, [(0, 1, 'decoded'), (1, 1, 'screen-content-tools'),
                                 (1, 1, 'screen-content-tools'), (2, 2, 'inter-frame')])

    def frames(self, *tiles):
        return [(64, 48, 64, 64, 48, 1, 1, 8, cols, rows) for cols, rows in tiles]

    def test_every_frame_has_one_disposition_for_all_its_tiles(self):
        frames = self.frames((2, 1), (1, 1))
        whole = [(0, 2, 'decoded'), (1, 1, 'screen-content-tools')]
        self.assertEqual(av1_headers.tile_dispositions(frames, whole),
                         ({0: 'decoded', 1: 'screen-content-tools'}, []))
        split = [(0, 1, 'decoded'), (0, 1, 'decoded'), (1, 1, 'inter-frame')]
        self.assertEqual(av1_headers.tile_dispositions(frames, split)[0], {0: 'decoded', 1: 'inter-frame'})

    def test_missing_extra_or_mixed_tile_records_are_problems(self):
        frames = self.frames((2, 1), (1, 1))
        for tiles in ([(0, 1, 'decoded'), (1, 1, 'decoded')],
                      [(1, 1, 'decoded')],
                      [(0, 3, 'decoded'), (1, 1, 'decoded')],
                      [(0, 1, 'decoded'), (0, 1, 'screen-content-tools'), (1, 1, 'decoded')],
                      [(-1, 1, 'decoded'), (0, 2, 'decoded'), (1, 1, 'decoded')]):
            dispositions, problems = av1_headers.tile_dispositions(frames, tiles)
            self.assertTrue(problems, tiles)


class Pictures(unittest.TestCase):
    outputs = [(0, None, None), (1, None, None), (2, None, None), (3, None, None)]
    facts = [(True, True), (False, True), (True, True), (True, True)]

    def compare(self, samples, required, md5s=('a', 'b', 'c', 'd'), facts=None, outputs=None, decoded=None):
        return av1_headers.picture_dispositions(
            samples, samples if decoded is None else decoded, self.outputs if outputs is None else outputs,
            list(md5s), required, facts or self.facts)

    def test_final_frames_equal_to_the_oracle_are_counted(self):
        samples = {0: ('final', 'a'), 1: ('final', 'b'), 2: ('final', 'c'), 3: ('final', 'd')}
        for required in (False, True):
            self.assertEqual(self.compare(samples, required), (4, [], []))

    def test_an_intra_frame_left_unpredicted_is_a_problem(self):
        samples = {0: ('final', 'a'), 1: ('final', 'b'), 2: ('final', 'c'), 3: ('unpredicted', None)}
        for required in (False, True):
            equal, _, problems = self.compare(samples, required)
            self.assertEqual(equal, 3)
            self.assertIn('frame 3: an intra frame\'s samples unpredicted', problems)

    def test_a_different_or_missing_md5_is_a_problem(self):
        final = {0: ('final', 'a'), 1: ('final', 'b'), 2: ('final', 'c'), 3: ('final', 'd')}
        for samples, md5s in (({**final, 0: ('final', 'x')}, 'abcd'), (final, 'abc')):
            equal, _, problems = self.compare(samples, False, md5s)
            self.assertEqual((equal, len(problems)), (3, 1), (samples, md5s))

    def test_an_unpredicted_inter_frame_is_listed_unless_every_frame_is_required(self):
        samples = {0: ('final', 'a'), 1: ('unpredicted', None), 2: ('final', 'c'), 3: ('final', 'd')}
        self.assertEqual(self.compare(samples, False), (3, [(1, 'prediction')], []))
        equal, listed, problems = self.compare(samples, True)
        self.assertEqual((equal, listed, len(problems)), (3, [], 2))

    def test_samples_in_a_state_the_decoder_no_longer_reports_are_a_problem(self):
        samples = {0: ('final', 'a'), 1: ('final', 'b'), 2: ('unfiltered', None), 3: ('final', 'd')}
        for required in (False, True):
            equal, listed, problems = self.compare(samples, required)
            self.assertEqual((equal, listed, len(problems)), (3, [], 2))

    def test_decoded_tiles_without_samples_are_a_problem(self):
        samples = {0: ('final', 'a'), 1: ('final', 'b'), 2: ('not-decoded', None), 3: ('final', 'd')}
        _, _, problems = self.compare(samples, False)
        self.assertEqual(len(problems), 2)

    def test_an_output_without_samples_is_a_problem(self):
        _, _, problems = self.compare({0: ('final', 'a'), 1: ('final', 'b'), 3: ('final', 'd')}, False)
        self.assertEqual(len(problems), 1)

    def test_a_decoded_hidden_frame_without_samples_is_a_problem(self):
        facts = [(True, True), (False, False)]
        for required in (False, True):
            _, _, problems = self.compare({0: ('final', 'a')}, required, 'a', facts=facts,
                                          outputs=[(0, None, None)], decoded=[0, 1])
            self.assertEqual(problems, ['frame 1: tiles decoded, but no samples reported'], required)

    def test_a_frame_shown_again_is_judged_by_the_samples_its_header_reports(self):
        samples = {0: ('final', 'a'), 1: ('final', 'x')}
        facts = [(True, True), (False, av1_headers.SHOWN_EXISTING)]
        outputs = [(0, None, None), (None, ('final', 'b'), 1), (None, ('final', 'a'), 0)]
        self.assertEqual(self.compare(samples, True, 'aba', facts=facts, outputs=outputs), (3, [], []))
        outputs = [(0, None, None), (None, ('unpredicted', None), 1)]
        self.assertEqual(self.compare({0: ('final', 'a'), 1: ('unpredicted', None)}, False, 'ab', facts=facts,
                                      outputs=outputs), (1, [(1, 'prediction')], []))

    def test_a_frame_shown_again_must_be_in_the_state_of_the_frame_the_oracle_shows_again(self):
        samples = {0: ('final', 'a'), 1: ('final', 'b')}
        facts = [(True, True), (True, av1_headers.SHOWN_EXISTING)]
        for origin, why in ((1, 'frame 1, whose samples are final'), (None, 'no frame')):
            outputs = [(0, None, None), (None, ('unpredicted', None), origin)]
            for required in (False, True):
                equal, listed, problems = self.compare(samples, required, 'ab', facts=facts, outputs=outputs)
                self.assertEqual((equal, listed), (1, []), (origin, required))
                self.assertEqual(problems[0], f'output 1: shown again with samples unpredicted, but the oracle '
                                              f'shows again {why}')

    def test_a_hidden_frame_must_be_final_when_every_frame_is_required(self):
        samples = {0: ('final', 'a'), 1: ('unpredicted', None)}
        facts = [(True, True), (False, False)]
        outputs = [(0, None, None)]
        self.assertEqual(self.compare(samples, False, 'a', facts=facts, outputs=outputs), (1, [], []))
        self.assertEqual(len(self.compare(samples, True, 'a', facts=facts, outputs=outputs)[2]), 1)

    def test_an_intra_frame_the_trace_gives_no_output_fact_for_is_compared(self):
        samples = {0: ('final', 'a'), 1: ('final', 'b'), 2: ('final', 'c'), 3: ('final', 'd')}
        facts = [(True, True), (False, True), (True, None), (True, True)]
        self.assertEqual(self.compare(samples, False, facts=facts), (4, [], []))

    def test_a_frame_the_oracle_outputs_that_the_decoder_does_not_give_out_is_a_problem(self):
        samples = {0: ('final', 'a'), 1: ('final', 'b'), 2: ('final', 'c'), 3: ('final', 'd')}
        outputs = [(0, None, None), (1, None, None), (3, None, None)]
        for required in (False, True):
            equal, listed, problems = self.compare(samples, required, 'abd', outputs=outputs)
            self.assertEqual((equal, listed, problems),
                             (3, [], ['frame 2: samples not given out, but the oracle outputs the frame']))

    def test_an_intra_frame_the_oracle_does_not_show_is_a_problem_when_given_out(self):
        samples = {0: ('final', 'a'), 1: ('final', 'b'), 2: ('final', 'c'), 3: ('final', 'd')}
        for output in (False, av1_headers.SHOWN_EXISTING):
            facts = [(True, True), (False, True), (True, output), (True, True)]
            for required in (False, True):
                equal, listed, problems = self.compare(samples, required, facts=facts)
                self.assertEqual((equal, listed, len(problems)), (3, [], 1))


class OutputEvents(unittest.TestCase):
    oracle = {0: (0, True), 1: (2, True), 2: (1, False)}

    def test_each_output_is_the_frame_the_oracle_outputs_for_its_temporal_unit(self):
        self.assertEqual(av1_headers.output_events([(0, 0), (1, 2), (2, None)], self.oracle), [])

    def test_a_hidden_frame_given_out_in_place_of_the_frame_the_oracle_outputs_is_a_problem(self):
        problems = av1_headers.output_events([(0, 0), (1, 1), (2, None)], self.oracle)
        self.assertEqual(problems, ['output 1 (frame 1) in temporal unit 1: the oracle outputs frame 2 at its '
                                    'frame header there'])

    def test_a_frame_shown_again_where_the_oracle_outputs_another_way_is_a_problem(self):
        problems = av1_headers.output_events([(0, None), (1, 2), (3, None), (2, 1)], self.oracle)
        self.assertEqual(problems, [
            'output 0, shown again in temporal unit 0: the oracle outputs frame 0 at its frame header there',
            'output 2, shown again in temporal unit 3: the oracle outputs no frame there',
            'output 3 (frame 1) in temporal unit 2: the oracle outputs frame 1 again there'])


class Streams(unittest.TestCase):
    summary = 'Frame 0:  size 64x48  upscaled 64  render 64x48  subsample 2x2  bitdepth 8  tiles 1x1.'
    md5 = '89d15851611da6393b2b5689acf673a1'
    headers = [[('frame_type', '00', 0), ('show_frame', '1', 1)], [('frame_type', '01', 1), ('show_frame', '1', 1)]]

    def trace(self):
        lines = ['Packet: 100 bytes']
        for frame in self.headers:
            lines += [f'{25 + i * 2} {k} {b} = {v}' for i, (k, b, v) in enumerate(frame)] + [self.summary]
        return '\n'.join(PREFIX + line for line in lines)

    def record(self, upper_shown):
        lines = ['unit 0']
        for frame, headers in enumerate(self.headers):
            lines += [f'element {25 + i * 2} {k} {len(b)} {v} {v}' for i, (k, b, v) in enumerate(headers)]
            lines += ['frame 64 48 64 64 48 1 1 8 1 1', 'tiles 0 0 ' + ('inter-frame' if frame else 'decoded')]
            if not frame:
                lines += ['samples final ' + self.md5, 'shown 64 48 8 1 1 0 0 0 0 2']
        if upper_shown:
            lines += ['shown 64 48 8 1 1 0 0 0 1 2']
        return '\n'.join(lines)

    def compare(self, name, trace, record, md5s, required=True):
        with tempfile.TemporaryDirectory() as directory:
            d = pathlib.Path(directory)
            stream = d / name
            stream.write_bytes(b'not decoded: the native record is given')
            key = av1_headers.stream_key(stream)
            (d / f'{key}.trace').write_text(trace)
            frames = {'frames': [{'width': 64, 'height': 48, 'pix_fmt': 'yuv420p'}] * len(md5s)}
            (d / f'{key}.frames.json').write_text(json.dumps(frames))
            (d / f'{key}.framemd5').write_text(''.join(f'0, {i}, {i}, 1, 4608, {m}\n' for i, m in enumerate(md5s)))
            record = subprocess.CompletedProcess([], 0, stdout=record, stderr='')
            with mock.patch.object(av1_headers.subprocess, 'run', return_value=record), \
                    contextlib.redirect_stdout(io.StringIO()):
                status = av1_headers.compare(types.SimpleNamespace(
                    native='native', oracle_out=d, out=d / 'result.json', streams=[str(stream)],
                    require_pictures=required))
            return status, json.loads((d / 'result.json').read_text())['results'][0]

    def test_a_lower_layer_given_out_in_place_of_the_upper_one_fails_a_required_stream(self):
        self.assertEqual(av1_headers.oracle_trace(self.trace())[2], [(True, False), (False, True)])
        for upper_shown in (False, True):
            status, result = self.compare('filtered-layers.ivf', self.trace(), self.record(upper_shown), [self.md5])
            self.assertEqual((status, result['required'], result['pictures_equal']), (1, True, 0), upper_shown)

    def test_an_intra_frame_shown_only_by_show_existing_frame_is_compared_where_the_oracle_outputs_it(self):
        md5s = ['1' * 32, '2' * 32, '3' * 32]
        key = [('show_existing_frame', 1, 0), ('frame_type', 2, 0), ('show_frame', 1, 1)]
        hidden = [('show_existing_frame', 1, 0), ('frame_type', 2, 2), ('show_frame', 1, 0),
                  ('refresh_frame_flags', 8, 1)]
        inter = [('show_existing_frame', 1, 0), ('frame_type', 2, 1), ('show_frame', 1, 1),
                 ('refresh_frame_flags', 8, 0)]
        existing = [('show_existing_frame', 1, 1), ('frame_to_show_map_idx', 3, 0)]

        def elements(fields, native=False):
            return [f'element {i * 8} {name} {width} {value} {value}' if native
                    else f'{i * 8} {name} {value:0{width}b} = {value}'
                    for i, (name, width, value) in enumerate(fields)]

        trace = '\n'.join(PREFIX + line for line in [
            'Packet: 50 bytes', *elements(key), self.summary,
            'Packet: 100 bytes', *elements(hidden), self.summary, *elements(inter), self.summary,
            'Packet: 10 bytes', *elements(existing)])
        frame, shown = 'frame 64 48 64 64 48 1 1 8 1 1', 'shown 64 48 8 1 1 0'

        def record(hidden_given_out):
            lines = ['unit 0', *elements(key, True), frame, 'tiles 0 0 decoded', 'samples final ' + md5s[0],
                     shown + ' 0 0 0 2', 'unit 1', *elements(hidden, True), frame, 'tiles 0 0 decoded',
                     'samples final ' + md5s[2]]
            lines += [shown + ' 0 0 0 2'] if hidden_given_out else []
            lines += [*elements(inter, True), frame, 'tiles 0 0 decoded', 'samples final ' + md5s[1]]
            lines += [] if hidden_given_out else [shown + ' 0 0 0 2']
            return '\n'.join(lines + ['unit 2', 'obu frame_header 2', *elements(existing, True),
                                      'samples final ' + md5s[2], shown + ' 1 0 0 2'])

        existing_only = av1_headers.SHOWN_EXISTING
        self.assertEqual(av1_headers.oracle_trace(trace)[2], [(True, True), (True, existing_only), (False, True)])
        for name, required in (('filtered-show-existing.ivf', True), ('show-existing.ivf', False)):
            status, result = self.compare(name, trace, record(False), md5s, required=required)
            self.assertEqual((status, result['pictures_equal'], result['outputs_not_compared'], result['problems']),
                             (0, 3, [], []), name)
            status, result = self.compare(name, trace, record(True), md5s, required=required)
            self.assertEqual(status, 1, name)
            self.assertIn('output 1 (frame 1): given out, but the oracle does not output the frame at its frame '
                          f'header ({existing_only})', result['problems'])


class Witnesses(unittest.TestCase):
    def elements(self, text):
        return av1_headers.oracle_trace(oracle(*text))[0]

    def test_a_filtered_recipe_must_show_a_loop_filter_level_above_0(self):
        unfiltered = self.elements(['41 loop_filter_level[0] 000000 = 0', '47 loop_filter_level[1] 000000 = 0'])
        self.assertEqual(av1_headers.missing_witnesses('filtered-aom', unfiltered),
                         [('loop_filter_level[0]', 'loop_filter_level[1]')])
        filtered = self.elements(['41 loop_filter_level[0] 000000 = 0', '47 loop_filter_level[1] 000110 = 6'])
        self.assertEqual(av1_headers.missing_witnesses('filtered-aom', filtered), [])

    def test_named_recipes_must_show_their_own_elements_and_other_streams_none(self):
        filtered = self.elements(['41 loop_filter_level[0] 000110 = 6', '90 delta_lf_present 0 = 0'])
        self.assertEqual(av1_headers.missing_witnesses('filtered-delta-lf', filtered), [('delta_lf_present',)])
        for name in ('filtered-random-1-0000', 'filters-off-aom', 'loop-restoration'):
            self.assertEqual(av1_headers.missing_witnesses(name, []), [], name)

    def test_superblock_recipes_must_show_128x128_superblocks(self):
        small = self.elements(['66 use_128x128_superblock 0 = 0'])
        self.assertEqual(av1_headers.missing_witnesses('filters-off-superblock-128', small),
                         [('use_128x128_superblock',)])
        large = self.elements(['66 use_128x128_superblock 1 = 1'])
        self.assertEqual(av1_headers.missing_witnesses('filters-off-superblock-128', large), [])


class ShownFrames(unittest.TestCase):
    def test_a_frame_header_that_shows_a_frame_again_carries_its_samples(self):
        text = '\n'.join([
            'unit 0', 'obu tile_group 9', 'frame 64 48 64 64 48 1 1 8 1 1', 'tiles 0 0 decoded',
            'samples final aa', 'shown 64 48 8 1 1 0 0 0 0 2',
            'unit 1', 'obu frame_header 2', 'samples final bb', 'shown 64 48 8 1 1 0 1 0 0 2'])
        _, _, shown, _, samples, _ = av1_headers.native_output(text)
        self.assertEqual(samples, {0: ('final', 'aa')})
        self.assertEqual([(source, existing) for _, _, source, existing in shown],
                         [(0, None), (None, ('final', 'bb'))])


if __name__ == '__main__':
    unittest.main()
