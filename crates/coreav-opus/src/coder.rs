//! What the range decoder and the range encoder have in common, so that one
//! traversal of a CELT frame serves both (`docs/design/opus-encoder.md`,
//! "One traversal, two coders"): each call takes the value to code and
//! returns the value coded, which the decoder reads and the encoder writes.

use crate::range::RangeDecoder;

/// A symbol of a context: its value and its place in the range, `low`
/// up to but not `high` of the context's total (RFC 6716 4.1).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Symbol {
    pub(crate) value: i32,
    pub(crate) low: u32,
    pub(crate) high: u32,
}

/// Either side of the range coder. Both count the same bits after the same
/// symbols (5.1.6), so that budget tests agree.
pub(crate) trait Coder {
    /// Whether the values given to the calls are the ones coded.
    const ENCODES: bool;

    /// A binary symbol whose "1" has probability `2**-logp` (4.1.3.2).
    fn code_bit(&mut self, value: bool, logp: u32) -> bool;

    /// A symbol of an inverse cumulative table with total `1 << ftb`
    /// (4.1.3.3).
    fn code_icdf(&mut self, value: usize, icdf: &[u8], ftb: u32) -> usize;

    /// An integer in `0..ft`, each value equally likely (4.1.5).
    fn code_uint(&mut self, value: u32, ft: u32) -> u32;

    /// `n` raw bits, at most 32 (4.1.4).
    fn code_bits(&mut self, value: u32, n: u32) -> u32;

    /// A symbol of a context with total `ft`: `find` gives the symbol at a
    /// position of the range, `place` the symbol of a value, or of the
    /// nearest one the context has.
    fn code_symbol(
        &mut self,
        value: i32,
        ft: u32,
        find: impl FnOnce(u32) -> Symbol,
        place: impl FnOnce(i32) -> Symbol,
    ) -> i32;

    /// The size of the frame in bits.
    fn storage_bits(&self) -> u32;

    /// Counts every bit of the frame as used.
    fn skip_to_end(&mut self);

    /// Whole bits used so far, an upper bound (4.1.6.1).
    fn tell(&self) -> u32;

    /// Bits used so far in eighths, an upper bound (4.1.6.2).
    fn tell_frac(&self) -> u32;
}

impl Coder for RangeDecoder<'_> {
    const ENCODES: bool = false;

    #[inline(always)]
    fn code_bit(&mut self, _: bool, logp: u32) -> bool {
        self.bit_logp(logp)
    }

    #[inline(always)]
    fn code_icdf(&mut self, _: usize, icdf: &[u8], ftb: u32) -> usize {
        self.icdf(icdf, ftb)
    }

    #[inline(always)]
    fn code_uint(&mut self, _: u32, ft: u32) -> u32 {
        self.uint(ft)
    }

    #[inline(always)]
    fn code_bits(&mut self, _: u32, n: u32) -> u32 {
        self.bits(n)
    }

    #[inline(always)]
    fn code_symbol(
        &mut self,
        _: i32,
        ft: u32,
        find: impl FnOnce(u32) -> Symbol,
        _: impl FnOnce(i32) -> Symbol,
    ) -> i32 {
        let symbol = find(self.decode(ft));
        self.update(symbol.low, symbol.high, ft);
        symbol.value
    }

    #[inline(always)]
    fn storage_bits(&self) -> u32 {
        Self::storage_bits(self)
    }

    #[inline(always)]
    fn skip_to_end(&mut self) {
        Self::skip_to_end(self);
    }

    #[inline(always)]
    fn tell(&self) -> u32 {
        Self::tell(self)
    }

    #[inline(always)]
    fn tell_frac(&self) -> u32 {
        Self::tell_frac(self)
    }
}
