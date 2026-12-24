//! The range encoder (RFC 6716 5.1) and the raw bits it packs from the end
//! of a frame.
//!
//! Written from the section's prose, with one correction: for a first symbol
//! (`low == 0`) 5.1.1 prints `rng - rng/ft * (fh - fl)`, while the decoder's
//! update of 4.1.2, which the encoder must mirror, is
//! `rng - rng/ft * (ft - fh)`.

use crate::coder::{Coder, Symbol};
use crate::range::{NORM, ilog, tell, tell_frac};

/// Why a frame could not be finished: its symbols take more bits than it has.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Overflow;

/// A range encoder of one frame.
#[derive(Clone, Debug)]
pub(crate) struct RangeEncoder {
    /// The size of the frame in bytes.
    size: usize,
    /// The low end of the range, with a carry above its 31 bits.
    val: u64,
    /// The size of the range.
    rng: u32,
    /// The last byte below 255, held back for a carry.
    held: Option<u32>,
    /// The bytes of 255 after it, which a carry turns into 0.
    carrying: usize,
    /// The range coder's bytes, and the raw bits' from the frame's end.
    front: Vec<u8>,
    back: Vec<u8>,
    /// Raw bits not yet in `back`, the first the least significant.
    window: u64,
    window_bits: u32,
    /// Whole bits used so far, the buffered ones included (5.1.6).
    total: u32,
    /// The bits counted as used that no symbol wrote.
    skipped: u32,
}

impl RangeEncoder {
    /// Starts a frame of `size` bytes (5.1).
    pub(crate) fn new(size: usize) -> Self {
        Self {
            size,
            val: 0,
            rng: 1 << 31,
            held: None,
            carrying: 0,
            front: Vec::with_capacity(size),
            back: Vec::with_capacity(size),
            window: 0,
            window_bits: 0,
            total: 33,
            skipped: 0,
        }
    }

    /// The size of the range, which the decoder ends the frame with too.
    pub(crate) fn range(&self) -> u32 {
        self.rng
    }

    /// Carry propagation (5.1.1.2) of eight bits and a carry above them.
    fn carry_out(&mut self, bits: u32) {
        if bits == 255 {
            self.carrying += 1;
            return;
        }
        let carry = bits >> 8;
        if let Some(held) = self.held {
            self.front.push((held + carry) as u8);
        }
        let run = if carry == 1 { 0 } else { 255 };
        self.front.extend(core::iter::repeat_n(run, self.carrying));
        self.carrying = 0;
        self.held = Some(bits & 255);
    }

    /// Renormalization (5.1.1.1).
    fn normalize(&mut self) {
        while self.rng <= NORM {
            self.total += 8;
            self.carry_out((self.val >> 23) as u32);
            self.val = (self.val << 8) & 0x7FFF_FFFF;
            self.rng <<= 8;
        }
    }

    /// Narrows the range to `low..high` of units of `unit`, of a context
    /// with total `ft` (5.1.1).
    fn narrow(&mut self, unit: u32, low: u32, high: u32, ft: u32) {
        debug_assert!(low < high && high <= ft, "{low}..{high} of {ft}");
        if low > 0 {
            self.val += u64::from(self.rng - unit * (ft - low));
            self.rng = unit * (high - low);
        } else {
            self.rng -= unit * (ft - high);
        }
        self.normalize();
    }

    /// A symbol `low..high` of a context with total `ft`, at most 65,535.
    pub(crate) fn encode(&mut self, low: u32, high: u32, ft: u32) {
        self.narrow(self.rng / ft, low, high, ft);
    }

    /// Finalizes the frame (5.1.5) into `out`, exactly the frame's size: the
    /// range coder's bytes from the front, the raw bits from the back, over
    /// the range coder's last byte where the frame is full.
    pub(crate) fn finish(mut self, out: &mut Vec<u8>) -> Result<(), Overflow> {
        if self.tell() - self.skipped > self.storage_bits() {
            return Err(Overflow);
        }
        if self.window_bits > 0 {
            self.back.push(self.window as u8);
        }
        let above = self.val + u64::from(self.rng);
        // The value in the range with the most trailing zeros whose trailing
        // bits can take any value, which leaves them to the raw bits.
        let mut end = (0..32u32)
            .rev()
            .find_map(|b| {
                let trailing = (1u64 << b) - 1;
                let end = (self.val + trailing) & !trailing;
                (end + trailing < above).then_some(end)
            })
            .unwrap_or(self.val);
        while end != 0 {
            self.carry_out((end >> 23) as u32);
            end = (end << 8) & 0x7FFF_FFFF;
        }
        if self.held.is_some_and(|held| held != 0) || self.carrying > 0 {
            self.carry_out(0);
        }
        let start = out.len();
        out.resize(start + self.size, 0);
        let frame = out.get_mut(start..).unwrap_or(&mut []);
        for (byte, &value) in frame.iter_mut().zip(&self.front) {
            *byte = value;
        }
        for (byte, &value) in frame.iter_mut().rev().zip(&self.back) {
            *byte |= value;
        }
        let past = self.front.get(self.size..).unwrap_or(&[]);
        if self.back.len() > self.size || past.iter().any(|&byte| byte != 0) {
            out.truncate(start);
            return Err(Overflow);
        }
        Ok(())
    }
}

impl Coder for RangeEncoder {
    const ENCODES: bool = true;

    fn code_bit(&mut self, value: bool, logp: u32) -> bool {
        let one = self.rng >> logp;
        if value {
            self.val += u64::from(self.rng - one);
            self.rng = one;
        } else {
            self.rng -= one;
        }
        self.normalize();
        value
    }

    fn code_icdf(&mut self, value: usize, icdf: &[u8], ftb: u32) -> usize {
        let value = value.min(icdf.len().saturating_sub(1));
        let ft = 1u32 << ftb;
        let at = |k: usize| icdf.get(k).map_or(0, |&v| u32::from(v));
        let low = value.checked_sub(1).map_or(0, |k| ft - at(k));
        self.narrow(self.rng >> ftb, low, ft - at(value), ft);
        value
    }

    fn code_uint(&mut self, value: u32, ft: u32) -> u32 {
        if ft < 2 {
            return 0;
        }
        let value = value.min(ft - 1);
        let shift = ilog(ft - 1).saturating_sub(8);
        let top = value >> shift;
        self.encode(top, top + 1, ((ft - 1) >> shift) + 1);
        self.code_bits(value, shift);
        value
    }

    fn code_bits(&mut self, value: u32, n: u32) -> u32 {
        let value = (u64::from(value) & ((1u64 << n) - 1)) as u32;
        self.total += n;
        self.window |= u64::from(value) << self.window_bits;
        self.window_bits += n;
        while self.window_bits >= 8 {
            self.back.push(self.window as u8);
            self.window >>= 8;
            self.window_bits -= 8;
        }
        value
    }

    fn code_symbol(
        &mut self,
        value: i32,
        ft: u32,
        _: impl FnOnce(u32) -> Symbol,
        place: impl FnOnce(i32) -> Symbol,
    ) -> i32 {
        let symbol = place(value);
        self.encode(symbol.low, symbol.high, ft);
        symbol.value
    }

    fn storage_bits(&self) -> u32 {
        8 * self.size as u32
    }

    fn skip_to_end(&mut self) {
        let left = self.storage_bits().saturating_sub(self.tell());
        self.total += left;
        self.skipped += left;
    }

    fn tell(&self) -> u32 {
        tell(self.total, self.rng)
    }

    fn tell_frac(&self) -> u32 {
        tell_frac(self.total, self.rng)
    }
}
