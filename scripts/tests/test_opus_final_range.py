"""The final-range check accepts agreeing streams and names the first packet that differs."""

import pathlib
import struct
import sys
import unittest

sys.path.insert(0, str(pathlib.Path(__file__).resolve().parents[1]))
import opus_final_range as check


def stream(*packets):
    return b''.join(struct.pack('>II', len(p), r) + p for p, r in packets)


class Library:
    """A decoder whose final range is the last byte of a packet."""

    def __init__(self, samples=check.FRAME):
        self.samples = samples
        self.channels = None
        self.last = None
        self.open = 0

    def opus_decoder_create(self, _rate, channels, _error):
        self.channels = channels
        self.open += 1
        return 1

    def opus_decoder_destroy(self, _decoder):
        self.open -= 1

    def opus_decode_float(self, _decoder, packet, size, _pcm, _frame, _fec):
        self.last = packet[size - 1]
        return self.samples

    def opus_decoder_ctl(self, _decoder, request, out):
        assert request == check.GET_FINAL_RANGE
        out._obj.value = self.last
        return 0


class FinalRange(unittest.TestCase):
    def test_agreeing_packets_are_counted(self):
        library = Library()
        self.assertEqual(check.check(library, stream((b'\xf8\x05', 5), (b'\xf8\x07', 7))), (2, None))
        self.assertEqual((library.channels, library.open), (1, 0))
        check.check(library, stream((b'\xfc\x05', 5)))
        self.assertEqual(library.channels, 2)

    def test_the_first_difference_is_named(self):
        count, problem = check.check(Library(), stream((b'\xf8\x05', 5), (b'\xf8\x07', 8)))
        self.assertEqual(count, 1)
        self.assertIn('packet 1: final range 0x7, not 0x8', problem)

    def test_another_duration_fails(self):
        self.assertIn('returned 480', check.check(Library(480), stream((b'\xf8\x05', 5)))[1])

    def test_empty_and_cut_streams_fail(self):
        self.assertEqual(check.check(Library(), b''), (0, 'no packets'))
        whole = stream((b'\xf8\x05', 5))
        for size in (4, len(whole) - 1):
            with self.assertRaises(ValueError):
                check.check(Library(), whole[:size])


if __name__ == '__main__':
    unittest.main()
