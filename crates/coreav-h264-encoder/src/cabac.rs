#![forbid(unsafe_code)]

use super::*;
use crate::motion::Layout;
use coreav_tables_h264 as tables;

const CONTEXTS: usize = 460;
const SKIP: usize = 11;
const MB_TYPE_I: usize = 3;
const MB_TYPE_P: usize = 14;
const MB_TYPE_P_INTRA: usize = 17;
const SUB_MB_TYPE_P: usize = 21;
const MVD: [usize; 2] = [40, 47];
const QP_DELTA: usize = 60;
const CHROMA_MODE: usize = 64;
const PREVIOUS_MODE: usize = 68;
const REMAINING_MODE: usize = 69;
const CBP_LUMA: usize = 73;
const CBP_CHROMA: usize = 77;
const CODED_BLOCK: usize = 85;
const SIGNIFICANT: usize = 105;
const LAST: usize = 166;
const LEVEL: usize = 227;
const LUMA_DC: u32 = 16;
const CHROMA_DC: u32 = 17;
const CHROMA_AC: u32 = 19;
pub(super) const MAX_MACROBLOCK_BITS: usize = 3200;

#[derive(Clone, Copy, PartialEq, Eq)]
enum Category {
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

/// The arithmetic encoder of clause 9.3.4.2 with its context variables.
pub(super) struct Engine {
    low: u32,
    range: u32,
    outstanding: u32,
    first: bool,
    byte: u32,
    filled: u32,
    bytes: Vec<u8>,
    limit: usize,
    fault: Option<Error>,
    shifts: usize,
    bins: usize,
    contexts: [u8; CONTEXTS],
}

impl Engine {
    /// Initialisation of the context variables (clause 9.3.1.1) for a slice
    /// of QP \`qp\`, with \`table\` 0 for I slices and \`1 + cabac_init_idc\`
    /// otherwise, and of the encoding engine (clause 9.3.4.1).
    pub(super) fn new(qp: u8, table: usize, limit: usize) -> Result<Self> {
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
        Ok(Self {
            low: 0,
            range: 510,
            outstanding: 0,
            first: true,
            byte: 0,
            filled: 0,
            bytes: Vec::new(),
            limit,
            fault: None,
            shifts: 0,
            bins: 0,
            contexts,
        })
    }

    fn fail(&mut self, error: Error) {
        self.fault.get_or_insert(error);
    }

    fn emit(&mut self, bit: u32) {
        if self.fault.is_some() {
            return;
        }
        self.byte = self.byte << 1 | bit;
        self.filled += 1;
        if self.filled == 8 {
            if self.bytes.len() >= self.limit {
                return self.fail(Error::Limit);
            }
            if self.bytes.len() == self.bytes.capacity()
                && self.bytes.try_reserve(self.bytes.len().max(256)).is_err()
            {
                return self.fail(Error::Allocation);
            }
            self.bytes.push(self.byte as u8);
            self.byte = 0;
            self.filled = 0;
        }
    }

    fn put(&mut self, bit: u32) {
        if self.first {
            self.first = false;
        } else {
            self.emit(bit);
        }
        while self.outstanding > 0 && self.fault.is_none() {
            self.emit(1 - bit);
            self.outstanding -= 1;
        }
    }

    fn renormalize(&mut self) {
        while self.range < 256 {
            if self.low < 256 {
                self.put(0);
            } else if self.low >= 512 {
                self.low -= 512;
                self.put(1);
            } else {
                self.low -= 256;
                self.outstanding += 1;
            }
            self.range <<= 1;
            self.low <<= 1;
            self.shifts += 1;
        }
    }

    /// EncodeDecision (clause 9.3.4.2).
    fn decision(&mut self, context: usize, bin: bool) {
        let Some(state) = self.contexts.get_mut(context) else {
            return self.fail(Error::Internal);
        };
        let s = usize::from(*state);
        let q = (self.range >> 6 & 3) as usize;
        let lps = u32::from(*tables::RANGE_TAB_LPS_BY_STATE.get(s << 2 | q).unwrap_or(&2));
        self.range -= lps;
        if bin != (s & 1 == 1) {
            self.low += self.range;
            self.range = lps;
            *state = *tables::NEXT_STATE.get(128 + s).unwrap_or(&0);
        } else {
            *state = *tables::NEXT_STATE.get(s).unwrap_or(&0);
        }
        self.bins += 1;
        self.renormalize();
    }

    /// EncodeBypass (clause 9.3.4.4).
    fn bypass(&mut self, bin: bool) {
        self.low <<= 1;
        if bin {
            self.low += self.range;
        }
        if self.low >= 1024 {
            self.put(1);
            self.low -= 1024;
        } else if self.low < 512 {
            self.put(0);
        } else {
            self.low -= 512;
            self.outstanding += 1;
        }
        self.bins += 1;
        self.shifts += 1;
    }

    /// EncodeTerminate (clause 9.3.4.5), followed by EncodeFlush when \`bin\`
    /// ends the slice.
    fn terminate(&mut self, bin: bool) {
        self.range -= 2;
        self.bins += 1;
        if bin {
            self.low += self.range;
            self.range = 2;
            self.renormalize();
            self.put(self.low >> 9 & 1);
            self.emit(self.low >> 8 & 1);
            self.emit(1);
        } else {
            self.renormalize();
        }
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

    /// The bits a decoder reads for the syntax coded since \`start\`, as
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
        while self.filled != 0 && self.fault.is_none() {
            self.emit(0);
        }
        match self.fault {
            Some(error) => Err(error),
            None => Ok((self.bytes, self.bins)),
        }
    }

    pub(super) fn check(&self) -> Result<()> {
        self.fault.map_or(Ok(()), Err)
    }
}

/// What the context selection of a later macroblock reads from a coded one
/// (clause 9.3.3.1.1).
#[derive(Clone, Copy, Default)]
pub(super) struct Mb {
    skip: bool,
    intra: bool,
    intra4: bool,
    cbp: u8,
    chroma_mode: u8,
    coded: u32,
    mvd: [[u16; 2]; 16],
}

impl Mb {
    pub(super) fn skipped() -> Self {
        Self {
            skip: true,
            ..Self::default()
        }
    }
}

#[derive(Clone, Copy)]
pub(super) struct Neighbours<'a> {
    pub(super) left: Option<&'a Mb>,
    pub(super) top: Option<&'a Mb>,
}

impl Engine {
    /// mb_skip_flag of a P slice macroblock.
    pub(super) fn skip(&mut self, n: Neighbours<'_>, skip: bool) {
        let term = |m: Option<&Mb>| usize::from(m.is_some_and(|m| !m.skip));
        self.decision(SKIP + term(n.left) + term(n.top), skip);
    }

    /// end_of_slice_flag.
    pub(super) fn end_of_slice(&mut self, last: bool) {
        self.terminate(last);
    }

    /// The macroblock_layer of a macroblock that is not skipped.
    pub(super) fn macroblock(
        &mut self,
        luma: &Luma,
        chroma: &Chroma,
        prediction: Option<&inter::Inter>,
        n: Neighbours<'_>,
        p_slice: bool,
        modes_context: MbContext<'_>,
    ) -> Result<Mb> {
        let intra16 = prediction.is_none() && luma.mode.is_some();
        let intra4 = prediction.is_none() && !intra16;
        let (cbpy, cbpc) = patterns(luma, chroma, intra16);
        let mut mb = Mb {
            skip: false,
            intra: prediction.is_none(),
            intra4,
            cbp: cbpy | cbpc << 4,
            chroma_mode: if prediction.is_none() { chroma.mode } else { 0 },
            coded: 0,
            mvd: [[0; 2]; 16],
        };
        match prediction {
            Some(inter) => self.inter(inter, n, &mut mb)?,
            None => {
                let prefix = if p_slice {
                    self.decision(MB_TYPE_P, true);
                    MB_TYPE_P_INTRA
                } else {
                    let term = |m: Option<&Mb>| usize::from(m.is_some_and(|m| !m.intra4));
                    MB_TYPE_I + term(n.left) + term(n.top)
                };
                self.intra_type(luma.mode, cbpy, cbpc, p_slice, prefix);
                if intra4 {
                    let mut modes = [2; 16];
                    for k in 0..16 {
                        let (x, y) = xy(k);
                        let p = y / 4 * 4 + x / 4;
                        let mode = *luma.modes.get(p).ok_or(Error::Internal)?;
                        let predicted =
                            predicted_mode(&modes, modes_context.top, modes_context.left, p);
                        self.decision(PREVIOUS_MODE, mode == predicted);
                        if mode != predicted {
                            let rem = if mode < predicted { mode } else { mode - 1 };
                            for bit in 0..3 {
                                self.decision(REMAINING_MODE, rem >> bit & 1 == 1);
                            }
                        }
                        *modes.get_mut(p).ok_or(Error::Internal)? = mode;
                    }
                }
                let term =
                    |m: Option<&Mb>| usize::from(m.is_some_and(|m| m.intra && m.chroma_mode != 0));
                let inc = term(n.left) + term(n.top);
                for bin in 0..3u8 {
                    let one = chroma.mode > bin;
                    self.decision(CHROMA_MODE + if bin == 0 { inc } else { 3 }, one);
                    if !one {
                        break;
                    }
                }
            }
        }
        if !intra16 {
            self.pattern(cbpy, cbpc, n);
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
            let inc = self.block_increment(n, &mb, p, 4, 0);
            let scanned = t::scan(levels)?;
            let coded = if intra16 {
                self.residual(
                    Category::LumaAc,
                    scanned.get(1..).ok_or(Error::Internal)?,
                    inc,
                )
            } else {
                self.residual(Category::Luma, &scanned, inc)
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
                    let scanned = t::scan(levels)?;
                    if self.residual(
                        Category::ChromaAc,
                        scanned.get(1..).ok_or(Error::Internal)?,
                        inc,
                    ) {
                        mb.coded |= 1 << (base + k as u32);
                    }
                }
            }
        }
        self.check()?;
        Ok(mb)
    }

    fn intra_type(&mut self, mode: Option<u8>, cbpy: u8, cbpc: u8, p_slice: bool, first: usize) {
        let base = if p_slice { MB_TYPE_P_INTRA } else { MB_TYPE_I };
        let Some(mode) = mode else {
            return self.decision(first, false);
        };
        let (pattern, chroma, high, low) = if p_slice {
            (base + 1, base + 2, base + 3, base + 3)
        } else {
            (base + 3, base + 4, base + 6, base + 7)
        };
        self.decision(first, true);
        self.terminate(false);
        self.decision(pattern, cbpy != 0);
        self.decision(chroma, cbpc != 0);
        if cbpc != 0 {
            self.decision(if p_slice { base + 2 } else { base + 5 }, cbpc == 2);
        }
        self.decision(high, mode >> 1 & 1 == 1);
        self.decision(low, mode & 1 == 1);
    }

    fn inter(&mut self, inter: &inter::Inter, n: Neighbours<'_>, mb: &mut Mb) -> Result<()> {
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
        for (part, difference) in inter.parts.iter().zip(inter.differences()).take(inter.len) {
            let p = part.y / 4 * 4 + part.x / 4;
            for (component, value) in [difference.x, difference.y].into_iter().enumerate() {
                let sum = self.mvd_neighbours(n, mb, p, component);
                let inc = match sum {
                    0..3 => 0,
                    3..=32 => 1,
                    _ => 2,
                };
                let base = *MVD.get(component).ok_or(Error::Internal)?;
                self.mvd(base, value, inc);
                let abs = u16::try_from(value.unsigned_abs()).map_err(|_| Error::Syntax)?;
                for y in (part.y / 4)..(part.y + part.height) / 4 {
                    for x in (part.x / 4)..(part.x + part.width) / 4 {
                        let cell = mb.mvd.get_mut(y * 4 + x).ok_or(Error::Internal)?;
                        *cell.get_mut(component).ok_or(Error::Internal)? = abs;
                    }
                }
            }
        }
        Ok(())
    }

    fn mvd_neighbours(&self, n: Neighbours<'_>, mb: &Mb, p: usize, component: usize) -> u32 {
        let read = |m: Option<&Mb>, at: usize| {
            m.and_then(|m| m.mvd.get(at))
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

    fn mvd(&mut self, base: usize, value: i32, inc: usize) {
        let abs = value.unsigned_abs();
        self.decision(base + inc, abs > 0);
        if abs == 0 {
            return;
        }
        let prefix = abs.min(9);
        for bin in 1..prefix {
            self.decision(base + 3 + (bin as usize - 1).min(3), true);
        }
        if prefix < 9 {
            self.decision(base + 3 + (prefix as usize - 1).min(3), false);
        } else {
            self.exp_golomb(abs - 9, 3);
        }
        self.bypass(value < 0);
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

    /// residual_block_cabac of clause 7.3.5.3.3 for the coefficients
    /// \`levels\` in scanning order; returns coded_block_flag.
    fn residual(&mut self, category: Category, levels: &[i32], inc: usize) -> bool {
        let cat = category.index();
        let offset = |table: &[u16; 14]| usize::from(*table.get(cat).unwrap_or(&0));
        let Some(last) = levels.iter().rposition(|&l| l != 0) else {
            self.decision(
                CODED_BLOCK + offset(&tables::BLOCK_CAT_OFFSET_CODED_BLOCK_FLAG) + inc,
                false,
            );
            return false;
        };
        self.decision(
            CODED_BLOCK + offset(&tables::BLOCK_CAT_OFFSET_CODED_BLOCK_FLAG) + inc,
            true,
        );
        let significant = SIGNIFICANT + offset(&tables::BLOCK_CAT_OFFSET_SIGNIFICANT_COEFF_FLAG);
        let final_ = LAST + offset(&tables::BLOCK_CAT_OFFSET_LAST_SIGNIFICANT_COEFF_FLAG);
        for (i, &level) in levels.iter().enumerate().take(levels.len() - 1) {
            let inc = if category == Category::ChromaDc {
                i.min(2)
            } else {
                i
            };
            self.decision(significant + inc, level != 0);
            if level != 0 {
                self.decision(final_ + inc, i == last);
                if i == last {
                    break;
                }
            }
        }
        let base = LEVEL + offset(&tables::BLOCK_CAT_OFFSET_COEFF_ABS_LEVEL_MINUS1);
        let limit = if category == Category::ChromaDc { 3 } else { 4 };
        let (mut ones, mut greater) = (0usize, 0usize);
        for &level in levels.iter().take(last + 1).rev().filter(|&&l| l != 0) {
            let value = level.unsigned_abs() - 1;
            let first = if greater != 0 { 0 } else { (1 + ones).min(4) };
            self.decision(base + first, value > 0);
            if value > 0 {
                let context = base + 5 + greater.min(limit);
                let prefix = value.min(14);
                for _ in 1..prefix {
                    self.decision(context, true);
                }
                if prefix < 14 {
                    self.decision(context, false);
                } else {
                    self.exp_golomb(value - 14, 0);
                }
                greater += 1;
            } else {
                ones += 1;
            }
            self.bypass(level < 0);
        }
        true
    }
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
    fn an_exhausted_limit_is_a_typed_refusal() {
        let mut engine = Engine::new(26, 0, 4).unwrap();
        for i in 0..200 {
            engine.bypass(i % 3 == 0);
        }
        assert_eq!(engine.check(), Err(Error::Limit));
        assert_eq!(engine.finish().err(), Some(Error::Limit));
    }
}
