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
pub(crate) struct Context(u8);

impl Context {
    pub(crate) fn new(init_value: u8, slice_qp_y: i32) -> Self {
        let slope = i32::from(init_value >> 4) * 5 - 45;
        let offset = i32::from(init_value & 15) * 8 - 16;
        let pre = (((slope * slice_qp_y.clamp(0, 51)) >> 4) + offset).clamp(1, 126);
        let mps = pre >= 64;
        Self((if mps { pre - 64 } else { 63 - pre } as u8) << 1 | u8::from(mps))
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
        self.decide::<false>(context)
    }

    #[inline(always)]
    pub(crate) fn decide<const V3: bool>(&mut self, context: &mut Context) -> Result<bool> {
        self.start_bin()?;
        let before = *context;
        let (value, range, shift, bin) =
            step::<V3>(context, self.value, u32::from(self.range), self.lookahead);
        self.value = value;
        if shift > self.lookahead {
            self.refill();
            if shift > self.lookahead {
                *context = before;
                return self.truncated();
            }
        }
        self.lookahead -= shift;
        self.range = range as u16;
        Ok(bin != 0)
    }

    /// Decodes one flag per position from `positions - 1` down to 1, first flag highest, with
    /// the context at `base` plus that position's increment.
    ///
    /// The interval stays in local variables between refills, and the bin budget is charged
    /// once; a failure refunds the bins that were not started.
    #[inline(never)]
    pub(crate) fn decision_run<const V3: bool>(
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
                flags = flags << 1 | u16::from(self.decide::<V3>(context)?);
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
            let before = *context;
            let shift;
            let bin;
            (value, range, shift, bin) = step::<V3>(context, value, range, lookahead);
            if shift > lookahead {
                (self.value, self.lookahead) = (value, lookahead);
                self.refill();
                (value, lookahead) = (self.value, self.lookahead);
                if shift > lookahead {
                    *context = before;
                    *self.remaining_bin_budget += left as u64 - 1;
                    return self.truncated();
                }
            }
            lookahead -= shift;
            flags = flags << 1 | bin;
        }
        self.value = value;
        self.lookahead = lookahead;
        self.range = range as u16;
        Ok(flags as u16)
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


#[repr(C, align(64))]
struct Steps {
    lps: [[u16; 4]; 512],
    mps: [u16; 128],
}

#[allow(clippy::indexing_slicing)]
static STEPS: Steps = {
    let mut out = Steps { lps: [[0; 4]; 512], mps: [0; 128] };
    let mut s = 0;
    while s < 128 {
        let (state, mps) = (s / 2, (s & 1) as u16);
        let mut q = 0;
        while q < 4 {
            let lps = RANGE_TAB_LPS[state][q] as u16;
            let shift = lps.leading_zeros() as u16 - 7;
            let next = TRANS_IDX_LPS[state] as u16 * 2 + (mps ^ (state == 0) as u16);
            out.lps[4 * s + q] = [lps, lps << shift, shift, next | (mps ^ 1) << 8];
            q += 1;
        }
        out.mps[s] = (TRANS_IDX_MPS[state] as u16 * 2 + mps) | mps << 8;
        s += 1;
    }
    out
};

#[cfg(target_arch = "x86_64")]
#[inline(always)]
fn step<const V3: bool>(context: &mut Context, value: u64, range: u32, lookahead: u32) -> (u64, u32, u32, u32) {
    let (mut v, mut r) = (value, range);
    let (o, n): (u64, u64);
    let s = u64::from(context.0 & 127);
    if V3 {
    unsafe {
        core::arch::asm!(
            "rorx {i:e}, {r:e}, 6",
            "and {i:e}, 3",
            "lea {i}, [{i} + 4*{s}]",
            "movzx {o:e}, word ptr [{t} + 2*{s} + {mps}]",
            "movzx {c:e}, word ptr [{t} + 8*{i}]",
            "sub {r:e}, {c:e}",
            "shlx {c}, {r:r}, {b:r}",
            "rorx {n:e}, {r:e}, 8",
            "xor {n:e}, 1",
            "shlx {r:e}, {r:e}, {n:e}",
            "mov {s}, {v}",
            "sub {s}, {c}",
            "cmovae {v}, {s}",
            "cmovae {r:x}, word ptr [{t} + 8*{i} + 2]",
            "cmovae {n:x}, word ptr [{t} + 8*{i} + 4]",
            "cmovae {o:x}, word ptr [{t} + 8*{i} + 6]",
            s = inout(reg) s => _, t = in(reg) &STEPS, mps = const core::mem::offset_of!(Steps, mps),
            v = inout(reg) v, r = inout(reg) r, b = in(reg) lookahead,
            o = out(reg) o, i = out(reg) _, c = out(reg) _, n = out(reg) n,
            options(pure, readonly, nostack),
        );
    }
    } else {
    unsafe {
        core::arch::asm!(
            "mov {i:e}, {r:e}",
            "shr {i:e}, 6",
            "and {i:e}, 3",
            "lea {i}, [{i} + 4*{s}]",
            "movzx {o:e}, word ptr [{t} + 2*{s} + {mps}]",
            "movzx {c:e}, word ptr [{t} + 8*{i}]",
            "sub {r:e}, {c:e}",
            "mov {c:e}, {r:e}",
            "shl {c}, cl",
            "mov {n:e}, {r:e}",
            "shr {n:e}, 8",
            "lea ecx, [{r} + {r}]",
            "xor {n:e}, 1",
            "cmovnz {r:e}, ecx",
            "mov {s}, {v}",
            "sub {s}, {c}",
            "cmovae {v}, {s}",
            "cmovae {r:x}, word ptr [{t} + 8*{i} + 2]",
            "cmovae {n:x}, word ptr [{t} + 8*{i} + 4]",
            "cmovae {o:x}, word ptr [{t} + 8*{i} + 6]",
            s = inout(reg) s => _, t = in(reg) &STEPS, mps = const core::mem::offset_of!(Steps, mps),
            v = inout(reg) v, r = inout(reg) r, inout("ecx") lookahead => _,
            o = out(reg) o, i = out(reg) _, c = out(reg) _, n = out(reg) n,
            options(pure, readonly, nostack),
        );
    }
    }
    context.0 = o as u8;
    (v, r, n as u32 & 31, (o >> 8) as u32 & 1)
}

#[cfg(not(target_arch = "x86_64"))]
#[allow(clippy::indexing_slicing)]
#[inline(always)]
fn step<const V3: bool>(context: &mut Context, value: u64, range: u32, lookahead: u32) -> (u64, u32, u32, u32) {
    let s = usize::from(context.0 & 127);
    let [lps, norm, shift, next] = STEPS.lps[4 * s + (range as usize >> 6 & 3)];
    let range = range - u32::from(lps);
    let threshold = u64::from(range) << lookahead;
    let (value, range, shift, next) = if value >= threshold {
        (value - threshold, u32::from(norm), u32::from(shift), next)
    } else {
        let shift = range >> 8 ^ 1;
        (value, range << shift, shift, STEPS.mps[s])
    };
    context.0 = next as u8;
    (value, range, shift, u32::from(next >> 8))
}
