"""scripts/av1_corpus_speed.py: what each profile sample counts for, and the ratios."""
import pathlib
import sys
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

    def test_a_decoder_sample_goes_to_its_innermost_module(self):
        self.assertEqual(speed.family([
            ('coreav_av1::symbol::SymbolDecoder::read', DECODER + 'symbol.rs:7'),
            ('coreav_av1::tile::Tile<S>::block', DECODER + 'tile.rs:3'),
        ]), 'decoder symbol')
        self.assertEqual(speed.family([('memcpy', '??:0')]), 'other')

    def test_reads_every_inlined_frame_of_each_address(self):
        self.assertEqual(speed.chains('0x10\nf\na.rs:1\ng\nb.rs:2\n0x20\nh\nc.rs:3\n'),
                         {16: [('f', 'a.rs:1'), ('g', 'b.rs:2')], 32: [('h', 'c.rs:3')]})


class Summary(unittest.TestCase):
    def test_files_weigh_the_same(self):
        text = speed.summary([
            {'seconds': {'candidate': 2.0, 'oracle': 1.0, 'baseline': 4.0}, 'profile': {'a': 1.0}},
            {'seconds': {'candidate': 80.0, 'oracle': 10.0, 'baseline': 40.0}, 'profile': {'b': 1.0}},
        ])
        self.assertIn('candidate / oracle: geometric mean 4.0000', text)
        self.assertIn('candidate / baseline: geometric mean 1.0000', text)
        self.assertIn('| 50.00% | a |', text)


if __name__ == '__main__':
    unittest.main()
