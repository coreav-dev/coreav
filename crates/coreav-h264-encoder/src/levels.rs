#![forbid(unsafe_code)]

use super::*;

const AC_COORDINATES: usize = 2;
const REFINE_DC: bool = true;

/// The raster positions of a block's coefficients to refine, last in scan
/// order first, as bits of their scan index.
struct Coordinates(u32);

impl Coordinates {
    fn of(levels: &[i32; 16], separate_dc: bool) -> Self {
        let mut wanted = levels.iter().enumerate().fold(0u32, |wanted, (p, level)| {
            let small = level.unsigned_abs().wrapping_sub(1) < 2;
            wanted | u32::from(AC_COORDINATES == 16 || small) << p
        });
        if separate_dc {
            wanted &= !1;
        }
        let mut kept = 0;
        let mut found = 0;
        if wanted != 0 {
            for (i, &p) in t::SCAN.iter().enumerate().rev() {
                if found == AC_COORDINATES {
                    break;
                }
                if wanted & (1 << p) != 0 {
                    kept |= 1 << i;
                    found += 1;
                }
            }
        }
        Self(kept)
    }

    fn is_empty(&self) -> bool {
        self.0 == 0
    }
}

impl Iterator for Coordinates {
    type Item = usize;

    fn next(&mut self) -> Option<usize> {
        let i = 31u32.checked_sub(self.0.leading_zeros())?;
        self.0 &= !(1 << i);
        t::SCAN.get(i as usize).copied()
    }
}

/// The 4x4 blocks of one plane that [`Prediction::changed`] wrote, as bits
/// of their index in the plane.
#[derive(Clone, Copy)]
struct Rewritten {
    plane: usize,
    blocks: u16,
}

impl Rewritten {
    const LUMA: u16 = 0xffff;
    const CHROMA: u16 = 0xf;

    /// Calls `f` with the position and size of each region the blocks
    /// cover: the whole plane, or each block.
    fn each(self, mut f: impl FnMut(usize, usize, usize) -> Result<()>) -> Result<()> {
        let (all, n) = if self.plane == 0 {
            (Self::LUMA, 16)
        } else {
            (Self::CHROMA, 8)
        };
        if self.blocks == all {
            return f(0, 0, n);
        }
        let mut blocks = self.blocks;
        while blocks != 0 {
            let k = blocks.trailing_zeros() as usize;
            blocks &= blocks - 1;
            let (x, y) = if self.plane == 0 {
                xy(k)
            } else {
                (k % 2 * 4, k / 2 * 4)
            };
            f(x, y, 4)?;
        }
        Ok(())
    }

    fn error(self, tile: &Tile, source: &Tile) -> Result<u64> {
        let mut sum = 0;
        self.each(|x, y, n| {
            sum += tile.error(source, x, y, n)?;
            Ok(())
        })?;
        Ok(sum)
    }

    fn copy(self, to: &mut Tile, from: &Tile) -> Result<()> {
        self.each(|x, y, n| to.copy_block(from, x, y, n))
    }
}

/// The [`t::Residual`] of each 4x4 block of a candidate, luma blocks by
/// index and then chroma, once a trial needed it.
pub(super) struct Inverses {
    blocks: [t::Residual; 24],
    known: u32,
}

impl Inverses {
    fn new() -> Self {
        Self {
            blocks: [t::Residual::default(); 24],
            known: 0,
        }
    }

    /// The residual of block `k` of `plane`, whose levels must not have
    /// changed since it was last forgotten.
    fn get(
        &mut self,
        candidate: &Candidate,
        prediction: &Prediction,
        qp: u8,
        plane: usize,
        k: usize,
    ) -> Result<t::Residual> {
        let index = if plane == 0 { k } else { 12 + 4 * plane + k };
        let slot = self.blocks.get_mut(index).ok_or(Error::Internal)?;
        if self.known & (1 << index) == 0 {
            let levels = if plane == 0 {
                candidate.luma.levels.get(k)
            } else {
                candidate
                    .chroma
                    .levels
                    .get(plane - 1)
                    .and_then(|blocks| blocks.get(k))
            }
            .ok_or(Error::Internal)?;
            let quant = if plane == 0 {
                prediction.quant(qp, false)?
            } else {
                prediction.quant(t::chroma_qp(qp), true)?
            };
            *slot = quant.residual(levels)?;
            self.known |= 1 << index;
        }
        Ok(*slot)
    }

    fn forget(&mut self, position: Coefficient) {
        match position {
            Coefficient::Luma(k, _) => self.known &= !(1 << k),
            Coefficient::Chroma(c, k, _) => self.known &= !(1 << (16 + 4 * c + k)),
            Coefficient::LumaDc(_) | Coefficient::ChromaDc(..) => {}
        }
    }
}

/// The blocks of a macroblock whose samples intra 4x4 prediction of block
/// `k` may read.
fn neighbour_blocks(k: usize) -> u16 {
    let (x, y) = xy(k);
    let (bx, by) = (x / 4, y / 4);
    let mut mask = 0;
    if bx > 0 {
        mask |= 1 << order(bx - 1, by);
    }
    if by > 0 {
        mask |= 1 << order(bx, by - 1);
        if bx > 0 {
            mask |= 1 << order(bx - 1, by - 1);
        }
        if bx < 3 {
            mask |= 1 << order(bx + 1, by - 1);
        }
    }
    mask
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum LumaPrediction {
    Inter,
    Four,
    Sixteen,
}

pub(super) struct Prediction {
    luma: Tile,
    chroma: [Tile; 2],
    mode: LumaPrediction,
    available: IntraAvail,
}

impl Prediction {
    pub(super) fn empty() -> Self {
        Self {
            luma: Tile::empty(),
            chroma: [Tile::empty(), Tile::empty()],
            mode: LumaPrediction::Four,
            available: IntraAvail::default(),
        }
    }

    #[cfg(test)]
    fn new(
        candidate: &Candidate,
        base: &Tile,
        cbases: &[Tile; 2],
        available: IntraAvail,
        reference: Option<&Reference>,
        position: (usize, usize),
    ) -> Result<Self> {
        let mut prediction = Self::empty();
        prediction.reset(
            candidate,
            base,
            cbases,
            available,
            [reference.as_slice(), &[]],
            position,
        )?;
        Ok(prediction)
    }

    pub(super) fn reset(
        &mut self,
        candidate: &Candidate,
        base: &Tile,
        cbases: &[Tile; 2],
        available: IntraAvail,
        refs: inter::Refs<'_>,
        (mx, my): (usize, usize),
    ) -> Result<()> {
        self.luma.clone_from(base);
        self.chroma.clone_from(cbases);
        self.mode = LumaPrediction::Four;
        self.available = available;
        if let Some(inter) = &candidate.inter {
            self.mode = LumaPrediction::Inter;
            inter::predict_inter(
                refs,
                inter,
                Some(&mut self.luma),
                Some(&mut self.chroma),
                (mx, my),
            )?;
        } else {
            if let Some(mode) = candidate.luma.mode {
                self.mode = LumaPrediction::Sixteen;
                self.luma.prediction(0, 0, 16, available, mode)?;
            }
            for tile in &mut self.chroma {
                tile.prediction(0, 0, 8, available, candidate.chroma.mode)?;
            }
        }
        Ok(())
    }

    fn quant(&self, qp: u8, chroma: bool) -> Result<&'static t::Quant> {
        match (self.mode == LumaPrediction::Inter, chroma) {
            (true, false) => t::Quant::of(qp),
            (false, false) => t::Quant::intra(qp),
            (true, true) => t::Quant::chroma_inter(qp),
            (false, true) => t::Quant::chroma_intra(qp),
        }
    }

    #[cfg(test)]
    fn luma(&self, candidate: &Candidate, qp: u8, blocks: usize, tile: &mut Tile) -> Result<()> {
        tile.clone_from(&self.luma);
        let quant = self.quant(qp, false)?;
        let dc = if self.mode == LumaPrediction::Sixteen {
            Some(t::luma_dc_scaled(candidate.luma.dc, qp)?)
        } else {
            None
        };
        for (k, levels) in candidate.luma.levels.iter().enumerate().take(blocks) {
            let (x, y) = xy(k);
            if self.mode == LumaPrediction::Four {
                tile.prediction(
                    x,
                    y,
                    4,
                    availability(k, self.available),
                    *candidate
                        .luma
                        .modes
                        .get(y / 4 * 4 + x / 4)
                        .ok_or(Error::Internal)?,
                )?;
            }
            let dc = dc
                .as_ref()
                .map(|values| {
                    values
                        .get(y / 4 * 4 + x / 4)
                        .copied()
                        .ok_or(Error::Internal)
                })
                .transpose()?;
            tile.reconstruct(x, y, levels, quant, dc)?;
        }
        Ok(())
    }

    #[cfg(test)]
    fn chroma(&self, candidate: &Candidate, qp: u8, c: usize, tile: &mut Tile) -> Result<()> {
        tile.clone_from(self.chroma.get(c).ok_or(Error::Internal)?);
        let dc = t::chroma_dc_scaled(*candidate.chroma.dc.get(c).ok_or(Error::Internal)?, qp)?;
        let quant = self.quant(qp, true)?;
        for (k, (levels, dc)) in candidate
            .chroma
            .levels
            .get(c)
            .ok_or(Error::Internal)?
            .iter()
            .zip(dc)
            .enumerate()
        {
            tile.reconstruct(k % 2 * 4, k / 2 * 4, levels, quant, Some(dc))?;
        }
        Ok(())
    }

    /// Writes into `tile` the samples of `candidate` that a change of the
    /// level at `position` can change, and returns the blocks it wrote.
    fn changed(
        &self,
        candidate: &Candidate,
        qp: u8,
        position: Coefficient,
        inverses: &mut Inverses,
        tile: &mut Tile,
    ) -> Result<Rewritten> {
        let (plane, k) = match position {
            Coefficient::LumaDc(_) => {
                let dc = t::luma_dc_scaled(candidate.luma.dc, qp)?;
                let quant = self.quant(qp, false)?;
                for (k, levels) in candidate.luma.levels.iter().enumerate() {
                    let (x, y) = xy(k);
                    let dc = *dc.get(y / 4 * 4 + x / 4).ok_or(Error::Internal)?;
                    tile.copy_block(&self.luma, x, y, 4)?;
                    match inverses.get(candidate, self, qp, 0, k)?.samples(Some(dc)) {
                        Some(samples) => tile.add(x, y, &samples)?,
                        None => tile.reconstruct(x, y, levels, quant, Some(dc))?,
                    }
                }
                return Ok(Rewritten {
                    plane: 0,
                    blocks: Rewritten::LUMA,
                });
            }
            Coefficient::ChromaDc(c, _) => {
                let chroma_qp = t::chroma_qp(qp);
                let dc = t::chroma_dc_scaled(
                    *candidate.chroma.dc.get(c).ok_or(Error::Internal)?,
                    chroma_qp,
                )?;
                let quant = self.quant(chroma_qp, true)?;
                let predicted = self.chroma.get(c).ok_or(Error::Internal)?;
                for (k, (levels, dc)) in candidate
                    .chroma
                    .levels
                    .get(c)
                    .ok_or(Error::Internal)?
                    .iter()
                    .zip(dc)
                    .enumerate()
                {
                    let (x, y) = (k % 2 * 4, k / 2 * 4);
                    tile.copy_block(predicted, x, y, 4)?;
                    match inverses
                        .get(candidate, self, qp, c + 1, k)?
                        .samples(Some(dc))
                    {
                        Some(samples) => tile.add(x, y, &samples)?,
                        None => tile.reconstruct(x, y, levels, quant, Some(dc))?,
                    }
                }
                return Ok(Rewritten {
                    plane: c + 1,
                    blocks: Rewritten::CHROMA,
                });
            }
            Coefficient::Luma(k, _) => (0, k),
            Coefficient::Chroma(c, k, _) => (c + 1, k),
        };
        let mut blocks = 1 << k;
        if plane == 0 && self.mode == LumaPrediction::Four {
            tile.clone_from(&candidate.luma.tile);
            let quant = self.quant(qp, false)?;
            for block in k..16 {
                let (x, y) = xy(block);
                let available = availability(block, self.available);
                if block != k {
                    if blocks & neighbour_blocks(block) == 0 {
                        continue;
                    }
                    let at = Tile::at(x, y);
                    let differs = |index| -> Result<bool> {
                        Ok(tile.0.get(index).ok_or(Error::Internal)?
                            != candidate.luma.tile.0.get(index).ok_or(Error::Internal)?)
                    };
                    let mut dirty = available.top_left && differs(at - STRIDE - 1)?;
                    for p in 0..4 {
                        dirty |= available.top && differs(at - STRIDE + p)?;
                        dirty |= available.top_right && differs(at - STRIDE + 4 + p)?;
                        dirty |= available.left && differs(at - 1 + p * STRIDE)?;
                    }
                    if !dirty {
                        continue;
                    }
                }
                tile.prediction(
                    x,
                    y,
                    4,
                    available,
                    *candidate
                        .luma
                        .modes
                        .get(y / 4 * 4 + x / 4)
                        .ok_or(Error::Internal)?,
                )?;
                let levels = candidate.luma.levels.get(block).ok_or(Error::Internal)?;
                let samples = if block == k {
                    None
                } else {
                    inverses.get(candidate, self, qp, 0, block)?.samples(None)
                };
                match samples {
                    Some(samples) => tile.add(x, y, &samples)?,
                    None => tile.reconstruct(x, y, levels, quant, None)?,
                }
                blocks |= 1 << block;
            }
            return Ok(Rewritten { plane, blocks });
        }
        let (predicted, levels, dc, x, y, qp) = if plane == 0 {
            let (x, y) = xy(k);
            let dc = if self.mode == LumaPrediction::Sixteen {
                Some(
                    *t::luma_dc_scaled(candidate.luma.dc, qp)?
                        .get(y / 4 * 4 + x / 4)
                        .ok_or(Error::Internal)?,
                )
            } else {
                None
            };
            (
                &self.luma,
                candidate.luma.levels.get(k).ok_or(Error::Internal)?,
                dc,
                x,
                y,
                qp,
            )
        } else {
            let c = plane - 1;
            let qp = t::chroma_qp(qp);
            let dc = t::chroma_dc_scaled(*candidate.chroma.dc.get(c).ok_or(Error::Internal)?, qp)?;
            (
                self.chroma.get(c).ok_or(Error::Internal)?,
                candidate
                    .chroma
                    .levels
                    .get(c)
                    .and_then(|blocks| blocks.get(k))
                    .ok_or(Error::Internal)?,
                Some(*dc.get(k).ok_or(Error::Internal)?),
                k % 2 * 4,
                k / 2 * 4,
                qp,
            )
        };
        for row in y..y + 4 {
            let at = Tile::at(x, row);
            tile.0
                .get_mut(at..at + 4)
                .ok_or(Error::Internal)?
                .copy_from_slice(predicted.0.get(at..at + 4).ok_or(Error::Internal)?);
        }
        tile.reconstruct(x, y, levels, self.quant(qp, plane != 0)?, dc)?;
        Ok(Rewritten { plane, blocks })
    }
}

#[derive(Clone, Copy)]
enum Coefficient {
    LumaDc(usize),
    Luma(usize, usize),
    ChromaDc(usize, usize),
    Chroma(usize, usize, usize),
}

#[derive(Clone, Copy)]
pub(super) struct ResidualCosts {
    blocks: [Cost; 27],
    active: u32,
}

pub(super) fn block<'a>(
    luma: &'a Luma,
    chroma: &'a Chroma,
    intra16: bool,
    index: usize,
) -> Result<Block<'a>> {
    Ok(match index {
        0 => Block::Raster {
            levels: &luma.dc,
            skip: 0,
        },
        1..17 => Block::Raster {
            levels: luma.levels.get(index - 1).ok_or(Error::Internal)?,
            skip: usize::from(intra16),
        },
        17..19 => Block::ChromaDc(chroma.dc.get(index - 17).ok_or(Error::Internal)?),
        _ => Block::Raster {
            levels: chroma
                .levels
                .get((index - 19) / 4)
                .and_then(|blocks| blocks.get((index - 19) % 4))
                .ok_or(Error::Internal)?,
            skip: 1,
        },
    })
}

impl ResidualCosts {
    fn layer(luma: &Luma, chroma: &Chroma, intra16: bool) -> Result<Self> {
        let mut costs = Self {
            blocks: [Cost::default(); 27],
            active: 0,
        };
        for index in usize::from(!intra16)..27 {
            let block = block(luma, chroma, intra16, index)?;
            if !block.is_zero() {
                costs.put(index, Cost::new(block)?)?;
            }
        }
        Ok(costs)
    }

    #[cfg(test)]
    fn new(candidate: &Candidate) -> Result<Self> {
        let intra16 = candidate.inter.is_none() && candidate.luma.mode.is_some();
        let mut costs = Self::layer(&candidate.luma, &candidate.chroma, intra16)?;
        if !intra16 {
            costs.update(candidate, Coefficient::LumaDc(0))?;
        }
        Ok(costs)
    }

    #[cfg(test)]
    fn update(&mut self, candidate: &Candidate, position: Coefficient) -> Result<()> {
        let intra16 = candidate.inter.is_none() && candidate.luma.mode.is_some();
        let index = position.index();
        let cost = Cost::new(block(&candidate.luma, &candidate.chroma, intra16, index)?)?;
        self.put(index, cost)
    }

    fn put(&mut self, index: usize, cost: Cost) -> Result<()> {
        *self.blocks.get_mut(index).ok_or(Error::Internal)? = cost;
        let bit = 1u32 << index;
        self.active = (self.active & !bit) | if cost.total == 0 { 0 } else { bit };
        Ok(())
    }

    pub(super) fn patterns(&self, intra16: bool) -> (u8, u8) {
        active_patterns(self.active, intra16)
    }
}

pub(super) struct LayerRate {
    pub(super) bits: usize,
    costs: Option<ResidualCosts>,
}

impl LayerRate {
    pub(super) fn new(bits: usize, costs: Option<ResidualCosts>) -> Self {
        Self { bits, costs }
    }
}

impl Sink for LayerRate {
    #[inline]
    fn u(&mut self, width: u32, _: u64) -> Result<()> {
        self.bits += width as usize;
        Ok(())
    }

    fn len(&self) -> usize {
        self.bits
    }
}

impl LayerSink for LayerRate {
    fn patterns(&mut self, luma: &Luma, chroma: &Chroma, intra16: bool) -> Result<(u8, u8)> {
        if self.costs.is_none() {
            self.costs = Some(ResidualCosts::layer(luma, chroma, intra16)?);
        }
        Ok(self
            .costs
            .as_ref()
            .ok_or(Error::Internal)?
            .patterns(intra16))
    }

    #[inline]
    fn residual(&mut self, index: usize, _: Block<'_>, nc: i32) -> Result<u8> {
        let cost = self
            .costs
            .as_ref()
            .and_then(|costs| costs.blocks.get(index))
            .ok_or(Error::Internal)?;
        self.bits += cost.bits(nc)?;
        Ok(cost.total)
    }
}

impl Coefficient {
    fn index(self) -> usize {
        match self {
            Self::LumaDc(_) => 0,
            Self::Luma(k, _) => 1 + k,
            Self::ChromaDc(c, _) => 17 + c,
            Self::Chroma(c, k, _) => 19 + c * 4 + k,
        }
    }

    fn plane(self) -> usize {
        match self {
            Self::LumaDc(_) | Self::Luma(_, _) => 0,
            Self::ChromaDc(c, _) | Self::Chroma(c, _, _) => c + 1,
        }
    }

    fn at(self, candidate: &mut Candidate) -> Result<&mut i32> {
        match self {
            Self::LumaDc(p) => candidate.luma.dc.get_mut(p),
            Self::Luma(k, p) => candidate.luma.levels.get_mut(k).and_then(|b| b.get_mut(p)),
            Self::ChromaDc(c, p) => candidate.chroma.dc.get_mut(c).and_then(|b| b.get_mut(p)),
            Self::Chroma(c, k, p) => candidate
                .chroma
                .levels
                .get_mut(c)
                .and_then(|b| b.get_mut(k))
                .and_then(|b| b.get_mut(p)),
        }
        .ok_or(Error::Internal)
    }
}

struct Refinement {
    /// The rate of each block, once a trial has needed it.
    rates: [Option<u32>; 27],
    /// The CAVLC TotalCoeff of each block and a bit for each block that has
    /// one.
    totals: [u8; 27],
    active: u32,
    /// The [`layer_bound`] of the candidate, and at least the sum of the
    /// [`level_bound`] of its levels.
    bound: usize,
    levels: usize,
    errors: [u64; 3],
    inverses: Inverses,
}

impl Coefficient {
    fn category(self, intra16: bool) -> cabac::Category {
        match self {
            Self::LumaDc(_) => cabac::Category::LumaDc,
            Self::Luma(..) if intra16 => cabac::Category::LumaAc,
            Self::Luma(..) => cabac::Category::Luma,
            Self::ChromaDc(..) => cabac::Category::ChromaDc,
            Self::Chroma(..) => cabac::Category::ChromaAc,
        }
    }

    /// The bit of the block in [`cabac::Mb::set_coded`], its position in
    /// the raster of its plane's blocks and that raster's width.
    fn coded_bit(self) -> (usize, usize, usize) {
        match self {
            Self::LumaDc(_) => (16, 0, 1),
            Self::Luma(k, _) => {
                let (x, y) = xy(k);
                let p = y / 4 * 4 + x / 4;
                (p, p, 4)
            }
            Self::ChromaDc(c, _) => (17 + c, 0, 1),
            Self::Chroma(c, k, _) => (19 + c * 4 + k, k, 2),
        }
    }
}

impl Candidate {
    pub(super) fn refinable(&self) -> bool {
        if self.inter.as_ref().is_some_and(|i| i.skip) {
            return false;
        }
        AC_COORDINATES == 16
            || self.luma.levels.iter().flatten().any(|&level| level != 0)
            || self
                .chroma
                .levels
                .iter()
                .flatten()
                .flatten()
                .any(|&level| level != 0)
            || self.luma.dc.iter().any(|&level| level != 0)
            || self.chroma.dc.iter().flatten().any(|&level| level != 0)
    }
}

impl Decision<'_> {
    #[cfg(test)]
    pub(super) fn residual_bits(
        &self,
        luma: &Luma,
        chroma: &Chroma,
        inter: Option<&inter::Inter>,
    ) -> Result<usize> {
        let mut counter = Bits::new(usize::MAX);
        if self.context.p_slice {
            counter.ue(self.pending_skip + u32::from(inter.is_some_and(|i| i.skip)))?;
        }
        macroblock(&mut counter, luma, chroma, inter, self.context)?;
        Ok(counter.len)
    }

    fn plane_error(&self, candidate: &Candidate, plane: usize) -> Result<u64> {
        if plane == 0 {
            candidate.luma.tile.error(self.source, 0, 0, 16)
        } else {
            candidate
                .chroma
                .tiles
                .get(plane - 1)
                .ok_or(Error::Internal)?
                .error(
                    self.csources.get(plane - 1).ok_or(Error::Internal)?,
                    0,
                    0,
                    8,
                )
        }
    }

    /// The CABAC rate of the significance map and levels of the block that
    /// holds `position`, from this decision's context states; zero for a
    /// block with no coefficient.
    fn block_rate(&self, candidate: &Candidate, position: Coefficient) -> Result<u32> {
        let intra16 = candidate.inter.is_none() && candidate.luma.mode.is_some();
        let mut estimate = self.contexts.estimate();
        let category = position.category(intra16);
        match block(
            &candidate.luma,
            &candidate.chroma,
            intra16,
            position.index(),
        )? {
            Block::Raster { levels, skip } => {
                let scanned = t::scan(levels)?;
                estimate.coefficients(category, scanned.get(skip..).ok_or(Error::Internal)?);
            }
            Block::ChromaDc(levels) => estimate.coefficients(category, levels),
        }
        Ok(estimate.rate)
    }

    /// The CABAC rate after the block that holds `position` changed from a
    /// block of rate `old` to a block of rate `new`, with the coded block
    /// pattern unchanged: the block's own rate and coded_block_flag, and the
    /// coded_block_flag contexts of the blocks to its right and below.
    fn changed_rate(
        &self,
        candidate: &Candidate,
        position: Coefficient,
        old: u32,
        new: u32,
    ) -> Result<(u32, cabac::Mb)> {
        let before = candidate.state.cabac;
        let mut mb = before;
        let mut rate = i64::from(candidate.key.rate) + i64::from(new) - i64::from(old);
        let (was, is) = (old != 0, new != 0);
        if was != is {
            let intra16 = candidate.inter.is_none() && candidate.luma.mode.is_some();
            let category = position.category(intra16);
            let estimate = self.contexts.estimate();
            let n = self.context.cabac();
            let flag =
                |inc, coded| i64::from(estimate.cost(cabac::coded_block(category, inc), coded));
            let (bit, p, width) = position.coded_bit();
            mb.set_coded(bit, is);
            if width == 1 {
                let inc = estimate.dc_increment(n, bit as u32, before.is_intra());
                rate += flag(inc, is) - flag(inc, was);
            } else {
                let base = (bit - p) as u32;
                let inc = estimate.block_increment(n, &before, p, width, base);
                rate += flag(inc, is) - flag(inc, was);
                let (cbpy, cbpc) = before.patterns();
                let right = (p % width + 1 < width).then_some(p + 1);
                let below = (p + width < width * width).then_some(p + width);
                for j in [right, below].into_iter().flatten() {
                    let signalled = if width == 4 {
                        cbpy & (1 << (j / 8 * 2 + j % 4 / 2)) != 0
                    } else {
                        cbpc == 2
                    };
                    if signalled {
                        let coded = mb.coded(base as usize + j);
                        rate += flag(estimate.block_increment(n, &mb, j, width, base), coded)
                            - flag(estimate.block_increment(n, &before, j, width, base), coded);
                    }
                }
            }
        }
        Ok((u32::try_from(rate).map_err(|_| Error::Internal)?, mb))
    }

    fn coordinate(
        &self,
        candidate: &mut Candidate,
        prediction: &Prediction,
        position: Coefficient,
        nearest: i32,
        refinement: &mut Refinement,
        scratch: &mut Tile,
    ) -> Result<()> {
        crate::kernels::run(
            #[inline(always)]
            move || -> Result<()> {
                if nearest == 0 && *position.at(candidate)? == 0 {
                    return Ok(());
                }
                let plane = position.plane();
                let qp = if plane == 0 {
                    self.qp
                } else {
                    t::chroma_qp(self.qp)
                };
                let weight = t::rate_weight(qp)?;
                let distortion_scale = if plane == 0 { 512 } else { 2048 } * u64::from(cabac::BIT);
                let mut best = distortion_scale
                    * refinement.errors.get(plane).ok_or(Error::Internal)?
                    + weight * u64::from(candidate.key.rate);
                let source = if plane == 0 {
                    self.source
                } else {
                    self.csources.get(plane - 1).ok_or(Error::Internal)?
                };
                let alternatives = [nearest, nearest - nearest.signum(), 0];
                for (index, &level) in alternatives.iter().enumerate() {
                    if level == *position.at(candidate)?
                        || alternatives.iter().take(index).any(|&seen| seen == level)
                    {
                        continue;
                    }
                    let index = position.index();
                    let old_level = *position.at(candidate)?;
                    let old_rate = match *refinement.rates.get(index).ok_or(Error::Internal)? {
                        Some(rate) => rate,
                        None => self.block_rate(candidate, position)?,
                    };
                    let intra16 = candidate.inter.is_none() && candidate.luma.mode.is_some();
                    let patterns = active_patterns(refinement.active, intra16);
                    *position.at(candidate)? = level;
                    let attempt = (|| {
                        let total_count = *refinement.totals.get(index).ok_or(Error::Internal)?
                            - u8::from(old_level != 0)
                            + u8::from(level != 0);
                        #[cfg(test)]
                        assert_eq!(
                            total_count,
                            super::total(block(
                                &candidate.luma,
                                &candidate.chroma,
                                intra16,
                                index
                            )?)
                        );
                        let bit = 1u32 << index;
                        let active =
                            (refinement.active & !bit) | if total_count == 0 { 0 } else { bit };
                        let levels = refinement.levels - level_bound(old_level.unsigned_abs())
                            + level_bound(level.unsigned_abs());
                        let bounded =
                            refinement.bound + levels + active.count_ones() as usize * BLOCK_BOUND
                                <= cabac::MAX_MACROBLOCK_BITS;
                        #[cfg(test)]
                        let written = {
                            let mut writer = Bits::new(usize::MAX);
                            let written = (|| {
                                if self.context.p_slice {
                                    writer.ue(self.pending_skip)?;
                                }
                                macroblock(
                                    &mut writer,
                                    &candidate.luma,
                                    &candidate.chroma,
                                    candidate.inter.as_ref(),
                                    self.context,
                                )
                            })();
                            assert!(!bounded || written.is_ok());
                            writer.len
                        };
                        if !bounded {
                            macroblock(
                                &mut LayerRate::new(0, None),
                                &candidate.luma,
                                &candidate.chroma,
                                candidate.inter.as_ref(),
                                self.context,
                            )?;
                        }
                        let new_rate = self.block_rate(candidate, position)?;
                        let after = active_patterns(active, intra16);
                        let unchanged = patterns == after;
                        let walked = if unchanged {
                            self.changed_rate(candidate, position, old_rate, new_rate)
                        } else {
                            self.rate(
                                &candidate.luma,
                                &candidate.chroma,
                                candidate.inter.as_ref(),
                                after,
                            )
                        };
                        #[cfg(test)]
                        assert_eq!(
                            walked,
                            self.rate(
                                &candidate.luma,
                                &candidate.chroma,
                                candidate.inter.as_ref(),
                                super::patterns(&candidate.luma, &candidate.chroma, intra16),
                            )
                        );
                        let (rate, mb) = walked?;
                        let errors = *refinement.errors.get(plane).ok_or(Error::Internal)?;
                        let tile = if plane == 0 {
                            &candidate.luma.tile
                        } else {
                            candidate
                                .chroma
                                .tiles
                                .get(plane - 1)
                                .ok_or(Error::Internal)?
                        };
                        let rewritten = prediction.changed(
                            candidate,
                            self.qp,
                            position,
                            &mut refinement.inverses,
                            scratch,
                        )?;
                        let old_error = rewritten.error(tile, source)?;
                        let error = rewritten.error(scratch, source)?;
                        let total = errors - old_error + error;
                        let score = distortion_scale * total + weight * u64::from(rate);
                        let counts_of = (total_count, active, levels);
                        #[cfg(test)]
                        let rate = (rate, written);
                        Ok::<_, Error>((score, rate, rewritten, total, (counts_of, mb, new_rate)))
                    })();
                    match attempt {
                        Ok((
                            score,
                            rate,
                            rewritten,
                            error_total,
                            ((total, active, levels), mb, new_rate),
                        )) if score < best => {
                            best = score;
                            #[cfg(test)]
                            let (rate, written) = rate;
                            #[cfg(test)]
                            {
                                candidate.key.bits = written;
                            }
                            *refinement.totals.get_mut(index).ok_or(Error::Internal)? = total;
                            *refinement.rates.get_mut(index).ok_or(Error::Internal)? =
                                Some(new_rate);
                            refinement.inverses.forget(position);
                            refinement.active = active;
                            refinement.levels = levels;
                            candidate.key.rate = rate;
                            candidate.state.cabac = mb;
                            *refinement.errors.get_mut(plane).ok_or(Error::Internal)? = error_total;
                            let tile = if plane == 0 {
                                &mut candidate.luma.tile
                            } else {
                                candidate
                                    .chroma
                                    .tiles
                                    .get_mut(plane - 1)
                                    .ok_or(Error::Internal)?
                            };
                            rewritten.copy(tile, scratch)?;
                            continue;
                        }
                        Ok(_)
                        | Err(Error::Coefficient | Error::Syntax | Error::MacroblockLimit) => {}
                        Err(error) => return Err(error),
                    }
                    *position.at(candidate)? = old_level;
                    *refinement.rates.get_mut(index).ok_or(Error::Internal)? = Some(old_rate);
                }
                Ok(())
            },
        )
    }

    #[cfg(test)]
    fn refined(
        &self,
        mut candidate: Candidate,
        base: &Tile,
        cbases: &[Tile; 2],
        available: IntraAvail,
        reference: Option<&Reference>,
        position: (usize, usize),
    ) -> Result<Candidate> {
        if candidate.refinable() {
            let prediction =
                Prediction::new(&candidate, base, cbases, available, reference, position)?;
            self.refine_levels(&mut candidate, &prediction, &mut Tile::empty())?;
        }
        Ok(candidate)
    }

    /// Refines the levels of `candidate` with rates that add up over its
    /// blocks: the static rates of this decision's context states.
    pub(super) fn refine_levels(
        &self,
        candidate: &mut Candidate,
        prediction: &Prediction,
        scratch: &mut Tile,
    ) -> Result<()> {
        crate::kernels::run(
            #[inline(always)]
            move || -> Result<()> {
                #[cfg(test)]
                assert_eq!(
                    Ok(candidate.key.rate),
                    self.rate(
                        &candidate.luma,
                        &candidate.chroma,
                        candidate.inter.as_ref(),
                        candidate.state.cabac.patterns(),
                    )
                    .map(|(rate, _)| rate)
                );
                let intra16 = candidate.inter.is_none() && candidate.luma.mode.is_some();
                let residuals = Residuals::new(&candidate.luma, &candidate.chroma, intra16)?;
                let header = layer_bound(candidate.inter.as_ref(), self.context.active)?;
                let blocks = residuals.active.count_ones() as usize * BLOCK_BOUND;
                let mut levels = residuals.bound - blocks;
                if header + residuals.bound > cabac::MAX_MACROBLOCK_BITS {
                    levels = 0;
                    for index in usize::from(!intra16)..27 {
                        levels += coded(block(&candidate.luma, &candidate.chroma, intra16, index)?)
                            .iter()
                            .map(|level| level_bound(level.unsigned_abs()))
                            .sum::<usize>();
                    }
                }
                let mut refinement = Refinement {
                    rates: [None; 27],
                    inverses: Inverses::new(),
                    totals: residuals.totals,
                    active: residuals.active,
                    bound: header,
                    levels,
                    errors: [
                        self.plane_error(candidate, 0)?,
                        self.plane_error(candidate, 1)?,
                        self.plane_error(candidate, 2)?,
                    ],
                };
                let mut forwards = [None; 16];
                if REFINE_DC && prediction.mode == LumaPrediction::Sixteen {
                    let mut sums = [0; 16];
                    for (k, slot) in forwards.iter_mut().enumerate() {
                        let (x, y) = xy(k);
                        let forward = prediction.luma.forward(self.source, x, y)?;
                        *sums.get_mut(y / 4 * 4 + x / 4).ok_or(Error::Internal)? = forward.dc();
                        *slot = Some(forward);
                    }
                    let nearest = t::luma_dc_nearest(sums, self.qp)?;
                    for &p in t::SCAN.iter().rev() {
                        self.coordinate(
                            candidate,
                            prediction,
                            Coefficient::LumaDc(p),
                            *nearest.get(p).ok_or(Error::Internal)?,
                            &mut refinement,
                            scratch,
                        )?;
                    }
                }
                if AC_COORDINATES != 0 {
                    let quant = prediction.quant(self.qp, false)?;
                    for (k, forward) in forwards.iter().enumerate() {
                        let separate_dc = prediction.mode == LumaPrediction::Sixteen;
                        let coordinates = Coordinates::of(
                            candidate.luma.levels.get(k).ok_or(Error::Internal)?,
                            separate_dc,
                        );
                        if coordinates.is_empty() {
                            continue;
                        }
                        let (x, y) = xy(k);
                        let coefficients = if let Some(forward) = forward {
                            *forward
                        } else if prediction.mode == LumaPrediction::Four {
                            scratch.clone_from(&candidate.luma.tile);
                            scratch.prediction(
                                x,
                                y,
                                4,
                                availability(k, prediction.available),
                                *candidate
                                    .luma
                                    .modes
                                    .get(y / 4 * 4 + x / 4)
                                    .ok_or(Error::Internal)?,
                            )?;
                            scratch.forward(self.source, x, y)?
                        } else {
                            prediction.luma.forward(self.source, x, y)?
                        };
                        for p in coordinates {
                            self.coordinate(
                                candidate,
                                prediction,
                                Coefficient::Luma(k, p),
                                quant.nearest_level(&coefficients, p)?,
                                &mut refinement,
                                scratch,
                            )?;
                        }
                    }
                }
                let qp = t::chroma_qp(self.qp);
                let quant = prediction.quant(qp, true)?;
                for c in 0..2 {
                    let tile = prediction.chroma.get(c).ok_or(Error::Internal)?;
                    let source = self.csources.get(c).ok_or(Error::Internal)?;
                    let mut forwards = [None; 4];
                    if REFINE_DC {
                        let mut sums = [0; 4];
                        for (k, (sum, slot)) in sums.iter_mut().zip(&mut forwards).enumerate() {
                            let forward = tile.forward(source, k % 2 * 4, k / 2 * 4)?;
                            *sum = forward.dc();
                            *slot = Some(forward);
                        }
                        let nearest = t::chroma_dc_nearest(sums, qp)?;
                        for (p, &level) in nearest.iter().enumerate().rev() {
                            self.coordinate(
                                candidate,
                                prediction,
                                Coefficient::ChromaDc(c, p),
                                level,
                                &mut refinement,
                                scratch,
                            )?;
                        }
                    }
                    if AC_COORDINATES != 0 {
                        for (k, forward) in forwards.iter().enumerate() {
                            let coordinates = Coordinates::of(
                                candidate
                                    .chroma
                                    .levels
                                    .get(c)
                                    .and_then(|blocks| blocks.get(k))
                                    .ok_or(Error::Internal)?,
                                true,
                            );
                            if coordinates.is_empty() {
                                continue;
                            }
                            let coefficients = match forward {
                                Some(forward) => *forward,
                                None => tile.forward(source, k % 2 * 4, k / 2 * 4)?,
                            };
                            for p in coordinates {
                                self.coordinate(
                                    candidate,
                                    prediction,
                                    Coefficient::Chroma(c, k, p),
                                    quant.nearest_level(&coefficients, p)?,
                                    &mut refinement,
                                    scratch,
                                )?;
                            }
                        }
                    }
                }
                candidate.key.cost =
                    self.cost(refinement.errors.iter().sum(), candidate.key.rate)?;
                candidate.state.counts = [[0; 16]; 3];
                for (index, &total) in refinement.totals.iter().enumerate() {
                    if let Some(count) = count_slot(&mut candidate.state.counts, index) {
                        *count = total;
                    }
                }
                Ok(())
            },
        )
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::indexing_slicing)]
mod tests {
    use super::*;

    fn luma_tile(prediction: &Prediction, candidate: &Candidate, qp: u8) -> Tile {
        let mut tile = Tile::empty();
        prediction.luma(candidate, qp, 16, &mut tile).unwrap();
        tile
    }

    fn chroma_tile(prediction: &Prediction, candidate: &Candidate, qp: u8, c: usize) -> Tile {
        let mut tile = Tile::empty();
        prediction.chroma(candidate, qp, c, &mut tile).unwrap();
        tile
    }

    #[test]
    fn coordinates_are_the_last_small_levels_in_scan_order() {
        let mut state = 0x2545_f491_4f6c_dd1du64;
        for _ in 0..20_000 {
            let levels: [i32; 16] = std::array::from_fn(|_| {
                state ^= state << 13;
                state ^= state >> 7;
                state ^= state << 17;
                (state % 7) as i32 - 3
            });
            for separate_dc in [false, true] {
                let expected: Vec<usize> = t::SCAN
                    .into_iter()
                    .rev()
                    .filter(|&p| {
                        (!separate_dc || p != 0)
                            && (AC_COORDINATES == 16 || (1..=2).contains(&levels[p].unsigned_abs()))
                    })
                    .take(AC_COORDINATES)
                    .collect();
                let coordinates = Coordinates::of(&levels, separate_dc);
                assert_eq!(coordinates.is_empty(), expected.is_empty());
                assert_eq!(coordinates.collect::<Vec<_>>(), expected, "{levels:?}");
            }
        }
    }

    #[test]
    fn cached_macroblock_cost_tracks_pattern_and_neighbour_context_changes() {
        let mut source = Tile::empty();
        for y in 0..16 {
            for x in 0..16 {
                source.0[Tile::at(x, y)] = (x * 17 + y * 29) as u8;
            }
        }
        let base = Tile::empty();
        let cbases = [base.clone(), base.clone()];
        let available = IntraAvail {
            top: false,
            left: false,
            top_left: false,
            top_right: false,
        };
        for four in [false, true] {
            let luma = if four {
                intra4(&base, &source, available, 28, None, None, Trials::Shortlist)
                    .unwrap()
                    .1
            } else {
                intra16(&base, &source, available, 2, 28).unwrap()
            };
            let chroma = chroma(&cbases, &cbases, available, 0, 28).unwrap();
            let empty_decision = Decision {
                source: &source,
                csources: &cbases,
                context: MbContext {
                    top: None,
                    left: None,
                    p_slice: true,
                    b_slice: false,
                    active: [1, 0],
                },
                contexts: &cabac::Contexts::new(28, 1).unwrap(),
                qp: 28,
                compact: false,
                pending_skip: 7,
            };
            let mut candidate = empty_decision
                .candidate(luma, chroma, None, if four { 4 } else { 2 })
                .unwrap();
            let mut costs = ResidualCosts::new(&candidate).unwrap();
            let mut positions = Vec::new();
            if !four {
                positions.push(Coefficient::LumaDc(0));
            }
            for k in 0..16 {
                positions.push(Coefficient::Luma(k, 1));
            }
            for c in 0..2 {
                positions.push(Coefficient::ChromaDc(c, 0));
                for k in 0..4 {
                    positions.push(Coefficient::Chroma(c, k, 1));
                }
            }
            for position in positions {
                for value in [0, 1, -1, 3] {
                    *position.at(&mut candidate).unwrap() = value;
                    costs.update(&candidate, position).unwrap();
                    for count in [0, 1, 2, 4, 8, 16] {
                        let neighbour = Neighbour {
                            counts: [[count; 16]; 3],
                            ..Neighbour::default()
                        };
                        let context = MbContext {
                            top: Some(&neighbour),
                            left: Some(&neighbour),
                            p_slice: true,
                            b_slice: false,
                            active: [1, 0],
                        };
                        let mut written = Bits::new(usize::MAX);
                        let written_state = macroblock(
                            &mut written,
                            &candidate.luma,
                            &candidate.chroma,
                            None,
                            context,
                        )
                        .unwrap();
                        for cached in [None, Some(costs)] {
                            let mut rate = LayerRate::new(0, cached);
                            let rate_state = macroblock(
                                &mut rate,
                                &candidate.luma,
                                &candidate.chroma,
                                None,
                                context,
                            )
                            .unwrap();
                            assert_eq!(written.len, rate.bits);
                            assert_eq!(written_state.counts, rate_state.counts);
                        }
                        assert_eq!(
                            costs.patterns(!four),
                            patterns(&candidate.luma, &candidate.chroma, false)
                        );
                    }
                }
            }
        }
    }

    #[test]
    fn replay_preserves_seed_and_level_search_keeps_modes_and_improves_exact_plane_objective() {
        let base = Tile::empty();
        let cbases = [base.clone(), base.clone()];
        let mut csources = cbases.clone();
        for (c, source) in csources.iter_mut().enumerate() {
            for y in 0..8 {
                for x in 0..8 {
                    source.0[Tile::at(x, y)] = (96 + c * 48 + (x * 5 + y * 9) % 31) as u8;
                }
            }
        }
        let available = IntraAvail {
            top: false,
            left: false,
            top_left: false,
            top_right: false,
        };
        let mut changed = false;
        let mut changed_chroma = false;
        for qp in [10, 22, 28, 40, 51] {
            let mut source = base.clone();
            for y in 0..16 {
                for x in 0..16 {
                    source.0[Tile::at(x, y)] = (128 + ((x * 5 + y * 9) % 31) as i32 - 15) as u8;
                }
            }
            let decision = Decision {
                source: &source,
                csources: &csources,
                context: MbContext {
                    top: None,
                    left: None,
                    p_slice: false,
                    b_slice: false,
                    active: [1, 0],
                },
                contexts: &cabac::Contexts::new(qp, 1).unwrap(),
                qp,
                compact: false,
                pending_skip: 0,
            };
            for four in [false, true] {
                let luma = if four {
                    intra4(&base, &source, available, qp, None, None, Trials::Shortlist)
                        .unwrap()
                        .1
                } else {
                    intra16(&base, &source, available, 2, qp).unwrap()
                };
                let chroma = chroma(&cbases, &csources, available, 0, t::chroma_qp(qp)).unwrap();
                let seed = decision
                    .candidate(luma, chroma, None, if four { 4 } else { 2 })
                    .unwrap();
                let prediction =
                    Prediction::new(&seed, &base, &cbases, available, None, (0, 0)).unwrap();
                assert_eq!(
                    luma_tile(&prediction, &seed, qp)
                        .error(&seed.luma.tile, 0, 0, 16)
                        .unwrap(),
                    0
                );
                for c in 0..2 {
                    assert_eq!(
                        chroma_tile(&prediction, &seed, t::chroma_qp(qp), c)
                            .error(&seed.chroma.tiles[c], 0, 0, 8)
                            .unwrap(),
                        0
                    );
                }
                let mut positions = Vec::new();
                if !four {
                    positions.push(Coefficient::LumaDc(0));
                }
                for k in 0..16 {
                    positions.push(Coefficient::Luma(k, 15));
                }
                for c in 0..2 {
                    positions.push(Coefficient::ChromaDc(c, 0));
                    for k in 0..4 {
                        positions.push(Coefficient::Chroma(c, k, 15));
                    }
                }
                for position in positions {
                    let mut trial = seed.clone();
                    *position.at(&mut trial).unwrap() += 1;
                    let full = if position.plane() == 0 {
                        luma_tile(&prediction, &trial, qp)
                    } else {
                        chroma_tile(&prediction, &trial, t::chroma_qp(qp), position.plane() - 1)
                    };
                    let mut partial = if position.plane() == 0 {
                        trial.luma.tile.clone()
                    } else {
                        trial.chroma.tiles[position.plane() - 1].clone()
                    };
                    let mut changed = Tile::empty();
                    prediction
                        .changed(&trial, qp, position, &mut Inverses::new(), &mut changed)
                        .unwrap()
                        .copy(&mut partial, &changed)
                        .unwrap();
                    assert_eq!(full.0, partial.0);
                }
                let objective = |candidate: &Candidate| {
                    let rate = decision
                        .rate(
                            &candidate.luma,
                            &candidate.chroma,
                            candidate.inter.as_ref(),
                            candidate.state.cabac.patterns(),
                        )
                        .unwrap()
                        .0;
                    let y = t::rate_weight(qp).unwrap();
                    let c = t::rate_weight(t::chroma_qp(qp)).unwrap();
                    512 * u64::from(cabac::BIT)
                        * (decision.plane_error(candidate, 0).unwrap() * c
                            + 4 * (decision.plane_error(candidate, 1).unwrap()
                                + decision.plane_error(candidate, 2).unwrap())
                                * y)
                        + u64::from(rate) * y * c
                };
                let before = objective(&seed);
                let result = decision
                    .refined(seed.clone(), &base, &cbases, available, None, (0, 0))
                    .unwrap();
                let after = objective(&result);
                assert!(after <= before, "QP={qp} four={four}");
                assert_eq!(result.luma.mode, seed.luma.mode);
                assert_eq!(result.luma.modes, seed.luma.modes);
                assert_eq!(result.chroma.mode, seed.chroma.mode);
                assert_eq!(
                    result.key.bits,
                    decision
                        .residual_bits(&result.luma, &result.chroma, None)
                        .unwrap()
                );
                let distortion: u64 = (0..3)
                    .map(|plane| decision.plane_error(&result, plane).unwrap())
                    .sum();
                assert_eq!(
                    result.key.cost,
                    decision.cost(distortion, result.key.rate).unwrap()
                );
                assert!(result.inter.is_none());
                let prediction =
                    Prediction::new(&result, &base, &cbases, available, None, (0, 0)).unwrap();
                assert_eq!(
                    luma_tile(&prediction, &result, qp)
                        .error(&result.luma.tile, 0, 0, 16)
                        .unwrap(),
                    0
                );
                changed |= result.luma.levels != seed.luma.levels || result.luma.dc != seed.luma.dc;
                changed_chroma |= result.chroma.levels != seed.chroma.levels
                    || result.chroma.dc != seed.chroma.dc;
            }
        }
        assert!(changed);
        assert!(changed_chroma);
    }
}
