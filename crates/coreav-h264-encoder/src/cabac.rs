#![forbid(unsafe_code)]

use super::*;
use crate::motion::Layout;
use coreav_tables_h264 as tables;

const CONTEXTS: usize = 460;
const SKIP: usize = 11;
const SKIP_B: usize = 24;
const MB_TYPE_B: usize = 27;
const MB_TYPE_B_INTRA: usize = 32;
const MB_TYPE_I: usize = 3;
const MB_TYPE_P: usize = 14;
const MB_TYPE_P_INTRA: usize = 17;
const SUB_MB_TYPE_P: usize = 21;
const MVD: [usize; 2] = [40, 47];
const REF_IDX: usize = 54;

const QP_DELTA: usize = 60;
const CHROMA_MODE: usize = 64;
const PREVIOUS_MODE: usize = 68;
const REMAINING_MODE: usize = 69;
const CBP_LUMA: usize = 73;
const CBP_CHROMA: usize = 77;
const CODED_BLOCK: usize = 85;
const SIGNIFICANT: usize = 105;
const LAST: usize = 166;
/// The significant_coeff_flag context variables of frame macroblocks, each
/// paired with the last_significant_coeff_flag one `FLAGS` after it.
const FLAGS: usize = LAST - SIGNIFICANT;
const LEVEL: usize = 227;
const TRANSFORM: usize = 399;
const SIGNIFICANT_8X8: usize = 402;
const LAST_8X8: usize = 417;
const LEVEL_8X8: usize = 426;
/// The place of the 8x8 luma blocks among the categories of
/// [`Contexts::levels`], their ctxBlockCat.
const EIGHT: usize = 5;
const LUMA_DC: u32 = 16;
const CHROMA_DC: u32 = 17;
const CHROMA_AC: u32 = 19;
pub(super) const MAX_MACROBLOCK_BITS: usize = 3200;

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Category {
    LumaDc,
    LumaAc,
    Luma,
    ChromaDc,
    ChromaAc,
}

impl Category {
    fn index(self) -> usize {
        match self {
            Self::LumaDc => 0,
            Self::LumaAc => 1,
            Self::Luma => 2,
            Self::ChromaDc => 3,
            Self::ChromaAc => 4,
        }
    }
}

/// A sink for the bins of clause 9.3.4: the arithmetic encoder, a rate
/// estimate or a context tracker.
pub(super) trait Bins: Sized {
    /// A bin coded with the context variable `context`.
    fn decision(&mut self, context: usize, bin: bool);

    /// A bin coded in bypass mode.
    fn bypass(&mut self, bin: bool);

    /// A bin coded with the terminating context.
    fn terminate(&mut self, bin: bool);

    /// The first fault met while coding, if any.
    fn check(&self) -> Result<()> {
        Ok(())
    }

    /// `count` bins of value `bin`, each coded with the context variable
    /// `context`.
    fn repeat(&mut self, context: usize, bin: bool, count: u32) {
        for _ in 0..count {
            self.decision(context, bin);
        }
    }

    /// The significance map of the coefficients `levels` in scanning order
    /// whose last nonzero coefficient is at `end`, with the
    /// significant_coeff_flag and last_significant_coeff_flag of position
    /// `i` coded with the context variables `significant + i` and
    /// `last + i`.
    fn significance(&mut self, significant: usize, last: usize, levels: &[i32], end: usize) {
        for (i, &level) in levels.iter().enumerate().take(levels.len() - 1) {
            self.decision(significant + i, level != 0);
            if level != 0 {
                self.decision(last + i, i == end);
                if i == end {
                    break;
                }
            }
        }
    }

    /// residual_block_cabac of clause 7.3.5.3.3 for the coefficients
    /// `levels` in scanning order; returns coded_block_flag.
    fn residual(&mut self, category: Category, levels: &[i32], inc: usize) -> bool {
        let coded = levels.iter().any(|&l| l != 0);
        self.decision(coded_block(category, inc), coded);
        if coded {
            self.coefficients(category, levels);
        }
        coded
    }

    /// [`Self::residual`] for the 4x4 block of a macroblock with the place
    /// `index` in [`Packed`], whose `levels` are in raster order and coded
    /// from the scanning position `skip` on.
    fn raster(
        &mut self,
        category: Category,
        _index: usize,
        levels: &[i32; 16],
        skip: usize,
        inc: usize,
    ) -> Result<bool> {
        let scanned = t::scan(levels)?;
        let levels = scanned.get(skip..).ok_or(Error::Internal)?;
        Ok(self.residual(category, levels, inc))
    }

    /// The significance map and levels of a coded block, after its
    /// coded_block_flag.
    fn coefficients(&mut self, category: Category, levels: &[i32]) {
        coefficient_bins(self, category, levels);
    }

    /// The significance map and levels of an 8x8 luma block of a frame
    /// macroblock in scanning order.
    fn eight(&mut self, levels: &[i32; 64]) {
        eight_bins(self, levels);
    }

    /// mvd_l0 `value` with the context variables from `base` and ctxIdxInc
    /// `inc` for its first bin.
    fn mvd(&mut self, base: usize, value: i32, inc: usize) {
        mvd_bins(self, base, value, inc);
    }

    /// The k-th order Exp-Golomb suffix of clause 9.3.2.3, in bypass bins.
    fn exp_golomb(&mut self, mut value: u32, mut k: u32) {
        while k < 31 && value >= 1 << k {
            self.bypass(true);
            value -= 1 << k;
            k += 1;
        }
        self.bypass(false);
        while k > 0 {
            k -= 1;
            self.bypass(value >> k & 1 == 1);
        }
    }
}

/// The bins of the significance map and levels of a coded block, after its
/// coded_block_flag.
fn coefficient_bins(bins: &mut impl Bins, category: Category, levels: &[i32]) {
    let cat = category.index();
    let offset = |table: &[u16; 14]| usize::from(*table.get(cat).unwrap_or(&0));
    let Some(last) = levels.iter().rposition(|&l| l != 0) else {
        return;
    };
    let significant = SIGNIFICANT + offset(&tables::BLOCK_CAT_OFFSET_SIGNIFICANT_COEFF_FLAG);
    let final_ = LAST + offset(&tables::BLOCK_CAT_OFFSET_LAST_SIGNIFICANT_COEFF_FLAG);
    if category == Category::ChromaDc {
        for (i, &level) in levels.iter().enumerate().take(levels.len() - 1) {
            let inc = i.min(2);
            bins.decision(significant + inc, level != 0);
            if level != 0 {
                bins.decision(final_ + inc, i == last);
                if i == last {
                    break;
                }
            }
        }
    } else {
        bins.significance(significant, final_, levels, last);
    }
    level_bins(
        bins,
        LEVEL + level_offset(cat),
        level_limit(cat),
        levels.iter().take(last + 1),
    );
}

fn eight_bins(bins: &mut impl Bins, levels: &[i32; 64]) {
    let Some(last) = levels.iter().rposition(|&l| l != 0) else {
        return;
    };
    for (i, ((&level, &map), &end)) in levels
        .iter()
        .zip(&tables::SIG_CTX_INC_8X8_FRAME)
        .zip(&tables::LAST_CTX_INC_8X8)
        .enumerate()
        .take(63)
    {
        bins.decision(SIGNIFICANT_8X8 + usize::from(map), level != 0);
        if level != 0 {
            bins.decision(LAST_8X8 + usize::from(end), i == last);
            if i == last {
                break;
            }
        }
    }
    level_bins(bins, LEVEL_8X8, 4, levels.iter().take(last + 1));
}

/// The coeff_abs_level_minus1 and coeff_sign_flag of the coded `levels` of
/// a block, given in scanning order, with the context variables from `base`.
fn level_bins<'a>(
    bins: &mut impl Bins,
    base: usize,
    limit: usize,
    levels: impl DoubleEndedIterator<Item = &'a i32>,
) {
    let (mut ones, mut greater) = (0usize, 0usize);
    for &level in levels.rev().filter(|&&l| l != 0) {
        let value = level.unsigned_abs() - 1;
        let first = if greater != 0 { 0 } else { (1 + ones).min(4) };
        bins.decision(base + first, value > 0);
        if value > 0 {
            let context = base + 5 + greater.min(limit);
            let prefix = value.min(14);
            bins.repeat(context, true, prefix - 1);
            if prefix < 14 {
                bins.decision(context, false);
            } else {
                bins.exp_golomb(value - 14, 0);
            }
            greater += 1;
        } else {
            ones += 1;
        }
        bins.bypass(level < 0);
    }
}

/// The bins of mvd_l0 `value` with the context variables from `base` and
/// ctxIdxInc `inc` for its first bin (clause 9.3.2.3).
fn mvd_bins(bins: &mut impl Bins, base: usize, value: i32, inc: usize) {
    let abs = value.unsigned_abs();
    bins.decision(base + inc, abs > 0);
    if abs == 0 {
        return;
    }
    let prefix = abs.min(9);
    for bin in 1..prefix.min(4) {
        bins.decision(base + 2 + bin as usize, true);
    }
    if prefix > 4 {
        bins.repeat(base + 6, true, prefix - 4);
    }
    if prefix < 9 {
        bins.decision(base + 3 + (prefix as usize - 1).min(3), false);
    } else {
        bins.exp_golomb(abs - 9, 3);
    }
    bins.bypass(value < 0);
}

/// The state transition of a context variable after coding `bin` (clause
/// 9.3.4.2).
fn next(state: u8, bin: bool) -> u8 {
    let s = usize::from(state);
    let at = if bin != (s & 1 == 1) { 128 + s } else { s };
    *tables::NEXT_STATE.get(at).unwrap_or(&0)
}

/// Initialisation of the context variables (clause 9.3.1.1) for a slice of
/// QP `qp`, with `table` 0 for I slices and `1 + cabac_init_idc` otherwise.
fn initial(qp: u8, table: usize) -> Result<[u8; CONTEXTS]> {
    let init = tables::CABAC_INIT_MN.get(table).ok_or(Error::Internal)?;
    let mut contexts = [0; CONTEXTS];
    let qp = i32::from(qp.min(51));
    for (state, &(m, n)) in contexts.iter_mut().zip(init.iter()) {
        let pre = (((i32::from(m) * qp) >> 4) + i32::from(n)).clamp(1, 126);
        *state = if pre <= 63 {
            ((63 - pre) << 1) as u8
        } else {
            (((pre - 64) << 1) | 1) as u8
        };
    }
    Ok(contexts)
}

/// The entries of [`LevelRates`] for each state.
const LEVEL_ROW: usize = 16;

/// The entries of one category in [`Contexts::levels`].
type LevelRates = [u32; LEVEL_ROW * LevelState::COUNT];

/// The context states that decisions read their rates from.
#[derive(Clone)]
pub(super) struct Contexts {
    states: [u8; CONTEXTS],
    /// The rates of a bin of value 0 and of value 1 with each state.
    rates: [[u16; 2]; CONTEXTS],
    /// The rate of each mvd_l0 component with each ctxIdxInc of its first
    /// bin, for absolute values up to the first that has a suffix.
    mvd: [[[u32; 10]; 3]; 2],
    /// The sum of the rates of significant_coeff_flag 0 with the context
    /// variables before each of [`FLAGS`], and with each, what a significant
    /// coefficient adds to that rate when it is not the last and when it is.
    /// Two unused entries follow, so that 16 start at each category's first.
    zeros: [u32; FLAGS + 1],
    flags: [[u32; 2]; FLAGS + 2],
    /// The rate of a coeff_abs_level_minus1 of each value up to 13, and of
    /// the prefix of larger values, with its sign, for each category and each
    /// state of [`LevelState`], [`LEVEL_ROW`] entries apart. Each is times 256,
    /// plus where the entries of the next state start.
    levels: [LevelRates; 6],
    /// The same sums as `zeros` and additions as `flags` for the positions
    /// of an 8x8 block, whose last coefficient has no flags.
    eight_zeros: [u32; 64],
    eight_flags: [[u32; 2]; 64],
    /// A bit for each category whose level rates and, as bit 6, for the
    /// significance rates of the 4x4 blocks that adapted states have left
    /// stale. The rates of [`EIGHT`] include its significance.
    stale: u8,
}

/// The contexts that the next coeff_abs_level_minus1 of a block takes
/// (clause 9.3.3.1.3): with no level above 1 yet, the number of levels of 1
/// up to 3 coded, and otherwise the number of levels above 1 up to the
/// limit of the category.
#[derive(Clone, Copy)]
struct LevelState(usize);

impl LevelState {
    const COUNT: usize = 8;

    /// The ctxIdxInc of the first bin and of the others.
    fn increments(self, limit: usize) -> (usize, usize) {
        if self.0 < 4 {
            (1 + self.0, 0)
        } else {
            (0, (self.0 - 3).min(limit))
        }
    }

    fn next(self, value: u32, limit: usize) -> Self {
        match self.0 {
            0..4 if value == 0 => Self((self.0 + 1).min(3)),
            0..4 => Self(4),
            _ if value == 0 => self,
            _ => Self((self.0 + 1).min(3 + limit)),
        }
    }
}

impl Contexts {
    /// The initial states of a slice of QP `qp`, with `table` as in
    /// [`initial`].
    pub(super) fn new(qp: u8, table: usize) -> Result<Self> {
        let states = initial(qp, table)?;
        let mut contexts = Self {
            states,
            rates: states.map(bin_rates),
            mvd: [[[0; 10]; 3]; 2],
            zeros: [0; FLAGS + 1],
            flags: [[0; 2]; FLAGS + 2],
            levels: [[0; LEVEL_ROW * LevelState::COUNT]; 6],
            eight_zeros: [0; 64],
            eight_flags: [[0; 2]; 64],
            stale: 0x7f,
        };
        contexts.refresh();
        let mut mvd = contexts.mvd;
        for (base, rows) in MVD.into_iter().zip(&mut mvd) {
            for (inc, row) in rows.iter_mut().enumerate() {
                for (value, rate) in (0..).zip(row.iter_mut()) {
                    let mut estimate = contexts.estimate();
                    mvd_bins(&mut estimate, base, value, inc);
                    *rate = estimate.rate;
                }
            }
        }
        contexts.mvd = mvd;
        Ok(contexts)
    }

    /// Rederives the rates of the residual context variables that adapted
    /// since the last refresh, and rebuilds the stale significance and level
    /// rate tables.
    fn refresh(&mut self) {
        let stale = std::mem::take(&mut self.stale);
        let mut ranges = [(CODED_BLOCK, SIGNIFICANT); 8];
        if stale & 0x40 != 0 {
            ranges[1] = (SIGNIFICANT, LEVEL);
        }
        for (cat, range) in ranges.iter_mut().skip(2).enumerate() {
            if stale >> cat & 1 != 0 {
                *range = if cat == EIGHT {
                    (SIGNIFICANT_8X8, LEVEL_8X8 + 10)
                } else {
                    let base = LEVEL + level_offset(cat);
                    (base, base + if cat == 3 { 9 } else { 10 })
                };
            }
        }
        for (start, end) in ranges {
            if let (Some(states), Some(rates)) =
                (self.states.get(start..end), self.rates.get_mut(start..end))
            {
                for (rates, &state) in rates.iter_mut().zip(states) {
                    *rates = bin_rates(state);
                }
            }
        }
        if stale & 0x40 != 0 {
            self.map();
        }
        if stale >> EIGHT & 1 != 0 {
            self.eight_map();
        }
        for (cat, states) in self.levels.iter_mut().enumerate() {
            if stale >> cat & 1 == 0 {
                continue;
            }
            let base = LEVEL + level_offset(cat);
            let limit = level_limit(cat);
            for (state, values) in states.chunks_exact_mut(LEVEL_ROW).enumerate() {
                let (first, rest) = LevelState(state).increments(limit);
                let pair = |context: usize| self.rates.get(context).copied().unwrap_or([0, 0]);
                let [zero, one] = pair(base + first).map(u32::from);
                let [stop, more] = pair(base + 5 + rest).map(u32::from);
                let mut prefix = one + BIT;
                for (value, entry) in (0..15).zip(values) {
                    let rate = match value {
                        0 => zero + BIT,
                        14 => prefix,
                        _ => prefix + stop,
                    };
                    let next = LEVEL_ROW * LevelState(state).next(value, limit).0;
                    *entry = rate << 8 | next as u32;
                    if value != 0 {
                        prefix += more;
                    }
                }
            }
        }
    }

    fn map(&mut self) {
        let (Some(map), Some(ends)) = (
            self.rates.get(SIGNIFICANT..LAST),
            self.rates.get(LAST..LAST + FLAGS),
        ) else {
            return;
        };
        let mut sum = 0u32;
        for (((zeros, flags), &[zero, one]), &[more, stop]) in self
            .zeros
            .iter_mut()
            .zip(&mut self.flags)
            .zip(map)
            .zip(ends)
        {
            *zeros = sum;
            sum += u32::from(zero);
            *flags = [
                (u32::from(one) + u32::from(more)).wrapping_sub(u32::from(zero)),
                u32::from(one) + u32::from(stop),
            ];
        }
        if let Some(last) = self.zeros.last_mut() {
            *last = sum;
        }
    }

    fn eight_map(&mut self) {
        let rate = |context: usize| self.rates.get(context).map_or([0; 2], |r| r.map(u32::from));
        let mut sum = 0;
        for (((zeros, flags), &map), &end) in self
            .eight_zeros
            .iter_mut()
            .zip(&mut self.eight_flags)
            .zip(&tables::SIG_CTX_INC_8X8_FRAME)
            .zip(&tables::LAST_CTX_INC_8X8)
            .take(63)
        {
            let [zero, one] = rate(SIGNIFICANT_8X8 + usize::from(map));
            let [more, stop] = rate(LAST_8X8 + usize::from(end));
            *zeros = sum;
            sum += zero;
            *flags = [(one + more).wrapping_sub(zero), one + stop];
        }
        if let Some(last) = self.eight_zeros.last_mut() {
            *last = sum;
        }
    }

    /// The rate of the levels of a block that are not 0, the bits of `rest`,
    /// with the `magnitude` of each: its coeff_abs_level_minus1 and sign, and
    /// for all but the last the first entry of `flags`.
    #[inline(always)]
    fn level_rate<const N: usize>(
        table: &LevelRates,
        flags: &[[u32; 2]; N],
        mut rest: u64,
        magnitude: impl Fn(usize) -> u32,
    ) -> u32 {
        let mut rate = 0u32;
        let mut row = 0;
        let mut i = (rest | 1).ilog2() as usize;
        loop {
            rest &= !(1 << i);
            let value = magnitude(i).wrapping_sub(1);
            let at = row + value.min(14) as usize;
            let entry = table.get(at % table.len()).copied().unwrap_or(0);
            row = (entry & 0xff) as usize;
            rate = rate.wrapping_add(entry >> 8);
            if value >= 14 {
                rate = rate.wrapping_add(golomb_bins(value - 14, 0) * BIT);
            }
            if rest == 0 {
                return rate;
            }
            i = (rest | 1).ilog2() as usize;
            rate = rate.wrapping_add(flags.get(i % N).map_or(0, |flags| flags[0]));
        }
    }

    /// The rate of the significance map and levels of a coded block of `len`
    /// levels, of any category but chroma DC, that are not 0 at the bits of
    /// `mask`, with the `magnitude` of each.
    #[inline(always)]
    fn block_rate(
        &self,
        category: Category,
        len: usize,
        mask: u16,
        magnitude: impl Fn(usize) -> u32,
    ) -> u32 {
        let cat = category.index();
        let first = tables::BLOCK_CAT_OFFSET_SIGNIFICANT_COEFF_FLAG
            .get(cat)
            .map_or(0, |&first| usize::from(first));
        let last = (mask | 1).ilog2() as usize;
        let (Some(from), Some(to), Some(flags), Some(table)) = (
            self.zeros.get(first),
            self.zeros.get(first + last),
            self.flags.get(first..).and_then(|f| f.first_chunk::<16>()),
            self.levels.get(cat),
        ) else {
            return 0;
        };
        let mut rate = to.wrapping_sub(*from);
        if last + 1 < len {
            rate = rate.wrapping_add(flags.get(last).map_or(0, |flags| flags[1]));
        }
        rate.wrapping_add(Self::level_rate(table, flags, mask.into(), magnitude))
    }

    /// The rate of the significance map and levels of an 8x8 luma block in
    /// scanning order, of which the bits of `mask` are not 0.
    pub(super) fn eight_rate(&self, levels: &[i32; 64], mask: u64) -> u32 {
        if mask == 0 {
            return 0;
        }
        let last = mask.ilog2() as usize;
        let map = self.eight_zeros.get(last).copied().unwrap_or(0);
        let end = self.eight_flags.get(last).map_or(0, |flags| flags[1]);
        let levels = self.levels.get(EIGHT).map_or(0, |table| {
            Self::level_rate(table, &self.eight_flags, mask, |i| {
                levels.get(i % 64).map_or(1, |level| level.unsigned_abs())
            })
        });
        map.wrapping_add(end).wrapping_add(levels)
    }

    /// Adapts the state of `context` to `bin`, leaving its rates to
    /// [`Self::refresh`].
    fn adapt_state(&mut self, context: usize, bin: bool) {
        if let Some(state) = self.states.get_mut(context) {
            *state = next(*state, bin);
        }
    }

    #[cfg(test)]
    fn adapt(&mut self, context: usize, bin: bool) {
        if let (Some(state), Some(rates)) =
            (self.states.get_mut(context), self.rates.get_mut(context))
        {
            *state = next(*state, bin);
            *rates = bin_rates(*state);
        }
    }

    /// A rate estimate that reads these states without adapting them.
    pub(super) fn estimate(&self) -> Estimate<'_> {
        Estimate {
            contexts: self,
            rate: 0,
            packed: None,
        }
    }

    /// The rate of the motion vector difference (`x`, `y`) whose components
    /// have the ctxIdxInc `increments` for their first bins.
    #[cfg(test)]
    pub(super) fn motion_rate(&self, increments: [usize; 2], x: i32, y: i32) -> u32 {
        self.motion_rates(increments).rate(x, y)
    }

    /// The rates of motion vector differences whose components have the
    /// ctxIdxInc `increments` for their first bins. Only [`Residual`] adapts
    /// these states, and it leaves the mvd contexts at their initial states.
    pub(super) fn motion_rates(&self, increments: [usize; 2]) -> MotionRates<'_> {
        MotionRates([0, 1].map(|component| {
            self.mvd
                .get(component)
                .and_then(|rows| rows.get(increments.get(component).copied()?))
        }))
    }

    /// A sink that adapts these states to the residual bins coded into it,
    /// from coded_block_flag on, and leaves every other context variable at
    /// its state.
    pub(super) fn residual(&mut self) -> Residual<'_> {
        Residual(self)
    }
}

/// The rates of [`Contexts::motion_rate`] for one pair of ctxIdxInc.
#[derive(Clone, Copy)]
pub(super) struct MotionRates<'a>([Option<&'a [u32; 10]>; 2]);

impl<'a> MotionRates<'a> {
    /// The rates of each component's magnitudes up to the first that has a
    /// suffix.
    #[cfg(all(target_arch = "x86_64", not(feature = "scalar")))]
    pub(super) fn rows(self) -> Option<[&'a [u32; 10]; 2]> {
        let [a, b] = self.0;
        Some([a?, b?])
    }

    pub(super) fn rate(self, x: i32, y: i32) -> u32 {
        let [a, b] = self.0;
        mvd_row_rate(a, x) + mvd_row_rate(b, y)
    }
}

fn mvd_row_rate(row: Option<&[u32; 10]>, value: i32) -> u32 {
    let Some(row) = row else {
        return 0;
    };
    let abs = value.unsigned_abs();
    match row.get(abs as usize) {
        Some(&rate) => rate,
        None => {
            row.last().copied().unwrap_or(0) + (golomb_bins(abs - 9, 3) - golomb_bins(0, 3)) * BIT
        }
    }
}

pub(super) struct Residual<'a>(&'a mut Contexts);

impl Drop for Residual<'_> {
    fn drop(&mut self) {
        self.0.refresh();
    }
}

impl Bins for Residual<'_> {
    fn decision(&mut self, context: usize, bin: bool) {
        if context >= CODED_BLOCK {
            self.0.adapt_state(context, bin);
        }
    }

    fn bypass(&mut self, _: bool) {}

    fn terminate(&mut self, _: bool) {}

    fn coefficients(&mut self, category: Category, levels: &[i32]) {
        self.0.stale |= 0x40 | 1 << category.index();
        coefficient_bins(self, category, levels);
    }

    fn eight(&mut self, levels: &[i32; 64]) {
        self.0.stale |= 1 << EIGHT;
        eight_bins(self, levels);
    }
}

/// One bit in the unit of [`Estimate::rate`].
pub(super) const BIT: u32 = 256;

/// The bits of a bin coded with a context whose probability state is
/// `pStateIdx`, in 1/256 bit: entry `2 * pStateIdx` for the most probable
/// symbol and `2 * pStateIdx + 1` for the least probable. The probability of
/// the least probable symbol is 0.5 * a^pStateIdx with a^63 = 0.01875 / 0.5,
/// the model clause 9.3.1.1 derives its state transitions from.
const RATE: [u16; 128] = [
    256, 256, 238, 275, 221, 294, 206, 314, 192, 333, 180, 352, 168, 371, 157, 391, 148, 410, 139,
    429, 130, 448, 122, 468, 115, 487, 108, 506, 102, 525, 96, 545, 90, 564, 85, 583, 80, 602, 76,
    622, 72, 641, 68, 660, 64, 679, 60, 699, 57, 718, 54, 737, 51, 756, 48, 776, 46, 795, 43, 814,
    41, 833, 39, 853, 37, 872, 35, 891, 33, 910, 31, 930, 29, 949, 28, 968, 26, 987, 25, 1007, 24,
    1026, 22, 1045, 21, 1064, 20, 1084, 19, 1103, 18, 1122, 17, 1141, 16, 1161, 15, 1180, 15, 1199,
    14, 1218, 13, 1238, 12, 1257, 12, 1276, 11, 1295, 11, 1315, 10, 1334, 10, 1353, 9, 1372, 9,
    1392, 8, 1411, 8, 1430, 7, 1449, 7, 1469,
];

/// The bits of a bin of value 0 and of value 1 coded with a context in
/// `state`, in 1/256 bit.
fn bin_rates(state: u8) -> [u16; 2] {
    [false, true].map(|bin| {
        RATE.get(usize::from(state ^ u8::from(bin)))
            .copied()
            .unwrap_or(0)
    })
}

/// The bits of the bins coded into it, from context states that it reads and
/// does not adapt, in 1/256 bit. The terminating bin of a macroblock type
/// costs less than 1/64 bit and is not counted.
pub(super) struct Estimate<'a> {
    contexts: &'a Contexts,
    pub(super) rate: u32,
    /// The 4x4 blocks of the macroblock to rate, if already packed.
    pub(super) packed: Option<&'a Packed>,
}

impl Estimate<'_> {
    /// Rates the significance map and levels of a 4x4 block whose `levels`
    /// are in raster order and coded from the scanning position `skip` on,
    /// and `packed` as [`kernels::pack`] does; returns coded_block_flag.
    #[inline(always)]
    pub(super) fn packed_block(
        &mut self,
        category: Category,
        levels: &[i32; 16],
        (magnitudes, coded): ([u8; 16], u16),
        skip: usize,
    ) -> bool {
        let mask = coded >> skip;
        if mask != 0 {
            self.rate += self.contexts.block_rate(category, 16 - skip, mask, |i| {
                let i = (i + skip) % 16;
                match magnitudes.get(i) {
                    Some(&level) if level != 255 => level.into(),
                    _ => {
                        let level = t::SCAN.get(i).and_then(|&p| levels.get(p));
                        level.map_or(1, |level| level.unsigned_abs())
                    }
                }
            });
        }
        mask != 0
    }

    pub(super) fn cost(&self, context: usize, bin: bool) -> u32 {
        self.contexts
            .rates
            .get(context)
            .map_or(0, |&[zero, one]| u32::from(if bin { one } else { zero }))
    }

    /// The least rate of the macroblock type of an intra macroblock in a P
    /// or B slice: its prefix with the least first-bin rate, and the cheaper
    /// value of the first bin after it.
    pub(super) fn intra_floor(&mut self, b: bool) {
        let suffix = if b {
            let first = self
                .cost(MB_TYPE_B, true)
                .min(self.cost(MB_TYPE_B + 1, true));
            let first = first.min(self.cost(MB_TYPE_B + 2, true));
            self.rate += first;
            for (index, &bin) in B_INTRA_PREFIX.iter().enumerate().skip(1) {
                self.decision(b_type_context(index, &B_INTRA_PREFIX, 0), bin);
            }
            MB_TYPE_B_INTRA
        } else {
            self.decision(MB_TYPE_P, true);
            MB_TYPE_P_INTRA
        };
        self.rate += self.cost(suffix, false).min(self.cost(suffix, true));
    }
}

impl Bins for Estimate<'_> {
    fn decision(&mut self, context: usize, bin: bool) {
        self.rate += self.cost(context, bin);
    }

    fn bypass(&mut self, _: bool) {
        self.rate += BIT;
    }

    fn terminate(&mut self, _: bool) {}

    fn repeat(&mut self, context: usize, bin: bool, count: u32) {
        self.rate += count * self.cost(context, bin);
    }

    fn exp_golomb(&mut self, value: u32, k: u32) {
        self.rate += golomb_bins(value, k) * BIT;
    }

    #[inline]
    fn raster(
        &mut self,
        category: Category,
        index: usize,
        levels: &[i32; 16],
        skip: usize,
        inc: usize,
    ) -> Result<bool> {
        let packed = match self.packed {
            Some(packed) => packed.block(index).ok_or(Error::Internal)?,
            None => kernels::pack(levels),
        };
        let coded = self.packed_block(category, levels, packed, skip);
        self.rate += self.cost(coded_block(category, inc), coded);
        Ok(coded)
    }

    fn mvd(&mut self, base: usize, value: i32, inc: usize) {
        let component = usize::from(base != MVD[0]);
        self.rate += mvd_row_rate(
            self.contexts
                .mvd
                .get(component)
                .and_then(|rows| rows.get(inc)),
            value,
        );
    }

    fn coefficients(&mut self, category: Category, levels: &[i32]) {
        let mask = levels
            .iter()
            .enumerate()
            .fold(0u16, |mask, (i, &level)| mask | u16::from(level != 0) << i);
        if mask == 0 {
            return;
        }
        let magnitude = |i: usize| levels.get(i).map_or(1, |level| level.unsigned_abs());
        if category != Category::ChromaDc {
            let contexts = self.contexts;
            self.rate += contexts.block_rate(category, levels.len(), mask, magnitude);
            return;
        }
        let cat = category.index();
        let first = tables::BLOCK_CAT_OFFSET_SIGNIFICANT_COEFF_FLAG
            .get(cat)
            .map_or(0, |&first| usize::from(first));
        let last = mask.ilog2() as usize;
        for i in 0..levels.len() - 1 {
            let inc = first + i.min(2);
            let significant = mask >> i & 1 == 1;
            self.decision(SIGNIFICANT + inc, significant);
            if significant {
                self.decision(LAST + inc, i == last);
                if i == last {
                    break;
                }
            }
        }
        if let Some(table) = self.contexts.levels.get(cat) {
            self.rate += Contexts::level_rate(table, &[[0; 2]; 4], mask.into(), magnitude);
        }
    }

    fn eight(&mut self, levels: &[i32; 64]) {
        let mask = levels
            .iter()
            .enumerate()
            .fold(0, |mask, (i, &level)| mask | u64::from(level != 0) << i);
        self.rate += self.contexts.eight_rate(levels, mask);
    }
}

/// The number of bins of the k-th order Exp-Golomb suffix of `value`, with
/// its order growing to at most 31: a unary prefix of `n` ones and a zero,
/// and `k + n` suffix bins, where `n` is the largest with
/// 2^k * (2^n - 1) <= `value`.
fn golomb_bins(value: u32, k: u32) -> u32 {
    let n = 63 - ((u64::from(value) >> k) + 1).leading_zeros();
    2 * n.min(31u32.saturating_sub(k)) + 1 + k
}

/// The arithmetic encoder of clause 9.3.4.2 with its context variables.
/// `low` is codILow with the last `pending` bits PutBit resolves above its
/// ten, and a carry out of them above those: a carry is added to `bytes`
/// instead of counting the outstanding bits before it.
pub(super) struct Engine {
    low: u64,
    range: u32,
    /// Starts at -1 for the bit firstBitFlag drops.
    pending: i32,
    bytes: Vec<u8>,
    limit: usize,
    fault: Option<Error>,
    shifts: usize,
    bins: usize,
    contexts: [u8; CONTEXTS],
}

impl Engine {
    /// Initialisation of the encoding engine (clause 9.3.4.1) and of its
    /// context variables as [`Contexts::new`] gives them.
    pub(super) fn new(qp: u8, table: usize, limit: usize) -> Result<Self> {
        Ok(Self {
            low: 0,
            range: 510,
            pending: -1,
            bytes: Vec::new(),
            limit,
            fault: None,
            shifts: 0,
            bins: 0,
            contexts: initial(qp, table)?,
        })
    }

    fn fail(&mut self, error: Error) {
        self.fault.get_or_insert(error);
    }

    /// Moves the first `count` pending bytes and their carry to `bytes`.
    #[cold]
    fn flush(&mut self, count: usize) {
        self.pending -= 8 * count as i32;
        let at = self.pending + 10;
        let out = self.low >> at;
        self.low &= (1 << at) - 1;
        if self.fault.is_some() {
            return;
        }
        if self.bytes.len() + count > self.limit {
            return self.fail(Error::Limit);
        }
        if self.bytes.capacity() - self.bytes.len() < count
            && self.bytes.try_reserve(self.bytes.len().max(256)).is_err()
        {
            return self.fail(Error::Allocation);
        }
        if out >> (8 * count) != 0 {
            for byte in self.bytes.iter_mut().rev() {
                *byte = byte.wrapping_add(1);
                if *byte != 0 {
                    break;
                }
            }
        }
        let encoded = (out as u32).to_be_bytes();
        if count == 4 {
            self.bytes.extend_from_slice(&encoded);
        } else {
            self.bytes
                .extend_from_slice(encoded.get(4 - count..).unwrap_or(&[]));
        }
    }

    /// Shifts `count` bits, at most 8, out of codILow.
    #[inline]
    fn shift(&mut self, count: u32) {
        self.low <<= count;
        self.pending += count as i32;
        if self.pending >= 32 {
            self.flush(4);
        }
    }

    #[inline]
    fn renormalize(&mut self) {
        let count = self.range.leading_zeros() - 23;
        self.range <<= count;
        self.shifts += count as usize;
        self.shift(count);
    }

    /// The bits a decoder reads for the syntax coded since `start`, as
    /// clause A.3.1 counts them for a macroblock: one per renormalisation
    /// step and per bypass bin.
    pub(super) fn bits_since(&self, start: usize) -> usize {
        self.shifts - start
    }

    pub(super) fn position(&self) -> usize {
        self.shifts
    }

    /// The slice data after end_of_slice_flag, byte aligned, and the number
    /// of bins it codes.
    pub(super) fn finish(mut self) -> Result<(Vec<u8>, usize)> {
        self.shift((-self.pending).rem_euclid(8) as u32);
        self.flush(self.pending as usize / 8);
        match self.fault {
            Some(error) => Err(error),
            None => Ok((self.bytes, self.bins)),
        }
    }
}

impl Bins for Engine {
    /// EncodeDecision (clause 9.3.4.2).
    fn decision(&mut self, context: usize, bin: bool) {
        let Some(state) = self.contexts.get_mut(context) else {
            return self.fail(Error::Internal);
        };
        let s = usize::from(*state);
        let q = (self.range >> 6 & 3) as usize;
        let lps = u32::from(*tables::RANGE_TAB_LPS_BY_STATE.get(s << 2 | q).unwrap_or(&2));
        let mps = self.range - lps;
        let (offset, range) = if bin != (s & 1 == 1) {
            (mps, lps)
        } else {
            (0, mps)
        };
        self.low += u64::from(offset);
        self.range = range;
        *state = next(*state, bin);
        self.bins += 1;
        self.renormalize();
    }

    /// EncodeBypass (clause 9.3.4.4).
    fn bypass(&mut self, bin: bool) {
        self.bins += 1;
        self.shifts += 1;
        self.shift(1);
        self.low += if bin { u64::from(self.range) } else { 0 };
    }

    /// EncodeTerminate (clause 9.3.4.5), followed by EncodeFlush when `bin`
    /// ends the slice.
    fn terminate(&mut self, bin: bool) {
        self.range -= 2;
        self.bins += 1;
        if bin {
            self.low += u64::from(self.range);
            self.range = 2;
            self.renormalize();
            // PutBit of bit 9, then WriteBits of bit 8 and the stop bit.
            self.low |= 1 << 7;
            self.shift(3);
        } else {
            self.renormalize();
        }
    }

    fn check(&self) -> Result<()> {
        self.fault.map_or(Ok(()), Err)
    }
}

/// What the context selection of a later macroblock reads from a coded one
/// (clause 9.3.3.1.1).
#[derive(Clone, Copy, Default, Debug, PartialEq, Eq)]
pub(crate) struct Mb {
    skip: bool,
    /// B_Skip or B_Direct_16x16.
    direct: bool,
    intra: bool,
    intra4: bool,
    cbp: u8,
    chroma_mode: u8,
    coded: u32,
    /// transform_size_8x8_flag.
    eight: bool,
    /// The absolute mvd_l0 and mvd_l1 of each 4x4 block.
    mvd: [[[u16; 2]; 16]; 2],
    /// Bit 4 * list + k: the 8x8 block k predicts from `list` with a
    /// reference index above 0.
    refs: u8,
}

impl Mb {
    pub(super) fn skipped(b: bool) -> Self {
        Self {
            skip: true,
            direct: b,
            ..Self::default()
        }
    }

    /// An intra macroblock with no coded block yet.
    pub(super) fn new_intra() -> Self {
        Self {
            intra: true,
            ..Self::default()
        }
    }

    /// Sets coded_block_flag of the block whose bit is `bit`: 0 to 15 for
    /// the luma blocks in raster order, 16 for luma DC, 17 and 18 for chroma
    /// DC and from 19 for the chroma AC blocks of Cb, then Cr.
    pub(super) fn set_coded(&mut self, bit: usize, coded: bool) {
        let mask = 1u32 << bit;
        self.coded = (self.coded & !mask) | if coded { mask } else { 0 };
    }

    pub(super) fn is_intra(&self) -> bool {
        self.intra
    }

    /// coded_block_pattern as clause 7.4.5 composes it.
    pub(super) fn patterns(&self) -> (u8, u8) {
        (self.cbp & 15, self.cbp >> 4)
    }

    pub(super) fn coded(&self, bit: usize) -> bool {
        self.coded >> bit & 1 == 1
    }
}

#[derive(Clone, Copy)]
pub(super) struct Neighbours<'a> {
    pub(super) left: Option<&'a Mb>,
    pub(super) top: Option<&'a Mb>,
    /// The macroblock is in a B slice.
    pub(super) b: bool,
    /// The number of active entries in each reference picture list.
    pub(super) active: [u8; 2],
}

/// The macroblock syntax of clause 7.3.5 as bins (clause 9.3.2), with the
/// context selection of clause 9.3.3.1.
pub(super) trait Syntax: Bins {
    /// mb_skip_flag of a P or B slice macroblock.
    fn skip(&mut self, n: Neighbours<'_>, skip: bool) {
        let term = |m: Option<&Mb>| usize::from(m.is_some_and(|m| !m.skip));
        let base = if n.b { SKIP_B } else { SKIP };
        self.decision(base + term(n.left) + term(n.top), skip);
    }

    /// end_of_slice_flag.
    fn end_of_slice(&mut self, last: bool) {
        self.terminate(last);
    }

    /// The macroblock_layer of a macroblock that is not skipped.
    fn macroblock(
        &mut self,
        luma: &Luma,
        chroma: &Chroma,
        prediction: Option<&inter::Inter>,
        n: Neighbours<'_>,
        modes_context: MbContext<'_>,
        (cbpy, cbpc): (u8, u8),
    ) -> Result<Mb> {
        let intra16 = prediction.is_none() && luma.mode.is_some();
        let intra4 = prediction.is_none() && !intra16;
        let p_slice = modes_context.p_slice;
        #[cfg(test)]
        assert_eq!((cbpy, cbpc), patterns(luma, chroma, intra16));
        let mut mb = Mb {
            skip: false,
            direct: prediction.is_some_and(|i| i.direct),
            intra: prediction.is_none(),
            intra4,
            cbp: cbpy | cbpc << 4,
            chroma_mode: if prediction.is_none() { chroma.mode } else { 0 },
            coded: 0,
            eight: luma.eight,
            mvd: [[[0; 2]; 16]; 2],
            refs: 0,
        };
        match prediction {
            Some(inter) => self.inter(inter, n, &mut mb)?,
            None => {
                let (suffix, prefix) = if n.b {
                    self.b_type(&B_INTRA_PREFIX, n);
                    (Some(MB_TYPE_B_INTRA), MB_TYPE_B_INTRA)
                } else if p_slice {
                    self.decision(MB_TYPE_P, true);
                    (Some(MB_TYPE_P_INTRA), MB_TYPE_P_INTRA)
                } else {
                    let term = |m: Option<&Mb>| usize::from(m.is_some_and(|m| !m.intra4));
                    (None, MB_TYPE_I + term(n.left) + term(n.top))
                };
                self.intra_type(luma.mode, cbpy, cbpc, suffix, prefix);
                if intra4 {
                    if modes_context.eight {
                        self.transform_size(n, false);
                    }
                    let mut modes = [2; 16];
                    for k in 0..16 {
                        let (x, y) = xy(k);
                        let p = y / 4 * 4 + x / 4;
                        let mode = *luma.modes.get(p).ok_or(Error::Internal)?;
                        let predicted =
                            predicted_mode(&modes, modes_context.top, modes_context.left, p);
                        self.intra4_mode(mode, predicted);
                        *modes.get_mut(p).ok_or(Error::Internal)? = mode;
                    }
                }
                self.chroma_mode(chroma.mode, n);
            }
        }
        if !intra16 {
            self.pattern(cbpy, cbpc, n);
        }
        if modes_context.eight && cbpy != 0 && prediction.is_some_and(inter::Inter::sizes_transform)
        {
            self.transform_size(n, luma.eight);
        }
        if intra16 || cbpy != 0 || cbpc != 0 {
            self.decision(QP_DELTA, false);
        }
        if intra16 {
            let scanned = t::scan(&luma.dc)?;
            let inc = self.dc_increment(n, LUMA_DC, true);
            if self.residual(Category::LumaDc, &scanned, inc) {
                mb.coded |= 1 << LUMA_DC;
            }
        }
        for (k, levels) in luma.levels.iter().enumerate() {
            if cbpy & (1 << (k / 4)) == 0 {
                continue;
            }
            let (x, y) = xy(k);
            let p = y / 4 * 4 + x / 4;
            if luma.eight {
                if k % 4 == 0 {
                    self.eight(&eight::gather(&luma.levels, k / 4)?);
                }
                mb.coded |= 1 << p;
                continue;
            }
            let inc = self.block_increment(n, &mb, p, 4, 0);
            let coded = if intra16 {
                self.raster(Category::LumaAc, k, levels, 1, inc)?
            } else {
                self.raster(Category::Luma, k, levels, 0, inc)?
            };
            if coded {
                mb.coded |= 1 << p;
            }
        }
        if cbpc != 0 {
            for (c, dc) in chroma.dc.iter().enumerate() {
                let bit = CHROMA_DC + c as u32;
                let inc = self.dc_increment(n, bit, mb.intra);
                if self.residual(Category::ChromaDc, dc, inc) {
                    mb.coded |= 1 << bit;
                }
            }
        }
        if cbpc == 2 {
            for (c, blocks) in chroma.levels.iter().enumerate() {
                for (k, levels) in blocks.iter().enumerate() {
                    let base = CHROMA_AC + 4 * c as u32;
                    let inc = self.block_increment(n, &mb, k, 2, base);
                    if self.raster(Category::ChromaAc, 16 + 4 * c + k, levels, 1, inc)? {
                        mb.coded |= 1 << (base + k as u32);
                    }
                }
            }
        }
        self.check()?;
        Ok(mb)
    }

    /// transform_size_8x8_flag.
    fn transform_size(&mut self, n: Neighbours<'_>, eight: bool) {
        let term = |m: Option<&Mb>| usize::from(m.is_some_and(|m| m.eight));
        self.decision(TRANSFORM + term(n.left) + term(n.top), eight);
    }

    /// prev_intra4x4_pred_mode_flag and rem_intra4x4_pred_mode.
    fn intra4_mode(&mut self, mode: u8, predicted: u8) {
        self.decision(PREVIOUS_MODE, mode == predicted);
        if mode != predicted {
            let rem = if mode < predicted { mode } else { mode - 1 };
            for bit in 0..3 {
                self.decision(REMAINING_MODE, rem >> bit & 1 == 1);
            }
        }
    }

    /// intra_chroma_pred_mode.
    fn chroma_mode(&mut self, mode: u8, n: Neighbours<'_>) {
        let term = |m: Option<&Mb>| usize::from(m.is_some_and(|m| m.intra && m.chroma_mode != 0));
        let inc = term(n.left) + term(n.top);
        for bin in 0..3u8 {
            let one = mode > bin;
            self.decision(CHROMA_MODE + if bin == 0 { inc } else { 3 }, one);
            if !one {
                break;
            }
        }
    }

    /// The intra mb_type of Table 9-36, on its own in an I slice or as the
    /// suffix at ctxIdxOffset `suffix` in a P or B slice.
    fn intra_type(
        &mut self,
        mode: Option<u8>,
        cbpy: u8,
        cbpc: u8,
        suffix: Option<usize>,
        first: usize,
    ) {
        let Some(mode) = mode else {
            return self.decision(first, false);
        };
        let (pattern, chroma, second, high, low) = match suffix {
            Some(base) => (base + 1, base + 2, base + 2, base + 3, base + 3),
            None => {
                let base = MB_TYPE_I;
                (base + 3, base + 4, base + 5, base + 6, base + 7)
            }
        };
        self.decision(first, true);
        self.terminate(false);
        self.decision(pattern, cbpy != 0);
        self.decision(chroma, cbpc != 0);
        if cbpc != 0 {
            self.decision(second, cbpc == 2);
        }
        self.decision(high, mode >> 1 & 1 == 1);
        self.decision(low, mode & 1 == 1);
    }

    /// The bins of a B slice mb_type (Table 9-37) with their context
    /// selection (clause 9.3.3.1.1.3 and Table 9-39).
    fn b_type(&mut self, bins: &[bool], n: Neighbours<'_>) {
        let term = |m: Option<&Mb>| usize::from(m.is_some_and(|m| !m.direct));
        let inc = term(n.left) + term(n.top);
        for (index, &bin) in bins.iter().enumerate() {
            self.decision(b_type_context(index, bins, inc), bin);
        }
    }

    fn inter(&mut self, inter: &inter::Inter, n: Neighbours<'_>, mb: &mut Mb) -> Result<()> {
        if inter.b {
            let &(len, code) = B_TYPE_BINS
                .get(usize::try_from(inter.b_type()?).map_err(|_| Error::Internal)?)
                .ok_or(Error::Internal)?;
            let mut bins = [false; 7];
            for (index, bin) in bins.iter_mut().enumerate().take(len) {
                *bin = code >> (len - 1 - index) & 1 == 1;
            }
            self.b_type(bins.get(..len).ok_or(Error::Internal)?, n);
            if inter.direct {
                return Ok(());
            }
            for list in 0..2 {
                self.reference_indices(inter, list, n, mb)?;
            }
            for list in 0..2 {
                self.differences(inter, list, n, mb)?;
            }
            return Ok(());
        }
        let bins: &[bool] = match inter.layout {
            Layout::Whole => &[false, false, false],
            Layout::Horizontal => &[false, true, true],
            Layout::Vertical => &[false, true, false],
            Layout::Sub(_) => &[false, false, true],
        };
        let mut second = false;
        for (index, &bin) in bins.iter().enumerate() {
            let context = match index {
                0 => MB_TYPE_P,
                1 => MB_TYPE_P + 1,
                _ => MB_TYPE_P + if second { 3 } else { 2 },
            };
            self.decision(context, bin);
            if index == 1 {
                second = bin;
            }
        }
        if let Layout::Sub(shapes) = inter.layout {
            for shape in shapes {
                let bins: &[bool] = match shape {
                    0 => &[true],
                    1 => &[false, false],
                    2 => &[false, true, true],
                    3 => &[false, true, false],
                    _ => return Err(Error::Internal),
                };
                for (index, &bin) in bins.iter().enumerate() {
                    self.decision(SUB_MB_TYPE_P + index, bin);
                }
            }
        }
        self.reference_indices(inter, 0, n, mb)?;
        self.differences(inter, 0, n, mb)
    }

    /// ref_idx_lX of the partitions of `inter` that predict from `list`,
    /// when the list has more than one active entry.
    fn reference_indices(
        &mut self,
        inter: &inter::Inter,
        list: usize,
        n: Neighbours<'_>,
        mb: &mut Mb,
    ) -> Result<()> {
        if n.active.get(list).is_none_or(|&active| active < 2) {
            return Ok(());
        }
        for part in inter.partitions() {
            if part.lists >> list & 1 == 0 {
                continue;
            }
            let p = part.y / 4 * 4 + part.x / 4;
            let index = *part.refs.get(list).ok_or(Error::Internal)?;
            reference_bins(self, reference_increment(n, mb, p, list), index);
            if index > 0 {
                for b8 in 0..4 {
                    let (x, y) = (b8 % 2 * 8, b8 / 2 * 8);
                    if (part.x..part.x + part.width).contains(&x)
                        && (part.y..part.y + part.height).contains(&y)
                    {
                        mb.refs |= 1 << (4 * list + b8);
                    }
                }
            }
        }
        Ok(())
    }

    /// mvd_lX of the partitions of `inter` that predict from `list`.
    fn differences(
        &mut self,
        inter: &inter::Inter,
        list: usize,
        n: Neighbours<'_>,
        mb: &mut Mb,
    ) -> Result<()> {
        for (part, difference) in inter
            .parts
            .iter()
            .zip(inter.differences(list))
            .take(inter.len)
        {
            if part.lists >> list & 1 == 0 {
                continue;
            }
            let p = part.y / 4 * 4 + part.x / 4;
            for (component, value) in [difference.x, difference.y].into_iter().enumerate() {
                let inc = mvd_increment(mvd_neighbours(n, mb, p, component, list));
                let base = *MVD.get(component).ok_or(Error::Internal)?;
                self.mvd(base, value, inc);
                let abs = u16::try_from(value.unsigned_abs()).map_err(|_| Error::Syntax)?;
                let cells = mb.mvd.get_mut(list).ok_or(Error::Internal)?;
                for y in (part.y / 4)..(part.y + part.height) / 4 {
                    for x in (part.x / 4)..(part.x + part.width) / 4 {
                        let cell = cells.get_mut(y * 4 + x).ok_or(Error::Internal)?;
                        *cell.get_mut(component).ok_or(Error::Internal)? = abs;
                    }
                }
            }
        }
        Ok(())
    }

    fn pattern(&mut self, cbpy: u8, cbpc: u8, n: Neighbours<'_>) {
        let neighbour =
            |m: Option<&Mb>, b8: usize| usize::from(m.is_some_and(|m| m.cbp >> b8 & 1 == 0));
        for b8 in 0..4 {
            let a = if b8 % 2 == 1 {
                usize::from(cbpy >> (b8 - 1) & 1 == 0)
            } else {
                neighbour(n.left, b8 + 1)
            };
            let b = if b8 >= 2 {
                usize::from(cbpy >> (b8 - 2) & 1 == 0)
            } else {
                neighbour(n.top, b8 + 2)
            };
            self.decision(CBP_LUMA + a + 2 * b, cbpy >> b8 & 1 == 1);
        }
        let chroma =
            |m: Option<&Mb>, bin: u8| usize::from(m.is_some_and(|m| !m.skip && (m.cbp >> 4) > bin));
        for bin in 0..2u8 {
            let inc = chroma(n.left, bin) + 2 * chroma(n.top, bin) + 4 * usize::from(bin);
            let one = cbpc > bin;
            self.decision(CBP_CHROMA + inc, one);
            if !one {
                break;
            }
        }
    }

    fn dc_increment(&self, n: Neighbours<'_>, bit: u32, intra: bool) -> usize {
        let term = |m: Option<&Mb>| match m {
            None => usize::from(intra),
            Some(m) => (m.coded >> bit & 1) as usize,
        };
        term(n.left) + 2 * term(n.top)
    }

    fn block_increment(
        &self,
        n: Neighbours<'_>,
        mb: &Mb,
        p: usize,
        width: usize,
        base: u32,
    ) -> usize {
        let term = |m: Option<&Mb>, at: usize| match m {
            None => usize::from(mb.intra),
            Some(m) => (m.coded >> (base + at as u32) & 1) as usize,
        };
        let left = if p % width != 0 {
            term(Some(mb), p - 1)
        } else {
            term(n.left, p + width - 1)
        };
        let top = if p >= width {
            term(Some(mb), p - width)
        } else {
            term(n.top, p + width * (width - 1))
        };
        left + 2 * top
    }
}

/// ctxBlockCatOffset of coeff_abs_level_minus1 of category `cat` (table
/// 9-40).
fn level_offset(cat: usize) -> usize {
    if cat == EIGHT {
        return LEVEL_8X8 - LEVEL;
    }
    usize::from(
        *tables::BLOCK_CAT_OFFSET_COEFF_ABS_LEVEL_MINUS1
            .get(cat)
            .unwrap_or(&0),
    )
}

/// The largest ctxIdxInc of the bins after the first of coeff_abs_level_minus1
/// of category `cat`, less 5 (clause 9.3.3.1.3).
fn level_limit(cat: usize) -> usize {
    if cat == Category::ChromaDc.index() {
        3
    } else {
        4
    }
}

impl<T: Bins> Syntax for T {}

/// The bin strings of B slice mb_type 0 to 21 (Table 9-37) as (length,
/// bins with the first in the highest bit).
const B_TYPE_BINS: [(usize, u8); 22] = [
    (1, 0b0),
    (3, 0b100),
    (3, 0b101),
    (6, 0b11_0000),
    (6, 0b11_0001),
    (6, 0b11_0010),
    (6, 0b11_0011),
    (6, 0b11_0100),
    (6, 0b11_0101),
    (6, 0b11_0110),
    (6, 0b11_0111),
    (6, 0b11_1110),
    (7, 0b111_0000),
    (7, 0b111_0001),
    (7, 0b111_0010),
    (7, 0b111_0011),
    (7, 0b111_0100),
    (7, 0b111_0101),
    (7, 0b111_0110),
    (7, 0b111_0111),
    (7, 0b111_1000),
    (7, 0b111_1001),
];

/// The prefix of the B slice mb_type of an intra macroblock (Table 9-37).
const B_INTRA_PREFIX: [bool; 6] = [true, true, true, true, false, true];

/// The context variable of bin `index` of the B slice mb_type `bins`, with
/// ctxIdxInc `inc` for the first bin.
fn b_type_context(index: usize, bins: &[bool], inc: usize) -> usize {
    MB_TYPE_B
        + match index {
            0 => inc,
            1 => 3,
            2 if bins.get(1).copied().unwrap_or(false) => 4,
            _ => 5,
        }
}

/// The sum of the absolute mvd_lX `component` of the blocks left of and
/// above block `p` of `mb`.
fn mvd_neighbours(n: Neighbours<'_>, mb: &Mb, p: usize, component: usize, list: usize) -> u32 {
    let read = |m: Option<&Mb>, at: usize| {
        m.and_then(|m| m.mvd.get(list))
            .and_then(|cells| cells.get(at))
            .and_then(|c| c.get(component))
            .map_or(0, |&v| u32::from(v))
    };
    let left = if p % 4 != 0 {
        read(Some(mb), p - 1)
    } else {
        read(n.left, p + 3)
    };
    let top = if p >= 4 {
        read(Some(mb), p - 4)
    } else {
        read(n.top, p + 12)
    };
    left + top
}

/// The bins of ref_idx `index` (unary, clause 9.3.2.1) with ctxIdxInc `inc`
/// for the first bin (clause 9.3.3.1.1.6).
fn reference_bins(bins: &mut impl Bins, inc: usize, index: u8) {
    for bin in 0..=index {
        let context = match bin {
            0 => REF_IDX + inc,
            1 => REF_IDX + 4,
            _ => REF_IDX + 5,
        };
        bins.decision(context, bin < index);
    }
}

/// ctxIdxInc of the first bin of ref_idx_lX of the partition whose top-left
/// block is `p`: whether the 8x8 blocks left of and above it predict from
/// `list` with a reference index above 0.
fn reference_increment(n: Neighbours<'_>, mb: &Mb, p: usize, list: usize) -> usize {
    let above_zero = |m: Option<&Mb>, block: usize| {
        let b8 = block / 8 * 2 + block % 4 / 2;
        m.is_some_and(|m| m.refs >> (4 * list + b8) & 1 != 0)
    };
    let left = if p % 4 != 0 {
        above_zero(Some(mb), p - 1)
    } else {
        above_zero(n.left, p + 3)
    };
    let top = if p >= 4 {
        above_zero(Some(mb), p - 4)
    } else {
        above_zero(n.top, p + 12)
    };
    usize::from(left) + 2 * usize::from(top)
}

/// The rate of ref_idx_l0 `index` of the partition whose top-left block is
/// `p`, with the neighbouring macroblocks alone giving its first context.
pub(super) fn reference_rate(contexts: &Contexts, n: Neighbours<'_>, p: usize, index: u8) -> u32 {
    let mut estimate = contexts.estimate();
    reference_bins(
        &mut estimate,
        reference_increment(n, &Mb::default(), p, 0),
        index,
    );
    estimate.rate
}

/// The ctxIdxInc of the first bins of the motion vector difference of a
/// partition whose top-left block is `p`, read from the neighbouring
/// macroblocks alone.
pub(super) fn motion_increments(n: Neighbours<'_>, p: usize, list: usize) -> [usize; 2] {
    let mb = Mb::default();
    [0, 1].map(|component| mvd_increment(mvd_neighbours(n, &mb, p, component, list)))
}

/// ctxIdxInc of the first bin of mvd_l0 from the sum of the neighbouring
/// absolute differences (clause 9.3.3.1.1.7).
fn mvd_increment(sum: u32) -> usize {
    match sum {
        0..3 => 0,
        3..=32 => 1,
        _ => 2,
    }
}

/// The context variable of coded_block_flag for a block of `category` with
/// ctxIdxInc `inc` (clause 9.3.3.1.1.9).
pub(super) fn coded_block(category: Category, inc: usize) -> usize {
    let offset = tables::BLOCK_CAT_OFFSET_CODED_BLOCK_FLAG
        .get(category.index())
        .copied()
        .unwrap_or(0);
    CODED_BLOCK + usize::from(offset) + inc
}

#[cfg(test)]
#[allow(clippy::indexing_slicing, clippy::unwrap_used)]
mod tests {
    use super::*;

    struct Decoder<'a> {
        data: &'a [u8],
        at: usize,
        range: u32,
        offset: u32,
        reads: usize,
        contexts: [u8; CONTEXTS],
    }

    impl<'a> Decoder<'a> {
        fn new(data: &'a [u8], contexts: [u8; CONTEXTS]) -> Self {
            let mut d = Self {
                data,
                at: 0,
                range: 510,
                offset: 0,
                reads: 0,
                contexts,
            };
            for _ in 0..9 {
                d.offset = d.offset << 1 | d.bit();
            }
            d.reads = 0;
            d
        }

        fn bit(&mut self) -> u32 {
            let bit = self
                .data
                .get(self.at / 8)
                .map_or(0, |b| u32::from(b >> (7 - self.at % 8) & 1));
            self.at += 1;
            self.reads += 1;
            bit
        }

        fn renormalize(&mut self) {
            while self.range < 256 {
                self.range <<= 1;
                self.offset = self.offset << 1 | self.bit();
            }
        }

        fn decision(&mut self, context: usize) -> bool {
            let s = usize::from(self.contexts[context]);
            let lps =
                u32::from(tables::RANGE_TAB_LPS_BY_STATE[s << 2 | (self.range >> 6 & 3) as usize]);
            self.range -= lps;
            let bin = if self.offset >= self.range {
                self.offset -= self.range;
                self.range = lps;
                self.contexts[context] = tables::NEXT_STATE[128 + s];
                s & 1 == 0
            } else {
                self.contexts[context] = tables::NEXT_STATE[s];
                s & 1 == 1
            };
            self.renormalize();
            bin
        }

        fn bypass(&mut self) -> bool {
            self.offset = self.offset << 1 | self.bit();
            if self.offset >= self.range {
                self.offset -= self.range;
                true
            } else {
                false
            }
        }

        fn terminate(&mut self) -> bool {
            self.range -= 2;
            if self.offset >= self.range {
                true
            } else {
                self.renormalize();
                false
            }
        }

        fn exp_golomb(&mut self, mut k: u32) -> u32 {
            let mut value = 0;
            while self.bypass() {
                value += 1 << k;
                k += 1;
            }
            while k > 0 {
                k -= 1;
                value += u32::from(self.bypass()) << k;
            }
            value
        }
    }

    #[derive(Clone, Copy, Debug)]
    enum Op {
        Decision(usize, bool),
        Bypass(bool),
        Terminate,
        Golomb(u32, u32),
    }

    #[test]
    fn engine_bins_and_bit_counts_match_the_decoding_engine() {
        let mut state = 0x9e37_79b9u32;
        let mut next = || {
            state ^= state << 13;
            state ^= state >> 17;
            state ^= state << 5;
            state
        };
        for (qp, table) in [(0, 0), (22, 1), (34, 2), (51, 3), (28, 0)] {
            let mut engine = Engine::new(qp, table, usize::MAX).unwrap();
            let contexts = engine.contexts;
            let mut ops = Vec::new();
            for _ in 0..20_000 {
                let r = next();
                let op = match r % 16 {
                    0..=10 => {
                        let context = (r >> 4) as usize % CONTEXTS;
                        Op::Decision(context, (r >> 20) % 8 < (context as u32 % 7) + 1)
                    }
                    11..=13 => Op::Bypass(r >> 8 & 1 == 1),
                    14 => Op::Terminate,
                    _ => Op::Golomb(r >> 8 & 0xfff, (r >> 4) % 4),
                };
                ops.push(op);
            }
            let mut counts = Vec::new();
            for &op in &ops {
                let start = engine.position();
                match op {
                    Op::Decision(c, b) => engine.decision(c, b),
                    Op::Bypass(b) => engine.bypass(b),
                    Op::Terminate => engine.terminate(false),
                    Op::Golomb(v, k) => engine.exp_golomb(v, k),
                }
                counts.push(engine.bits_since(start));
            }
            engine.end_of_slice(true);
            let (data, bins) = engine.finish().unwrap();
            assert!(bins > ops.len());
            let mut decoder = Decoder::new(&data, contexts);
            for (&op, &count) in ops.iter().zip(&counts) {
                let reads = decoder.reads;
                match op {
                    Op::Decision(c, b) => assert_eq!(decoder.decision(c), b),
                    Op::Bypass(b) => assert_eq!(decoder.bypass(), b),
                    Op::Terminate => assert!(!decoder.terminate()),
                    Op::Golomb(v, k) => assert_eq!(decoder.exp_golomb(k), v),
                }
                assert_eq!(decoder.reads - reads, count, "{op:?}");
            }
            assert!(decoder.terminate());
            let stop = decoder.at - 1;
            assert_eq!(data[stop / 8] >> (7 - stop % 8) & 1, 1);
            assert_eq!((stop + 8) / 8, data.len());
            assert!(data[stop / 8] << (stop % 8 + 1) == 0);
        }
    }

    #[test]
    fn rates_are_the_information_of_each_state() {
        let a = (0.01875f64 / 0.5).powf(1.0 / 63.0);
        for state in 0..64 {
            let p = 0.5 * a.powi(state as i32);
            assert_eq!(RATE[2 * state], (-(1.0 - p).log2() * 256.0).round() as u16);
            assert_eq!(RATE[2 * state + 1], (-p.log2() * 256.0).round() as u16);
        }
    }

    #[test]
    fn adapted_rates_predict_the_bits_the_engine_writes() {
        let mut seed = 0x2545_f491u32;
        let mut next = || {
            seed ^= seed << 13;
            seed ^= seed >> 17;
            seed ^= seed << 5;
            seed
        };
        for (qp, table) in [(22, 0), (28, 1), (40, 2)] {
            let mut engine = Engine::new(qp, table, usize::MAX).unwrap();
            let mut tracked = Contexts::new(qp, table).unwrap();
            let mut rate = 0u64;
            for _ in 0..200_000 {
                let r = next();
                let context = (r % 24) as usize * 19;
                let bin = (r >> 8) % 64 < 2 + context as u32 % 61;
                rate += u64::from(tracked.estimate().cost(context, bin));
                tracked.adapt(context, bin);
                engine.decision(context, bin);
                if r >> 20 & 15 == 0 {
                    rate += u64::from(BIT);
                    engine.bypass(r & 1 == 1);
                }
            }
            let written = engine.position() as f64;
            let estimated = rate as f64 / f64::from(BIT);
            assert!(
                (estimated / written - 1.0).abs() < 0.01,
                "{estimated} {written}"
            );
        }
    }

    #[test]
    fn rates_of_blocks_add_up_their_bins_in_adapted_states() {
        let mut seed = 0x9e37_79b9u32;
        let mut next = || {
            seed ^= seed << 13;
            seed ^= seed >> 17;
            seed ^= seed << 5;
            seed
        };
        let mut contexts = Contexts::new(28, 1).unwrap();
        for round in 0..20_000 {
            let category = [
                Category::LumaDc,
                Category::LumaAc,
                Category::Luma,
                Category::ChromaDc,
                Category::ChromaAc,
            ][round % 5];
            let share = next() % 9;
            let block: [i32; 16] = std::array::from_fn(|_| {
                let r = next();
                let size = match r >> 8 & 31 {
                    0 => r >> 16,
                    1 => 250 + (r >> 16) % 10,
                    2..6 => 10 + (r >> 16) % 10,
                    _ => 1 + (r >> 16) % 3,
                };
                if r % 8 >= share {
                    0
                } else {
                    size as i32 * if r >> 7 & 1 == 0 { 1 } else { -1 }
                }
            });
            let skip = usize::from(matches!(category, Category::LumaAc | Category::ChromaAc));
            let scanned = t::scan(&block).unwrap();
            let levels = match category {
                Category::ChromaDc => &scanned[..4],
                _ => &scanned[skip..],
            };
            let inc = round % 4;
            let coded = levels.iter().any(|&level| level != 0);
            let mut fresh = contexts.clone();
            fresh.stale = 0x7f;
            fresh.refresh();
            let mut bins = fresh.estimate();
            bins.decision(coded_block(category, inc), coded);
            coefficient_bins(&mut bins, category, levels);
            let mut whole = contexts.estimate();
            assert_eq!(whole.residual(category, levels, inc), coded);
            assert_eq!(whole.rate, bins.rate, "{round}");
            if category != Category::ChromaDc {
                let index = round % 24;
                let (mut luma, mut chroma) = ([[7; 16]; 16], [[[7; 16]; 4]; 2]);
                let slots = luma.iter_mut().chain(chroma.as_flattened_mut());
                *slots.into_iter().nth(index).unwrap() = block;
                let packed = kernels::pack_macroblock(&luma, &chroma, skip == 1);
                if skip == 1 || index < 16 {
                    for packed in [None, Some(&packed)] {
                        let mut whole = contexts.estimate();
                        whole.packed = packed;
                        let raster = whole.raster(category, index, &block, skip, inc);
                        assert_eq!(raster, Ok(coded));
                        assert_eq!(whole.rate, bins.rate, "{round}");
                    }
                }
            }
            Residual(&mut contexts).residual(category, levels, inc);
            contexts.refresh();
        }
    }

    #[test]
    fn rates_of_8x8_blocks_add_up_their_bins_in_adapted_states() {
        let mut seed = 0x9e37_79b9u32;
        let mut next = || {
            seed ^= seed << 13;
            seed ^= seed >> 17;
            seed ^= seed << 5;
            seed
        };
        let mut contexts = Contexts::new(28, 1).unwrap();
        for round in 0..2000 {
            let last = next() % 64;
            let share = 1 + next() % 8;
            let levels: [i32; 64] = std::array::from_fn(|i| {
                let r = next();
                let size = if r >> 8 & 31 == 0 {
                    r >> 16
                } else {
                    1 + (r >> 16) % 3
                };
                if i as u32 > last || r % 8 >= share {
                    0
                } else {
                    size as i32 * if r >> 7 & 1 == 0 { 1 } else { -1 }
                }
            });
            let mut fresh = contexts.clone();
            fresh.stale = 0x7f;
            fresh.refresh();
            let mut bins = fresh.estimate();
            eight_bins(&mut bins, &levels);
            let want = bins.rate;
            let mut whole = contexts.estimate();
            whole.eight(&levels);
            assert_eq!(whole.rate, want, "{round}");
            Residual(&mut contexts).eight(&levels);
            contexts.refresh();
        }
    }

    /// The encoder of clause 9.3.4 as its flowcharts state it, one output
    /// bit at a time.
    struct Flowchart {
        low: u32,
        range: u32,
        outstanding: usize,
        longest: usize,
        first: bool,
        bits: Vec<bool>,
        contexts: [u8; CONTEXTS],
    }

    impl Flowchart {
        fn put(&mut self, bit: bool) {
            if self.first {
                self.first = false;
            } else {
                self.bits.push(bit);
            }
            self.longest = self.longest.max(self.outstanding);
            for _ in 0..std::mem::take(&mut self.outstanding) {
                self.bits.push(!bit);
            }
        }

        fn renormalize(&mut self) {
            while self.range < 256 {
                if self.low < 256 {
                    self.put(false);
                } else if self.low >= 512 {
                    self.low -= 512;
                    self.put(true);
                } else {
                    self.low -= 256;
                    self.outstanding += 1;
                }
                self.range <<= 1;
                self.low <<= 1;
            }
        }

        fn decision(&mut self, context: usize, bin: bool) {
            let state = self.contexts[context];
            let q = (self.range >> 6 & 3) as usize;
            let lps = u32::from(tables::RANGE_TAB_LPS_BY_STATE[usize::from(state) << 2 | q]);
            self.range -= lps;
            if bin != (state & 1 == 1) {
                self.low += self.range;
                self.range = lps;
            }
            self.contexts[context] = super::next(state, bin);
            self.renormalize();
        }

        fn bypass(&mut self, bin: bool) {
            self.low <<= 1;
            if bin {
                self.low += self.range;
            }
            if self.low >= 1024 {
                self.put(true);
                self.low -= 1024;
            } else if self.low < 512 {
                self.put(false);
            } else {
                self.low -= 512;
                self.outstanding += 1;
            }
        }

        fn terminate(&mut self, end: bool) {
            self.range -= 2;
            if end {
                self.low += self.range;
                self.range = 2;
                self.renormalize();
                self.put(self.low >> 9 & 1 == 1);
                self.bits.push(self.low >> 8 & 1 == 1);
                self.bits.push(true);
            } else {
                self.renormalize();
            }
        }

        fn bytes(&self) -> Vec<u8> {
            self.bits
                .chunks(8)
                .map(|bits| {
                    bits.iter()
                        .enumerate()
                        .fold(0, |byte, (i, &bit)| byte | u8::from(bit) << (7 - i))
                })
                .collect()
        }
    }

    #[test]
    fn engine_bytes_match_the_flowcharts_through_long_runs_of_outstanding_bits() {
        let mut state = 0x6a09_e667u32;
        let mut random = || {
            state ^= state << 13;
            state ^= state >> 17;
            state ^= state << 5;
            state
        };
        let mut longest = 0;
        for round in 0..600 {
            let mut engine = Engine::new(28, round % 4, usize::MAX).unwrap();
            let mut expected = Flowchart {
                low: 0,
                range: 510,
                outstanding: 0,
                longest: 0,
                first: true,
                bits: Vec::new(),
                contexts: engine.contexts,
            };
            for _ in 0..random() % 400 {
                let r = random();
                match r % 16 {
                    0..=8 => {
                        let (context, bin) = ((r >> 4) as usize % 460, r >> 20 & 7 == 0);
                        engine.decision(context, bin);
                        expected.decision(context, bin);
                    }
                    9 => {
                        engine.terminate(false);
                        expected.terminate(false);
                    }
                    10 if round % 2 == 0 => {
                        for _ in 0..r >> 8 & 127 {
                            let bin = expected.low + expected.range / 2 < 512;
                            engine.bypass(bin);
                            expected.bypass(bin);
                        }
                    }
                    _ => {
                        engine.bypass(r >> 8 & 1 == 1);
                        expected.bypass(r >> 8 & 1 == 1);
                    }
                }
            }
            engine.terminate(true);
            expected.terminate(true);
            longest = longest.max(expected.longest);
            assert_eq!(engine.finish().unwrap().0, expected.bytes());
        }
        assert!(longest > 64, "{longest}");
    }

    #[test]
    fn an_exhausted_limit_is_a_typed_refusal() {
        let mut engine = Engine::new(26, 0, 4).unwrap();
        for i in 0..200 {
            engine.bypass(i % 3 == 0);
        }
        assert_eq!(engine.check(), Err(Error::Limit));
        assert_eq!(engine.finish().err(), Some(Error::Limit));
    }
}
