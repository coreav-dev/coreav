use crate::{Error, Result, bits::Bits};

#[cfg(any(test, feature = "test-support"))]
pub(crate) mod reference;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Initialization {
    I,
    P,
    B,
}

impl Initialization {
    pub(crate) fn select<T>(self, [intra, predictive, bipredictive]: [T; 3]) -> T {
        match self {
            Self::I => intra,
            Self::P => predictive,
            Self::B => bipredictive,
        }
    }

    pub(crate) fn for_slice(kind: u32, swap: bool) -> Result<Self> {
        match (kind, swap) {
            (2, false) => Ok(Self::I),
            (1, false) | (0, true) => Ok(Self::P),
            (0, false) | (1, true) => Ok(Self::B),
            _ => Err(Error::InvalidData("cabac_initialization")),
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Context {
    state: u8,
    mps: bool,
}

impl Context {
    /// The width of the less probable part of `range`, and the state index for [`Self::advance`].
    #[inline(always)]
    fn interval(self, range: u32) -> (u32, u8) {
        let state = (self.state & 63) << 2;
        let column = (range >> 6) as u8 & 3;
        let lps_range = LPS_RANGES
            .get(usize::from(state | column))
            .map_or(0, |&range| u32::from(range));
        (lps_range, state)
    }

    /// Applies the transition after a bin and returns the bin.
    #[inline(always)]
    fn advance(&mut self, state: u8, lps: bool) -> bool {
        let bin = self.mps ^ lps;
        let index = state | u8::from(self.mps) << 1 | u8::from(lps);
        if let Some(next) = TRANSITIONS.get(usize::from(index)) {
            *self = *next;
        }
        bin
    }

    pub(crate) fn new(init_value: u8, slice_qp_y: i32) -> Self {
        let slope = i32::from(init_value >> 4) * 5 - 45;
        let offset = i32::from(init_value & 15) * 8 - 16;
        let pre = (((slope * slice_qp_y.clamp(0, 51)) >> 4) + offset).clamp(1, 126);
        let mps = pre >= 64;
        Self {
            state: if mps { pre - 64 } else { 63 - pre } as u8,
            mps,
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Phase {
    Active,
    Terminated,
    Failed,
}

pub(crate) struct Cabac<'a, 'b> {
    data: &'a [u8],
    next: usize,
    value: u64,
    lookahead: u32,
    range: u16,
    phase: Phase,
    remaining_bin_budget: &'b mut u64,
}

impl<'a, 'b> Cabac<'a, 'b> {
    /// Compares every observable field with the serial engine. A failed engine decodes nothing
    /// more, so its interval is not observable.
    #[cfg(any(test, feature = "test-support"))]
    pub(crate) fn agrees(&self, serial: &reference::Cabac<'_, '_>) -> bool {
        let (position, range, offset, last_bit, phase, budget) = serial.snapshot();
        self.position() == position
            && self.phase as u8 == phase
            && *self.remaining_bin_budget == budget
            && (self.phase == Phase::Failed
                || (self.range, self.offset(), self.last_bit()) == (range, offset, last_bit))
    }

    pub(crate) fn max_bins(bytes: usize) -> u64 {
        (bytes as u64)
            .saturating_mul(8)
            .saturating_add(1)
            .saturating_mul(128)
    }

    pub(crate) fn new(bytes: &'a [u8], remaining_bin_budget: &'b mut u64) -> Result<Self> {
        let mut decoder = Self {
            data: bytes,
            next: 0,
            value: 0,
            lookahead: 0,
            range: 510,
            phase: Phase::Active,
            remaining_bin_budget,
        };
        decoder.initialize()?;
        Ok(decoder)
    }

    pub(crate) fn position(&self) -> usize {
        self.next * 8 - self.lookahead as usize
    }

    #[cfg(any(test, feature = "test-support"))]
    fn offset(&self) -> u16 {
        (self.value >> self.lookahead) as u16
    }

    #[cfg(test)]
    fn set_offset(&mut self, offset: u16) {
        let lookahead = self.value & ((1 << self.lookahead) - 1);
        self.value = u64::from(offset) << self.lookahead | lookahead;
    }

    fn last_bit(&self) -> bool {
        let last = self.position().wrapping_sub(1);
        self.data
            .get(last / 8)
            .is_some_and(|byte| (byte >> (7 - last % 8)) & 1 != 0)
    }

    pub(crate) fn raw_bits(&mut self, width: u32) -> Result<u32> {
        if self.phase != Phase::Terminated || width > 32 {
            self.phase = Phase::Failed;
            return Err(Error::InvalidData("cabac_raw_state"));
        }
        let mut input = Bits::at(self.data, self.position());
        let result = input.u(width);
        self.seek(input.position());
        if result.is_err() {
            self.phase = Phase::Failed;
        }
        result
    }

    pub(crate) fn restart(&mut self) -> Result<()> {
        if self.phase != Phase::Terminated || self.position() % 8 != 0 {
            self.phase = Phase::Failed;
            return Err(Error::InvalidData("cabac_restart_state"));
        }
        self.seek(self.position());
        self.range = 510;
        let result = self.initialize();
        self.phase = if result.is_ok() {
            Phase::Active
        } else {
            Phase::Failed
        };
        result
    }

    fn seek(&mut self, position: usize) {
        self.next = position.div_ceil(8);
        self.lookahead = (self.next * 8 - position) as u32;
        self.value = self
            .next
            .checked_sub(1)
            .and_then(|last| self.data.get(last))
            .map_or(0, |&byte| u64::from(byte) & ((1 << self.lookahead) - 1));
    }

    fn initialize(&mut self) -> Result<()> {
        self.refill();
        let Some(lookahead) = self.lookahead.checked_sub(9) else {
            return self.truncated();
        };
        self.lookahead = lookahead;
        if self.value >> self.lookahead >= 510 {
            return Err(Error::InvalidData("cabac_initial_offset"));
        }
        Ok(())
    }

    /// Appends whole input bytes while the offset and its lookahead fit in 63 bits. Callers hold
    /// fewer than [`BYPASS_WINDOW`] lookahead bits.
    #[inline(never)]
    fn refill(&mut self) {
        let count = ((54 - self.lookahead) / 8) as usize;
        let rest = self.data.get(self.next..).unwrap_or(&[]);
        if let Some(word) = rest.first_chunk::<8>() {
            self.value =
                (self.value << (8 * count)) | (u64::from_be_bytes(*word) >> (64 - 8 * count));
            self.next += count;
            self.lookahead += 8 * count as u32;
            return;
        }
        for &byte in rest.iter().take(count) {
            self.value = (self.value << 8) | u64::from(byte);
            self.next += 1;
            self.lookahead += 8;
        }
    }

    pub(crate) fn decision(&mut self, context: &mut Context) -> Result<bool> {
        self.decide(context)
    }

    #[inline(always)]
    pub(crate) fn decide(&mut self, context: &mut Context) -> Result<bool> {
        self.start_bin()?;
        let (lps_range, state) = context.interval(u32::from(self.range));
        let mps_range = u32::from(self.range) - lps_range;
        let threshold = u64::from(mps_range) << self.lookahead;
        let lps = self.value >= threshold;
        let mask = u64::from(lps).wrapping_neg();
        self.value -= threshold & mask;
        self.renormalize(mps_range ^ ((mps_range ^ lps_range) & mask as u32))?;
        Ok(context.advance(state, lps))
    }

    /// Decodes one flag per position from `positions - 1` down to 1, first flag highest, with
    /// the context at `base` plus that position's increment.
    ///
    /// The interval stays in local variables between refills, and the bin budget is charged
    /// once; a failure refunds the bins that were not started.
    #[inline(never)]
    pub(crate) fn decision_run(
        &mut self,
        contexts: &mut [Context],
        base: usize,
        increments: &[u8; 16],
        positions: usize,
    ) -> Result<u16> {
        let count = positions.clamp(1, 16) - 1;
        let contexts = contexts.get_mut(base..).unwrap_or(&mut []);
        let budget = self.remaining_bin_budget.checked_sub(count as u64);
        let (Phase::Active, Some(budget)) = (self.phase, budget) else {
            let mut flags = 0;
            for &increment in increments.iter().take(count + 1).skip(1).rev() {
                let context = contexts
                    .get_mut(usize::from(increment))
                    .ok_or(Error::InvalidData("residual_context"))?;
                flags = flags << 1 | u16::from(self.decide(context)?);
            }
            return Ok(flags);
        };
        *self.remaining_bin_budget = budget;
        let mut flags = 0u32;
        let mut value = self.value;
        let mut lookahead = self.lookahead;
        let mut range = u32::from(self.range);
        for (left, &increment) in increments.iter().take(count + 1).enumerate().skip(1).rev() {
            let Some(context) = contexts.get_mut(usize::from(increment)) else {
                *self.remaining_bin_budget += left as u64;
                self.phase = Phase::Failed;
                return Err(Error::InvalidData("residual_context"));
            };
            let (lps_range, state) = context.interval(range);
            range -= lps_range;
            let threshold = u64::from(range) << lookahead;
            let lps = value >= threshold;
            if lps {
                value -= threshold;
                range = lps_range;
            }
            let shift = range.leading_zeros().saturating_sub(23);
            if shift > lookahead {
                (self.value, self.lookahead) = (value, lookahead);
                self.refill();
                (value, lookahead) = (self.value, self.lookahead);
                if shift > lookahead {
                    *self.remaining_bin_budget += left as u64 - 1;
                    return self.truncated();
                }
            }
            lookahead -= shift;
            range <<= shift;
            flags = flags << 1 | u32::from(context.advance(state, lps));
        }
        self.value = value;
        self.lookahead = lookahead;
        self.range = range as u16;
        Ok(flags as u16)
    }

    /// Decodes `count` greater-than-one flags, first flag lowest, and returns them with the
    /// greater1Ctx that follows them (9.3.4.2.6).
    ///
    /// The interval and the bin budget are handled as in [`Self::decision_run`].
    #[inline(never)]
    pub(crate) fn greater_run(
        &mut self,
        contexts: &mut [Context; 4],
        count: u32,
    ) -> Result<(u32, u8)> {
        let mut flags = 0u32;
        let mut next = 1u8;
        let budget = self.remaining_bin_budget.checked_sub(u64::from(count));
        let (Phase::Active, Some(budget)) = (self.phase, budget) else {
            for ordinal in 0..count {
                let [zero, one, two, three] = &mut *contexts;
                let context = match next {
                    0 => zero,
                    1 => one,
                    2 => two,
                    _ => three,
                };
                let flag = self.decide(context)?;
                next = advance_greater_context(next, flag);
                flags |= u32::from(flag) << ordinal;
            }
            return Ok((flags, next));
        };
        *self.remaining_bin_budget = budget;
        let mut value = self.value;
        let mut lookahead = self.lookahead;
        let mut range = u32::from(self.range);
        for ordinal in 0..count {
            let Some(context) = contexts.get_mut(usize::from(next & 3)) else {
                break;
            };
            let (lps_range, state) = context.interval(range);
            range -= lps_range;
            let threshold = u64::from(range) << lookahead;
            let lps = value >= threshold;
            if lps {
                value -= threshold;
                range = lps_range;
            }
            let shift = range.leading_zeros().saturating_sub(23);
            if shift > lookahead {
                (self.value, self.lookahead) = (value, lookahead);
                self.refill();
                (value, lookahead) = (self.value, self.lookahead);
                if shift > lookahead {
                    *self.remaining_bin_budget += u64::from(count - ordinal) - 1;
                    return self.truncated();
                }
            }
            lookahead -= shift;
            range <<= shift;
            let flag = context.advance(state, lps);
            next = advance_greater_context(next, flag);
            flags |= u32::from(flag) << ordinal;
        }
        self.value = value;
        self.lookahead = lookahead;
        self.range = range as u16;
        Ok((flags, next))
    }

    #[inline(always)]
    pub(crate) fn bypass(&mut self) -> Result<bool> {
        self.start_bin()?;
        if self.lookahead == 0 {
            self.refill();
            if self.lookahead == 0 {
                return self.truncated();
            }
        }
        self.lookahead -= 1;
        let threshold = u64::from(self.range) << self.lookahead;
        let bin = self.value >= threshold;
        self.value -= threshold & u64::from(bin).wrapping_neg();
        Ok(bin)
    }

    /// Returns the next [`BYPASS_WINDOW`] bypass bins without consuming them, first bin highest,
    /// or `None` when the engine has ended or fewer bits remain.
    ///
    /// Each bypass bin of 9.3.4.3.4 is one step of a long division, so the bins are the
    /// quotient of the offset extended by as many bits and the range.
    #[inline(always)]
    pub(crate) fn bypass_window(&mut self) -> Option<u32> {
        if self.lookahead < BYPASS_WINDOW {
            self.refill();
        }
        let rest = self.lookahead.checked_sub(BYPASS_WINDOW)?;
        if self.phase != Phase::Active {
            return None;
        }
        Some((self.value >> rest) as u32 / u32::from(self.range).max(1))
    }

    /// Consumes the first `count` bins of a `window` from [`Self::bypass_window`], or nothing
    /// when the bin budget does not cover them.
    #[inline(always)]
    pub(crate) fn consume_bypass(&mut self, window: u32, count: u32) -> bool {
        let budget = self.remaining_bin_budget.checked_sub(u64::from(count));
        let (Some(budget), Some(lookahead), Some(unused)) = (
            budget,
            self.lookahead.checked_sub(count),
            BYPASS_WINDOW.checked_sub(count),
        ) else {
            return false;
        };
        *self.remaining_bin_budget = budget;
        self.lookahead = lookahead;
        self.value -= u64::from((window >> unused) * u32::from(self.range)) << lookahead;
        true
    }

    pub(crate) fn terminate(&mut self) -> Result<bool> {
        self.start_bin()?;
        self.range -= 2;
        if self.value >= u64::from(self.range) << self.lookahead {
            if !self.last_bit() {
                self.phase = Phase::Failed;
                return Err(Error::InvalidData("cabac_termination_bit"));
            }
            self.phase = Phase::Terminated;
            return Ok(true);
        }
        self.renormalize(u32::from(self.range))?;
        Ok(false)
    }

    #[inline(always)]
    fn start_bin(&mut self) -> Result<()> {
        if self.phase != Phase::Active || *self.remaining_bin_budget == 0 {
            return self.refuse();
        }
        *self.remaining_bin_budget -= 1;
        Ok(())
    }

    #[cold]
    #[inline(never)]
    fn refuse(&mut self) -> Result<()> {
        let error = if self.phase == Phase::Active {
            Error::Limit("cabac_bin_budget")
        } else {
            Error::InvalidData("cabac_ended")
        };
        self.phase = Phase::Failed;
        Err(error)
    }

    #[cold]
    #[inline(never)]
    fn truncated<T>(&mut self) -> Result<T> {
        self.phase = Phase::Failed;
        self.lookahead = 0;
        Err(Error::InvalidData("cabac_truncated"))
    }

    #[inline(always)]
    fn renormalize(&mut self, range: u32) -> Result<()> {
        let shift = range.leading_zeros().saturating_sub(23);
        if shift > self.lookahead {
            self.refill();
            if shift > self.lookahead {
                return self.truncated();
            }
        }
        self.lookahead -= shift;
        self.range = (range << shift) as u16;
        Ok(())
    }
}

/// The greater1Ctx of 9.3.4.2.6 after a flag decoded with `context`.
#[inline(always)]
pub(crate) fn advance_greater_context(context: u8, flag: bool) -> u8 {
    if context == 0 || flag {
        0
    } else {
        (context + 1).min(3)
    }
}

pub(crate) const BYPASS_WINDOW: u32 = 16;

const RANGE_TAB_LPS: [[u8; 4]; 64] = [
    [128, 176, 208, 240],
    [128, 167, 197, 227],
    [128, 158, 187, 216],
    [123, 150, 178, 205],
    [116, 142, 169, 195],
    [111, 135, 160, 185],
    [105, 128, 152, 175],
    [100, 122, 144, 166],
    [95, 116, 137, 158],
    [90, 110, 130, 150],
    [85, 104, 123, 142],
    [81, 99, 117, 135],
    [77, 94, 111, 128],
    [73, 89, 105, 122],
    [69, 85, 100, 116],
    [66, 80, 95, 110],
    [62, 76, 90, 104],
    [59, 72, 86, 99],
    [56, 69, 81, 94],
    [53, 65, 77, 89],
    [51, 62, 73, 85],
    [48, 59, 69, 80],
    [46, 56, 66, 76],
    [43, 53, 63, 72],
    [41, 50, 59, 69],
    [39, 48, 56, 65],
    [37, 45, 54, 62],
    [35, 43, 51, 59],
    [33, 41, 48, 56],
    [32, 39, 46, 53],
    [30, 37, 43, 50],
    [29, 35, 41, 48],
    [27, 33, 39, 45],
    [26, 31, 37, 43],
    [24, 30, 35, 41],
    [23, 28, 33, 39],
    [22, 27, 32, 37],
    [21, 26, 30, 35],
    [20, 24, 29, 33],
    [19, 23, 27, 31],
    [18, 22, 26, 30],
    [17, 21, 25, 28],
    [16, 20, 23, 27],
    [15, 19, 22, 25],
    [14, 18, 21, 24],
    [14, 17, 20, 23],
    [13, 16, 19, 22],
    [12, 15, 18, 21],
    [12, 14, 17, 20],
    [11, 14, 16, 19],
    [11, 13, 15, 18],
    [10, 12, 15, 17],
    [10, 12, 14, 16],
    [9, 11, 13, 15],
    [9, 11, 12, 14],
    [8, 10, 12, 14],
    [8, 9, 11, 13],
    [7, 9, 11, 12],
    [7, 9, 10, 12],
    [7, 8, 10, 11],
    [6, 8, 9, 11],
    [6, 7, 9, 10],
    [6, 7, 8, 9],
    [2, 2, 2, 2],
];

const TRANS_IDX_LPS: [u8; 64] = [
    0, 0, 1, 2, 2, 4, 4, 5, 6, 7, 8, 9, 9, 11, 11, 12, 13, 13, 15, 15, 16, 16, 18, 18, 19, 19, 21,
    21, 22, 22, 23, 24, 24, 25, 26, 26, 27, 27, 28, 29, 29, 30, 30, 30, 31, 32, 32, 33, 33, 33, 34,
    34, 35, 35, 35, 36, 36, 36, 37, 37, 37, 38, 38, 63,
];

const TRANS_IDX_MPS: [u8; 64] = [
    1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15, 16, 17, 18, 19, 20, 21, 22, 23, 24, 25, 26,
    27, 28, 29, 30, 31, 32, 33, 34, 35, 36, 37, 38, 39, 40, 41, 42, 43, 44, 45, 46, 47, 48, 49, 50,
    51, 52, 53, 54, 55, 56, 57, 58, 59, 60, 61, 62, 62, 63,
];

static LPS_RANGES: [u8; 256] = lps_ranges();

/// Indexed by `state << 2 | mps << 1 | lps`.
static TRANSITIONS: [Context; 256] = transitions();

#[allow(clippy::indexing_slicing)]
const fn lps_ranges() -> [u8; 256] {
    let mut out = [0; 256];
    let mut index = 0;
    while index < out.len() {
        out[index] = RANGE_TAB_LPS[index / 4][index % 4];
        index += 1;
    }
    out
}

#[allow(clippy::indexing_slicing)]
const fn transitions() -> [Context; 256] {
    let mut out = [Context {
        state: 0,
        mps: false,
    }; 256];
    let mut index = 0;
    while index < out.len() {
        let (state, mps, lps) = (index / 4, index & 2 != 0, index & 1 != 0);
        out[index] = Context {
            state: if lps {
                TRANS_IDX_LPS[state]
            } else {
                TRANS_IDX_MPS[state]
            },
            mps: mps ^ (lps && state == 0),
        };
        index += 1;
    }
    out
}

#[cfg(test)]
mod tests {
    use super::{Cabac, Context, Initialization};
    use crate::Error;

    #[test]
    fn substream_bound_covers_the_longest_mps_runs_and_truncated_reads() {
        assert!(
            super::RANGE_TAB_LPS
                .iter()
                .flatten()
                .all(|range| *range >= 2)
        );
        for length in 2..=64 {
            let bytes = vec![0; length];
            let allowance = Cabac::max_bins(length);
            let mut remaining = allowance;
            let mut decoder = Cabac::new(&bytes, &mut remaining).unwrap();
            let mut context = Context {
                state: 63,
                mps: false,
            };
            loop {
                match decoder.decision(&mut context) {
                    Ok(_) => {}
                    Err(error) => {
                        assert_eq!(error, Error::InvalidData("cabac_truncated"));
                        break;
                    }
                }
            }
            assert!(remaining > 0);
        }
    }

    #[test]
    fn every_operation_matches_the_serial_engine_through_errors_and_restarts() {
        let mut seed = 0x2545_f491_4f6c_dd1du64;
        let mut next = || {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            seed
        };
        for round in 0..10_000u64 {
            let bytes: Vec<u8> = (0..next() % 80)
                .map(|_| if round % 3 == 0 { 0xfe } else { next() as u8 })
                .collect();
            let budget = if round % 5 == 0 { next() % 200 } else { 4000 };
            let (mut fast_budget, mut serial_budget) = (budget, budget);
            let (mut fast, mut serial) = match (
                Cabac::new(&bytes, &mut fast_budget),
                super::reference::Cabac::new(&bytes, &mut serial_budget),
            ) {
                (Ok(fast), Ok(serial)) => (fast, serial),
                (fast, serial) => {
                    assert_eq!(fast.err(), serial.err());
                    continue;
                }
            };
            let mut contexts = [Context::new(next() as u8, (next() % 52) as i32); 2];
            loop {
                let [a, b] = &mut contexts;
                let choice = next() % 64;
                let (x, y) = match choice {
                    0 => (
                        fast.terminate().map(u32::from),
                        serial.terminate().map(u32::from),
                    ),
                    1..=20 => {
                        let count = (choice % 16) as u32 + 1;
                        let window = fast.bypass_window();
                        match window {
                            Some(window) if fast.consume_bypass(window, count) => (
                                Ok(window >> (super::BYPASS_WINDOW - count)),
                                (0..count).try_fold(0, |bins, _| {
                                    Ok(bins << 1 | u32::from(serial.bypass()?))
                                }),
                            ),
                            _ => (fast.bypass().map(u32::from), serial.bypass().map(u32::from)),
                        }
                    }
                    21..=30 => (fast.bypass().map(u32::from), serial.bypass().map(u32::from)),
                    _ => (
                        fast.decision(a).map(u32::from),
                        serial.decision(b).map(u32::from),
                    ),
                };
                assert_eq!(x, y);
                assert_eq!(a, b);
                assert!(fast.agrees(&serial));
                if x.is_err() {
                    assert_eq!(fast.bypass(), serial.bypass());
                    break;
                }
                if choice == 0 && x == Ok(1) {
                    let width = (next() % 33) as u32;
                    assert_eq!(fast.raw_bits(width), serial.raw_bits(width));
                    let padding = (8 - fast.position() as u32 % 8) % 8;
                    assert_eq!(fast.raw_bits(padding), serial.raw_bits(padding));
                    assert_eq!(fast.position(), serial.position());
                    let restarted = fast.restart();
                    assert_eq!(restarted, serial.restart());
                    if restarted.is_err() {
                        break;
                    }
                    assert!(fast.agrees(&serial));
                }
            }
        }
    }

    #[test]
    fn slice_initialization_and_swap_follow_equation_9_7() {
        for (kind, swap, expected) in [
            (2, false, Initialization::I),
            (1, false, Initialization::P),
            (1, true, Initialization::B),
            (0, false, Initialization::B),
            (0, true, Initialization::P),
        ] {
            assert_eq!(Initialization::for_slice(kind, swap), Ok(expected));
        }
        for (kind, swap) in [(2, true), (3, false), (u32::MAX, true)] {
            assert_eq!(
                Initialization::for_slice(kind, swap),
                Err(Error::InvalidData("cabac_initialization"))
            );
        }
        assert_eq!(Initialization::I.select([0, 1, 2]), 0);
        assert_eq!(Initialization::P.select([0, 1, 2]), 1);
        assert_eq!(Initialization::B.select([0, 1, 2]), 2);
    }

    #[test]
    fn raw_pcm_samples_and_restart_keep_the_same_picture_budget() -> crate::Result<()> {
        let mut budget = 2;
        let mut decoder = Cabac::new(&[0xfe, 0x80, 0xab, 0xfe, 0x80], &mut budget)?;
        assert!(decoder.terminate()?);
        assert_eq!(decoder.raw_bits(7)?, 0);
        assert_eq!(decoder.raw_bits(8)?, 0xab);
        decoder.restart()?;
        assert_eq!(decoder.position(), 33);
        assert!(decoder.terminate()?);
        assert_eq!(budget, 0);
        Ok(())
    }

    #[test]
    fn raw_and_restart_cannot_reopen_a_failed_engine() -> crate::Result<()> {
        let mut budget = 10;
        let mut decoder = Cabac::new(&[0xfe, 0x80], &mut budget)?;
        assert!(decoder.raw_bits(1).is_err());
        assert!(decoder.restart().is_err());
        assert!(decoder.terminate().is_err());
        let mut decoder = Cabac::new(&[0xfe, 0x80], &mut budget)?;
        assert!(decoder.terminate()?);
        assert!(decoder.restart().is_err());
        assert!(decoder.raw_bits(7).is_err());
        let mut decoder = Cabac::new(&[0xfe, 0x80], &mut budget)?;
        assert!(decoder.terminate()?);
        assert_eq!(decoder.raw_bits(7)?, 0);
        assert!(decoder.restart().is_err());
        assert!(decoder.raw_bits(0).is_err());
        Ok(())
    }

    const LPS_COLUMNS: [[u16; 64]; 4] = [
        [
            128, 128, 128, 123, 116, 111, 105, 100, 95, 90, 85, 81, 77, 73, 69, 66, 62, 59, 56, 53,
            51, 48, 46, 43, 41, 39, 37, 35, 33, 32, 30, 29, 27, 26, 24, 23, 22, 21, 20, 19, 18, 17,
            16, 15, 14, 14, 13, 12, 12, 11, 11, 10, 10, 9, 9, 8, 8, 7, 7, 7, 6, 6, 6, 2,
        ],
        [
            176, 167, 158, 150, 142, 135, 128, 122, 116, 110, 104, 99, 94, 89, 85, 80, 76, 72, 69,
            65, 62, 59, 56, 53, 50, 48, 45, 43, 41, 39, 37, 35, 33, 31, 30, 28, 27, 26, 24, 23, 22,
            21, 20, 19, 18, 17, 16, 15, 14, 14, 13, 12, 12, 11, 11, 10, 9, 9, 9, 8, 8, 7, 7, 2,
        ],
        [
            208, 197, 187, 178, 169, 160, 152, 144, 137, 130, 123, 117, 111, 105, 100, 95, 90, 86,
            81, 77, 73, 69, 66, 63, 59, 56, 54, 51, 48, 46, 43, 41, 39, 37, 35, 33, 32, 30, 29, 27,
            26, 25, 23, 22, 21, 20, 19, 18, 17, 16, 15, 15, 14, 13, 12, 12, 11, 11, 10, 10, 9, 9,
            8, 2,
        ],
        [
            240, 227, 216, 205, 195, 185, 175, 166, 158, 150, 142, 135, 128, 122, 116, 110, 104,
            99, 94, 89, 85, 80, 76, 72, 69, 65, 62, 59, 56, 53, 50, 48, 45, 43, 41, 39, 37, 35, 33,
            31, 30, 28, 27, 25, 24, 23, 22, 21, 20, 19, 18, 17, 16, 15, 14, 14, 13, 12, 12, 11, 11,
            10, 9, 2,
        ],
    ];

    const LPS_NEXT: [u8; 64] = [
        0, 0, 1, 2, 2, 4, 4, 5, 6, 7, 8, 9, 9, 11, 11, 12, 13, 13, 15, 15, 16, 16, 18, 18, 19, 19,
        21, 21, 22, 22, 23, 24, 24, 25, 26, 26, 27, 27, 28, 29, 29, 30, 30, 30, 31, 32, 32, 33, 33,
        33, 34, 34, 35, 35, 35, 36, 36, 36, 37, 37, 37, 38, 38, 63,
    ];

    #[test]
    fn initialization_clips_qp_and_pre_context_state_at_both_extremes() {
        assert_eq!(
            Context::new(0, i32::MIN),
            Context {
                state: 62,
                mps: false
            }
        );
        assert_eq!(
            Context::new(255, i32::MAX),
            Context {
                state: 62,
                mps: true
            }
        );
        assert_eq!(
            Context::new(154, 26),
            Context {
                state: 0,
                mps: true
            }
        );
        assert_eq!(
            Context::new(139, 26),
            Context {
                state: 0,
                mps: false
            }
        );
        assert_eq!(
            Context::new(184, 26),
            Context {
                state: 0,
                mps: true
            }
        );
        assert_eq!(
            Context::new(63, 51),
            Context {
                state: 55,
                mps: false
            }
        );
    }

    #[test]
    fn every_init_value_matches_equations_9_4_through_9_6() {
        for init in 0..=255u8 {
            for qp in -12..=63i32 {
                let m = i64::from(init / 16) * 5 - 45;
                let n = i64::from(init % 16) * 8 - 16;
                let pre = ((m * i64::from(qp.clamp(0, 51))).div_euclid(16) + n).clamp(1, 126);
                let ctx = Context::new(init, qp);
                assert_eq!(ctx.mps, pre > 63);
                assert_eq!(
                    i64::from(ctx.state),
                    if pre > 63 { pre - 64 } else { 63 - pre }
                );
            }
        }
    }

    #[test]
    fn every_state_column_and_interval_boundary_matches_tables_9_52_and_9_53() {
        for state in 0..64u8 {
            for range in [256, 319, 320, 383, 384, 447, 448, 510u16] {
                let column = usize::from((range - 256) / 64);
                let lps_range = LPS_COLUMNS[column][usize::from(state)];
                let threshold = range - lps_range;
                for offset in [0, threshold - 1, threshold, range - 1] {
                    for mps in [false, true] {
                        let lps = offset >= threshold;
                        let reduced_range = if lps { lps_range } else { threshold };
                        let reduced_offset = if lps { offset - threshold } else { offset };
                        let shift = reduced_range.leading_zeros().saturating_sub(7);
                        let mut budget = 1;
                        let mut engine = Cabac::new(&[0, 0, 0], &mut budget).unwrap();
                        engine.range = range;
                        engine.set_offset(offset);
                        let mut ctx = Context { state, mps };
                        assert_eq!(engine.decision(&mut ctx).unwrap(), mps ^ lps);
                        assert_eq!(engine.range, reduced_range << shift);
                        assert_eq!(engine.offset(), reduced_offset << shift);
                        assert_eq!(engine.position(), 9 + shift as usize);
                        assert_eq!(ctx.mps, mps ^ (lps && state == 0));
                        assert_eq!(
                            ctx.state,
                            if lps {
                                LPS_NEXT[usize::from(state)]
                            } else if state == 63 {
                                63
                            } else {
                                (state + 1).min(62)
                            }
                        );
                        assert_eq!(*engine.remaining_bin_budget, 0);
                    }
                }
            }
        }
    }

    #[test]
    fn arithmetic_sequence_consumes_only_normatively_requested_bits() {
        let mut budget = 4;
        let mut engine = Cabac::new(&[0x87, 0xa0], &mut budget).unwrap();
        let mut ctx = Context {
            state: 0,
            mps: false,
        };
        assert_eq!(
            (engine.range, engine.offset(), engine.position()),
            (510, 271, 9)
        );
        assert_eq!(engine.decision(&mut ctx), Ok(true));
        assert_eq!(
            (engine.range, engine.offset(), engine.position()),
            (480, 2, 10)
        );
        assert_eq!(
            ctx,
            Context {
                state: 0,
                mps: true
            }
        );
        assert_eq!(engine.bypass(), Ok(false));
        assert_eq!(
            (engine.range, engine.offset(), engine.position()),
            (480, 5, 11)
        );
        assert_eq!(engine.decision(&mut ctx), Ok(true));
        assert_eq!(
            (engine.range, engine.offset(), engine.position()),
            (480, 10, 12)
        );
        assert_eq!(
            ctx,
            Context {
                state: 1,
                mps: true
            }
        );
        assert_eq!(engine.terminate(), Ok(false));
        assert_eq!(
            (engine.range, engine.offset(), engine.position()),
            (478, 10, 12)
        );
        assert_eq!(*engine.remaining_bin_budget, 0);
    }

    #[test]
    fn initial_offset_510_and_511_are_forbidden() {
        for bytes in [[255, 0], [255, 128]] {
            let mut budget = 1;
            assert!(matches!(
                Cabac::new(&bytes, &mut budget),
                Err(Error::InvalidData("cabac_initial_offset"))
            ));
            assert_eq!(budget, 1);
        }
        let mut budget = 0;
        let engine = Cabac::new(&[254, 128], &mut budget).unwrap();
        assert_eq!(engine.offset(), 509);
        assert_eq!(engine.position(), 9);
    }

    #[test]
    fn initialization_never_pads_a_short_input() {
        for bytes in [&[][..], &[0][..]] {
            let mut budget = 1;
            assert!(matches!(
                Cabac::new(bytes, &mut budget),
                Err(Error::InvalidData("cabac_truncated"))
            ));
            assert_eq!(budget, 1);
        }
    }

    #[test]
    fn bypass_subdivision_uses_the_exact_range_threshold() {
        for (bytes, bin, offset) in [
            ([0, 0], false, 0),
            ([127, 64], false, 509),
            ([127, 128], true, 0),
            ([254, 192], true, 509),
        ] {
            let mut budget = 1;
            let mut engine = Cabac::new(&bytes, &mut budget).unwrap();
            assert_eq!(engine.bypass(), Ok(bin));
            assert_eq!(engine.range, 510);
            assert_eq!(engine.offset(), offset);
            assert_eq!(engine.position(), 10);
        }
    }

    #[test]
    fn bypass_exhausts_exactly_at_the_supplied_bit_boundary() {
        let mut budget = 8;
        let mut engine = Cabac::new(&[0, 0], &mut budget).unwrap();
        for pos in 10..=16 {
            assert_eq!(engine.bypass(), Ok(false));
            assert_eq!(engine.position(), pos);
        }
        assert_eq!(engine.bypass(), Err(Error::InvalidData("cabac_truncated")));
        assert_eq!(engine.position(), 16);
        assert_eq!(*engine.remaining_bin_budget, 0);
        assert_eq!(engine.terminate(), Err(Error::InvalidData("cabac_ended")));
    }

    #[test]
    fn seven_bit_renormalization_reads_the_last_real_bit_without_padding() {
        let mut budget = 2;
        let mut engine = Cabac::new(&[254, 128], &mut budget).unwrap();
        let mut ctx = Context {
            state: 63,
            mps: false,
        };
        assert_eq!(engine.decision(&mut ctx), Ok(true));
        assert_eq!(
            (engine.range, engine.offset(), engine.position()),
            (256, 128, 16)
        );
        assert_eq!(
            ctx,
            Context {
                state: 63,
                mps: false
            }
        );
        assert_eq!(
            engine.decision(&mut ctx),
            Err(Error::InvalidData("cabac_truncated"))
        );
        assert_eq!(engine.position(), 16);
        assert_eq!(
            ctx,
            Context {
                state: 63,
                mps: false
            }
        );
    }

    #[test]
    fn truncated_renormalization_does_not_publish_a_context_transition() {
        let mut budget = 1;
        let mut engine = Cabac::new(&[0, 0], &mut budget).unwrap();
        engine.seek(16);
        engine.set_offset(270);
        let mut ctx = Context {
            state: 0,
            mps: false,
        };
        assert_eq!(
            engine.decision(&mut ctx),
            Err(Error::InvalidData("cabac_truncated"))
        );
        assert_eq!(
            ctx,
            Context {
                state: 0,
                mps: false
            }
        );
        assert_eq!(
            engine.decision(&mut ctx),
            Err(Error::InvalidData("cabac_ended"))
        );
        assert_eq!(engine.position(), 16);
    }

    #[test]
    fn termination_one_stops_without_renormalizing_or_reading_another_bit() {
        let mut budget = 3;
        let mut engine = Cabac::new(&[254, 128], &mut budget).unwrap();
        assert_eq!(engine.terminate(), Ok(true));
        assert_eq!(
            (engine.range, engine.offset(), engine.position()),
            (508, 509, 9)
        );
        assert_eq!(*engine.remaining_bin_budget, 2);
        let mut ctx = Context::new(154, 26);
        assert_eq!(
            engine.decision(&mut ctx),
            Err(Error::InvalidData("cabac_ended"))
        );
        assert_eq!(engine.bypass(), Err(Error::InvalidData("cabac_ended")));
        assert_eq!(engine.terminate(), Err(Error::InvalidData("cabac_ended")));
        assert_eq!(*engine.remaining_bin_budget, 2);
    }

    #[test]
    fn termination_requires_the_last_inserted_bit_to_be_one() {
        let mut budget = 1;
        let mut engine = Cabac::new(&[254, 0], &mut budget).unwrap();
        assert_eq!(
            engine.terminate(),
            Err(Error::InvalidData("cabac_termination_bit"))
        );
        assert_eq!(engine.position(), 9);
        assert_eq!(engine.bypass(), Err(Error::InvalidData("cabac_ended")));
    }

    #[test]
    fn termination_zero_renormalizes_only_when_range_falls_below_256() {
        for range in [256, 257, 258, 510u16] {
            let mut budget = 1;
            let mut engine = Cabac::new(&[0, 64], &mut budget).unwrap();
            engine.range = range;
            assert_eq!(engine.terminate(), Ok(false));
            if range < 258 {
                assert_eq!(
                    (engine.range, engine.offset(), engine.position()),
                    ((range - 2) * 2, 1, 10)
                );
            } else {
                assert_eq!(
                    (engine.range, engine.offset(), engine.position()),
                    (range - 2, 0, 9)
                );
            }
        }
    }

    #[test]
    fn each_bin_mode_obeys_the_same_picture_budget_before_mutating_state() {
        for mode in 0..3 {
            let mut budget = 0;
            let mut engine = Cabac::new(&[0, 0], &mut budget).unwrap();
            let mut ctx = Context::new(139, 26);
            let before = ctx;
            let result = match mode {
                0 => engine.decision(&mut ctx),
                1 => engine.bypass(),
                _ => engine.terminate(),
            };
            assert_eq!(result, Err(Error::Limit("cabac_bin_budget")));
            assert_eq!(
                (engine.range, engine.offset(), engine.position()),
                (510, 0, 9)
            );
            assert_eq!(ctx, before);
            assert_eq!(engine.bypass(), Err(Error::InvalidData("cabac_ended")));
        }
    }

    #[test]
    fn restarting_arithmetic_does_not_reset_budget_or_copied_contexts() {
        let mut budget = 2;
        let mut ctx = Context::new(154, 26);
        {
            let mut first = Cabac::new(&[0, 0], &mut budget).unwrap();
            assert_eq!(first.decision(&mut ctx), Ok(true));
            assert_eq!(
                ctx,
                Context {
                    state: 1,
                    mps: true
                }
            );
        }
        assert_eq!(budget, 1);
        let saved_context = ctx;
        {
            let mut next = Cabac::new(&[0, 0], &mut budget).unwrap();
            assert_eq!((next.range, next.offset(), next.position()), (510, 0, 9));
            assert_eq!(next.decision(&mut ctx), Ok(true));
            assert_eq!(
                ctx,
                Context {
                    state: 2,
                    mps: true
                }
            );
            assert_eq!(next.bypass(), Err(Error::Limit("cabac_bin_budget")));
        }
        assert_eq!(budget, 0);
        assert_eq!(
            saved_context,
            Context {
                state: 1,
                mps: true
            }
        );
    }
}
