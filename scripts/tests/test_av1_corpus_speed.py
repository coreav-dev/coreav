"""scripts/av1_corpus_speed.py: what each profile sample counts for, and the ratios."""
import argparse
import json
import pathlib
import sys
import tempfile
import unittest

sys.path.insert(0, str(pathlib.Path(__file__).resolve().parents[1]))
import av1_corpus_speed as speed  # noqa: E402

KERNELS = '/src/crates/coreav-kernels-av1/src/'
DECODER = '/src/crates/coreav-av1/src/'


class Family(unittest.TestCase):
    def test_a_kernel_sample_goes_to_the_kernel_the_decoder_called(self):
        self.assertEqual(speed.family([
            ('core::num::wrapping_add', '/rustc/library/core/src/num/mod.rs:1'),
            ('coreav_kernels_av1::round2', KERNELS + 'lib.rs:9'),
            ('coreav_kernels_av1::restoration::box_filter::<u8>', KERNELS + 'restoration.rs:80'),
            ('coreav_kernels_av1::restoration::self_guided_filter::<u8>', KERNELS + 'restoration.rs:40'),
            ('coreav_av1::filter::restore', DECODER + 'filter.rs:3'),
        ]), 'kernel restoration: self_guided_filter')

    def test_an_avx2_kernel_counts_for_the_module_it_is_named_after(self):
        self.assertEqual(speed.family([
            ('coreav_kernels_av1::simd::load::<u8>', KERNELS + 'simd.rs:9'),
            ('coreav_kernels_av1::simd::inter::run::<u8, 3, 3>', KERNELS + 'simd/inter.rs:80'),
        ]), 'kernel inter: run')
        self.assertEqual(speed.family([
            ('<coreav_kernels_av1::transform::Butterfly>::dct', KERNELS + 'transform.rs:80'),
        ]), 'kernel transform: dct')
        self.assertEqual(speed.family([
            ('coreav_kernels_av1::simd::cdef::filter::{closure#0}', KERNELS + 'simd/cdef.rs:80'),
        ]), 'kernel cdef: filter')

    def test_a_decoder_sample_goes_to_its_innermost_module(self):
        self.assertEqual(speed.family([
            ('coreav_av1::symbol::SymbolDecoder::read', DECODER + 'symbol.rs:7'),
            ('coreav_av1::tile::Tile<S>::block', DECODER + 'tile.rs:3'),
        ]), 'decoder symbol')
        self.assertEqual(speed.family([('memcpy', '??:0')]), 'other')

    def test_a_library_sample_names_its_file(self):
        self.assertEqual(speed.library('    7f12ab [unknown] (/usr/lib/x86_64-linux-gnu/libc.so.6)'),
                         'library libc.so.6: [unknown]')
        self.assertEqual(speed.library('ffffffff81 clear_page_erms ([kernel.kallsyms])'),
                         'library [kernel.kallsyms]: clear_page_erms')

    def test_reads_every_inlined_frame_of_each_address(self):
        self.assertEqual(speed.chains('0x10\nf\na.rs:1\ng\nb.rs:2\n0x20\nh\nc.rs:3\n'),
                         {16: [('f', 'a.rs:1'), ('g', 'b.rs:2')], 32: [('h', 'c.rs:3')]})


class MatchedFrames(unittest.TestCase):
    def test_arms_that_show_the_same_frames_are_comparable(self):
        self.assertEqual(speed.matched_frames({'candidate': {60}, 'oracle': {60}, 'baseline': {60}}), 60)

    def test_other_or_no_frames_are_refused(self):
        for shown in ({'candidate': {60}, 'oracle': {59}}, {'candidate': {60, 59}, 'oracle': {60}},
                      {'candidate': {0}, 'oracle': {0}}, {'candidate': {60}, 'oracle': set(), 'baseline': {58}}):
            with self.assertRaises(SystemExit):
                speed.matched_frames(shown)


class Coverage(unittest.TestCase):
    def test_a_file_of_another_codec_is_left_out(self):
        self.assertTrue(speed.is_av1('av1', None))
        self.assertFalse(speed.is_av1('h264', None))

    def test_a_file_whose_codec_is_not_known_is_refused(self):
        with self.assertRaisesRegex(SystemExit, 'timeout'):
            speed.is_av1(None, 'timeout')

    def test_records_of_every_shard_are_read(self):
        with tempfile.TemporaryDirectory() as directory:
            for k in range(3):
                (pathlib.Path(directory) / f'shard-{k}.json').write_text(json.dumps([k]))
            self.assertEqual(speed.shard_records(directory, 3), [0, 1, 2])
            with self.assertRaisesRegex(SystemExit, 'shard-3.json'):
                speed.shard_records(directory, 4)


class Summary(unittest.TestCase):
    def test_files_weigh_the_same(self):
        text = speed.summary([
            {'seconds': {'candidate': 2.0, 'oracle': 1.0, 'baseline': 4.0},
             'instructions': {'candidate': 300, 'baseline': 100}, 'profile': {'candidate': {'a': 1.0}}},
            {'seconds': {'candidate': 80.0, 'oracle': 10.0, 'baseline': 40.0},
             'instructions': {'candidate': 300, 'baseline': 900}, 'profile': {'candidate': {'b': 1.0}}},
        ])
        self.assertIn('seconds, candidate / oracle: geometric mean 4.0000', text)
        self.assertIn('seconds, candidate / baseline: geometric mean 1.0000', text)
        self.assertIn('instructions, candidate / baseline: geometric mean 1.0000', text)
        self.assertIn('| 50.00% | a |', text)

    def test_scaling_compares_equal_thread_counts_and_each_decoder_with_itself(self):
        records = [{'cpus': 4, 'scaling': {'1': {'candidate': 8.0, 'oracle': 4.0}, '4': {'candidate': c, 'oracle': 1.0}}}
                   for c in (2.0, 8.0)]
        text = '\n'.join(speed.scaling_summary(records))
        self.assertIn('| 1 | 2.0000 | 2.0000 to 2.0000 | 1.0000 | 1.0000 |', text)
        self.assertIn('| 4 | 4.0000 | 2.0000 to 8.0000 | 0.5000 | 0.2500 |', text)
        with self.assertRaises(SystemExit):
            speed.scaling_summary([*records, {'cpus': 4, 'scaling': {'1': {'candidate': 1.0, 'oracle': 1.0}}}])

    def test_thread_counts_start_at_one(self):
        self.assertEqual(speed.thread_counts('1,8'), [1, 8])
        with self.assertRaises(argparse.ArgumentTypeError):
            speed.thread_counts('4,0')

    def test_a_run_without_a_baseline_has_no_ratio_to_it(self):
        text = speed.summary([{'seconds': {'candidate': 2.0, 'oracle': 1.0}, 'instructions': {'candidate': 300},
                               'profile': {'candidate': {'a': 1.0}}}])
        self.assertNotIn('baseline', text)


if __name__ == '__main__':
    unittest.main()
