"""The record normalization of scripts/av1_headers.py: what the oracle's
trace prints otherwise than the native reader, and what must fail."""

import pathlib
import sys
import unittest

sys.path.insert(0, str(pathlib.Path(__file__).resolve().parents[1]))
import av1_headers  # noqa: E402

PREFIX = '[trace_headers @ 0x55d0c0ffee00] '


def oracle(*lines):
    return '\n'.join(PREFIX + line for line in ('Sequence Header', 'Packet: 9 bytes, key frame', *lines))


def native(*elements):
    return '\n'.join(['unit 0', 'obu frame_header 9'] + [f'element {e}' for e in elements])


class Elements(unittest.TestCase):
    def check(self, native_text, oracle_text):
        mine, _, _, _, _, _ = av1_headers.native_output(native_text)
        theirs, _, _ = av1_headers.oracle_trace(oracle_text)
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
        _, frames, _ = av1_headers.oracle_trace(oracle(line))
        self.assertEqual(frames, [(1280, 720, 1280, 1280, 720, 1, 0, 10, 4, 2)])

    def test_each_frame_has_the_intra_and_screen_content_facts_of_its_header(self):
        summary = 'Frame 0:  size 64x48  upscaled 64  render 64x48  subsample 2x2  bitdepth 8  tiles 1x1.'
        selected = PREFIX + '80 seq_choose_screen_content_tools 1 = 1\n' + oracle(
            '25 frame_type 00 = 0', '29 allow_screen_content_tools 1 = 1', summary,
            '25 frame_type 01 = 1', '29 allow_screen_content_tools 0 = 0', summary,
            '25 frame_type 10 = 2', summary)
        self.assertEqual(av1_headers.oracle_trace(selected)[2], [(True, True), (False, False), (True, None)])
        forced = PREFIX + '80 seq_choose_screen_content_tools 0 = 0\n' + PREFIX + \
            '81 seq_force_screen_content_tools 0 = 0\n' + oracle(summary, '25 frame_type 11 = 3', summary)
        self.assertEqual(av1_headers.oracle_trace(forced)[2], [(True, False), (False, False)])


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
    dispositions = {0: 'decoded', 1: 'inter-frame', 2: 'decoded', 3: 'screen-content-tools'}
    outputs = [0, 1, 2, 3]

    facts = [(True, False), (False, False), (True, False), (True, True)]

    def compare(self, samples, filters_off, md5s=('a', 'b', 'c', 'd'), facts=None):
        return av1_headers.picture_dispositions(
            self.dispositions, samples, self.outputs, list(md5s), filters_off, facts or self.facts)

    def test_final_intra_frames_equal_to_the_oracle_are_counted(self):
        samples = {0: ('final', 'a'), 2: ('final', 'c')}
        for filters_off in (False, True):
            self.assertEqual(self.compare(samples, filters_off),
                             (2, [(3, 'screen-content-tools')], []))

    def test_a_different_or_missing_md5_is_a_problem(self):
        for samples, md5s in (({0: ('final', 'x'), 2: ('final', 'c')}, 'abcd'),
                              ({0: ('final', 'a'), 2: ('final', 'c')}, 'ab')):
            equal, _, problems = self.compare(samples, False, md5s)
            self.assertEqual((equal, len(problems)), (1, 1), (samples, md5s))

    def test_unfiltered_frames_are_listed_unless_the_filters_are_off(self):
        samples = {0: ('final', 'a'), 2: ('unfiltered', None)}
        self.assertEqual(self.compare(samples, False),
                         (1, [(2, 'in-loop filters'), (3, 'screen-content-tools')], []))
        equal, listed, problems = self.compare(samples, True)
        self.assertEqual((equal, listed, len(problems)), (1, [(3, 'screen-content-tools')], 1))

    def test_decoded_tiles_without_samples_are_a_problem(self):
        _, _, problems = self.compare({0: ('final', 'a'), 2: ('not-decoded', None)}, False)
        self.assertEqual(len(problems), 1)


    def test_a_disposition_the_oracle_headers_contradict_is_a_problem(self):
        samples = {0: ('final', 'a'), 2: ('final', 'c')}
        for facts in ([(True, False), (True, False), (True, False), (True, True)],
                      [(True, False), (False, False), (True, False), (True, False)],
                      [(True, False), (False, False), (True, True), (True, True)],
                      [(True, False), (False, False), (True, False)]):
            for filters_off in (False, True):
                _, _, problems = self.compare(samples, filters_off, facts=facts)
                self.assertEqual(len(problems), 1, (facts, filters_off))


if __name__ == '__main__':
    unittest.main()
