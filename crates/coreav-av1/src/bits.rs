//! The reader of bits that are not arithmetic coded: the descriptors of
//! section 4.10 and the parsing process of section 8.1.

use crate::error::{Error, Result};
use crate::trace::{Element, Index};

/// A syntax element's name, as the specification's syntax tables write
/// it, with its array subscripts.
#[derive(Clone, Copy)]
pub(crate) struct Label {
    name: &'static str,
    index: Index,
}

impl From<&'static str> for Label {
    fn from(name: &'static str) -> Self {
        Label {
            name,
            index: Index::None,
        }
    }
}

impl From<(&'static str, usize)> for Label {
    fn from((name, i): (&'static str, usize)) -> Self {
        Label {
            name,
            index: Index::One(i),
        }
    }
}

impl From<(&'static str, usize, usize)> for Label {
    fn from((name, i, j): (&'static str, usize, usize)) -> Self {
        Label {
            name,
            index: Index::Two(i, j),
        }
    }
}

/// Reads bits from the most significant bit of the first byte on, and
/// records each element it reads when given a trace.
pub(crate) struct BitReader<'a, 't> {
    data: &'a [u8],
    /// The position of the next bit, counted from the first bit of `data`.
    pos: usize,
    trace: Option<&'t mut Vec<Element>>,
}

impl<'a, 't> BitReader<'a, 't> {
    pub(crate) fn new(data: &'a [u8], trace: Option<&'t mut Vec<Element>>) -> Self {
        BitReader {
            data,
            pos: 0,
            trace,
        }
    }

    /// The position of the next bit (`get_position()`).
    pub(crate) fn position(&self) -> usize {
        self.pos
    }

    /// Bits left before the end of the data.
    pub(crate) fn remaining(&self) -> usize {
        (self.data.len() * 8).saturating_sub(self.pos)
    }

    fn bit(&mut self, what: &'static str) -> Result<u64> {
        let byte = self.data.get(self.pos >> 3).ok_or(Error::Truncated(what))?;
        let bit = (byte >> (7 - (self.pos & 7))) & 1;
        self.pos += 1;
        Ok(u64::from(bit))
    }

    fn bits(&mut self, n: u32, what: &'static str) -> Result<u64> {
        if n as usize > self.remaining() {
            return Err(Error::Truncated(what));
        }
        let mut x = 0u64;
        for _ in 0..n {
            x = (x << 1) | self.bit(what)?;
        }
        Ok(x)
    }

    fn record(&mut self, label: Label, start: usize, raw: u64, value: i64) {
        if let Some(trace) = self.trace.as_deref_mut() {
            trace.push(Element {
                name: label.name,
                index: label.index,
                position: start,
                width: self.pos - start,
                raw,
                value,
            });
        }
    }

    /// An unsigned number of `n` bits, `f(n)`, `n` at most 32.
    pub(crate) fn f(&mut self, n: u32, label: impl Into<Label>) -> Result<u32> {
        let label = label.into();
        let start = self.pos;
        let x = self.bits(n, label.name)?;
        self.record(label, start, x, x as i64);
        Ok(x as u32)
    }

    /// One bit, `f(1)`, as a flag.
    pub(crate) fn flag(&mut self, label: impl Into<Label>) -> Result<bool> {
        Ok(self.f(1, label)? == 1)
    }

    /// A signed number of `n` bits in two's complement, `su(n)`.
    pub(crate) fn su(&mut self, n: u32, label: impl Into<Label>) -> Result<i32> {
        let label = label.into();
        let start = self.pos;
        let raw = self.bits(n, label.name)?;
        let sign = 1u64 << (n - 1);
        let value = if raw & sign != 0 {
            raw as i64 - 2 * sign as i64
        } else {
            raw as i64
        };
        self.record(label, start, raw, value);
        Ok(value as i32)
    }

    /// A number in `0..n` that spends one bit less on its smaller values,
    /// `ns(n)`. `n` is at least 1.
    pub(crate) fn ns(&mut self, n: u32, label: impl Into<Label>) -> Result<u32> {
        let label = label.into();
        let start = self.pos;
        let w = 32 - n.leading_zeros();
        let m = (1u64 << w) - u64::from(n);
        let v = self.bits(w - 1, label.name)?;
        let value = if v < m {
            v
        } else {
            let extra = self.bit(label.name)?;
            (v << 1) - m + extra
        };
        let raw = self.raw_since(start);
        self.record(label, start, raw, value as i64);
        Ok(value as u32)
    }

    /// An unsigned little-endian number of `n` bytes, `le(n)`, `n` at
    /// most 4.
    pub(crate) fn le(&mut self, n: u32, label: impl Into<Label>) -> Result<u32> {
        let label = label.into();
        let start = self.pos;
        let mut t = 0u64;
        for i in 0..n {
            t |= self.bits(8, label.name)? << (8 * i);
        }
        let raw = self.raw_since(start);
        self.record(label, start, raw, t as i64);
        Ok(t as u32)
    }

    /// An unsigned number in up to eight little-endian groups of seven
    /// bits, `leb128()`, with the number of bytes it took.
    pub(crate) fn leb128(&mut self, label: impl Into<Label>) -> Result<(u64, usize)> {
        let label = label.into();
        let start = self.pos;
        let mut value = 0u64;
        let mut bytes = 0;
        for i in 0..8 {
            let byte = self.bits(8, label.name)?;
            value |= (byte & 0x7f) << (i * 7);
            bytes += 1;
            if byte & 0x80 == 0 {
                break;
            }
            if i == 7 {
                return Err(Error::Invalid("leb128 continues past its eighth byte"));
            }
        }
        if value > u64::from(u32::MAX) {
            return Err(Error::Invalid("leb128 value above 2^32 - 1"));
        }
        let raw = self.raw_since(start);
        self.record(label, start, raw, value as i64);
        Ok((value, bytes))
    }

    /// A variable-length unsigned number, `uvlc()`.
    pub(crate) fn uvlc(&mut self, label: impl Into<Label>) -> Result<u32> {
        let label = label.into();
        let start = self.pos;
        let mut leading_zeros = 0u32;
        while self.bit(label.name)? == 0 {
            leading_zeros += 1;
        }
        let value = if leading_zeros >= 32 {
            u64::from(u32::MAX)
        } else {
            self.bits(leading_zeros, label.name)? + (1u64 << leading_zeros) - 1
        };
        let raw = self.raw_since(start);
        self.record(label, start, raw, value as i64);
        Ok(value as u32)
    }

    /// The low 64 bits read since `start`, for the trace.
    fn raw_since(&self, start: usize) -> u64 {
        let mut x = 0u64;
        for p in start..self.pos {
            let bit = self
                .data
                .get(p >> 3)
                .map_or(0, |b| (b >> (7 - (p & 7))) & 1);
            x = (x << 1) | u64::from(bit);
        }
        x
    }

    /// `byte_alignment()` (5.3.5): zero bits up to the next byte boundary.
    pub(crate) fn byte_alignment(&mut self) -> Result<()> {
        while self.pos & 7 != 0 {
            if self.f(1, "zero_bit")? != 0 {
                return Err(Error::Invalid("zero_bit is not 0"));
            }
        }
        Ok(())
    }

    /// `trailing_bits(nbBits)` (5.3.4): a one bit, then zero bits, filling
    /// the rest of the OBU.
    pub(crate) fn trailing_bits(&mut self) -> Result<()> {
        let nb_bits = self.remaining();
        if nb_bits == 0 {
            return Err(Error::Invalid("no room for trailing_one_bit"));
        }
        if self.f(1, "trailing_one_bit")? != 1 {
            return Err(Error::Invalid("trailing_one_bit is not 1"));
        }
        for _ in 1..nb_bits {
            if self.f(1, "trailing_zero_bit")? != 0 {
                return Err(Error::Invalid("trailing_zero_bit is not 0"));
            }
        }
        Ok(())
    }

    /// Moves to the bit at `pos` without reading what lies before it.
    pub(crate) fn seek(&mut self, pos: usize) {
        self.pos = pos;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fixed_width_numbers_are_read_from_the_most_significant_bit() {
        let mut r = BitReader::new(&[0b1010_0000, 0xFF], None);
        assert_eq!(r.f(3, "x"), Ok(0b101));
        assert_eq!(r.position(), 3);
        assert_eq!(r.f(5, "x"), Ok(0));
        assert_eq!(r.f(8, "x"), Ok(0xFF));
        assert_eq!(r.f(1, "end"), Err(Error::Truncated("end")));
    }

    #[test]
    fn a_read_past_the_end_moves_nothing() {
        let mut r = BitReader::new(&[0xFF], None);
        assert_eq!(r.f(9, "x"), Err(Error::Truncated("x")));
        assert_eq!(r.position(), 0);
    }

    #[test]
    fn su_is_twos_complement() {
        assert_eq!(BitReader::new(&[0b1111_1110], None).su(7, "x"), Ok(-1));
        assert_eq!(BitReader::new(&[0b1000_0000], None).su(7, "x"), Ok(-64));
        assert_eq!(BitReader::new(&[0b0111_1110], None).su(7, "x"), Ok(63));
    }

    #[test]
    fn ns_spends_fewer_bits_on_small_values() {
        // n = 5: 00, 01, 10, 110, 111 (section 4.10.7).
        let cases: [(u8, u32, usize); 5] = [
            (0b0000_0000, 0, 2),
            (0b0100_0000, 1, 2),
            (0b1000_0000, 2, 2),
            (0b1100_0000, 3, 3),
            (0b1110_0000, 4, 3),
        ];
        for (byte, value, bits) in cases {
            let data = [byte];
            let mut r = BitReader::new(&data, None);
            assert_eq!(r.ns(5, "x"), Ok(value));
            assert_eq!(r.position(), bits);
        }
        assert_eq!(BitReader::new(&[0xFF], None).ns(1, "x"), Ok(0));
    }

    #[test]
    fn le_is_little_endian() {
        assert_eq!(BitReader::new(&[0x34, 0x12], None).le(2, "x"), Ok(0x1234));
    }

    #[test]
    fn leb128_reads_seven_bits_per_byte_and_refuses_a_ninth() {
        let mut r = BitReader::new(&[0x88, 0x19], None);
        assert_eq!(r.leb128("x"), Ok((3208, 2)));
        let padded = [0x80, 0x80, 0x80, 0x00];
        assert_eq!(BitReader::new(&padded, None).leb128("x"), Ok((0, 4)));
        let long = [0x80; 9];
        assert!(matches!(
            BitReader::new(&long, None).leb128("x"),
            Err(Error::Invalid(_))
        ));
        let big = [0xFF, 0xFF, 0xFF, 0xFF, 0x10];
        assert!(matches!(
            BitReader::new(&big, None).leb128("x"),
            Err(Error::Invalid(_))
        ));
    }

    #[test]
    fn uvlc_counts_leading_zeros() {
        assert_eq!(BitReader::new(&[0b1000_0000], None).uvlc("x"), Ok(0));
        assert_eq!(BitReader::new(&[0b0110_0000], None).uvlc("x"), Ok(2));
        let mut zeros = [0u8; 5];
        zeros[4] = 0x80;
        assert_eq!(BitReader::new(&zeros, None).uvlc("x"), Ok(u32::MAX));
        assert_eq!(
            BitReader::new(&[0; 4], None).uvlc("x"),
            Err(Error::Truncated("x"))
        );
    }

    #[test]
    fn trailing_bits_fill_the_data() {
        let mut r = BitReader::new(&[0b1011_0000], None);
        r.seek(3);
        assert_eq!(r.trailing_bits(), Ok(()));
        let mut r = BitReader::new(&[0b1011_0001], None);
        r.seek(3);
        assert!(matches!(r.trailing_bits(), Err(Error::Invalid(_))));
        let mut r = BitReader::new(&[0b1010_0000], None);
        r.seek(3);
        assert!(matches!(r.trailing_bits(), Err(Error::Invalid(_))));
    }

    #[test]
    fn the_trace_records_name_position_width_and_bits() {
        let mut trace = Vec::new();
        {
            let mut r = BitReader::new(&[0b1100_1000], Some(&mut trace));
            r.f(2, "a").unwrap();
            r.su(3, ("b", 4)).unwrap();
        }
        assert_eq!(trace.len(), 2);
        assert_eq!(
            (
                trace[0].name,
                trace[0].position,
                trace[0].width,
                trace[0].value
            ),
            ("a", 0, 2, 3)
        );
        assert_eq!(
            (trace[1].index, trace[1].raw, trace[1].value),
            (Index::One(4), 0b001, 1)
        );
    }
}
