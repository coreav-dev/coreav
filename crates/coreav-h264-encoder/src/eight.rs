#![forbid(unsafe_code)]

use super::*;
use crate::transform8 as t8;

/// The levels of each 8x8 luma block of a macroblock, in scanning order.
type Levels = [[i32; 64]; 4];

/// The most levels refined in an 8x8 block, last in scanning order first.
const REFINED: usize = 2;

/// Up to `FEW` coded 4x4 blocks with `DENSE` levels each on average hardly
/// ever cost less with the 8x8 transform.
const FEW: u32 = 4;
const DENSE: u32 = 4;

/// What the trial of the 8x8 transform reuses from macroblock to macroblock.
pub(super) struct Eight {
    luma: Luma,
    levels: Levels,
    forwards: [t8::Forward; 4],
}

impl Eight {
    pub(super) fn new() -> Self {
        Self {
            luma: Luma::empty(),
            levels: [[0; 64]; 4],
            forwards: [t8::Forward::zero(); 4],
        }
    }
}

/// The levels in scanning order of the 8x8 block `b`, which `levels` keeps
/// in four 4x4 blocks the way clause 7.3.5.3.2 interleaves them for CAVLC.
pub(super) fn gather(levels: &[[i32; 16]; 16], b: usize) -> Result<[i32; 64]> {
    let mut out = [0; 64];
    for (k, block) in levels.iter().skip(4 * b).take(4).enumerate() {
        for (out, level) in out.iter_mut().skip(k).step_by(4).zip(t::scan(block)?) {
            *out = level;
        }
    }
    Ok(out)
}

fn scatter(levels: &[i32; 64], blocks: &mut [[i32; 16]]) -> Result<()> {
    for (k, block) in blocks.iter_mut().enumerate() {
        for (&level, p) in levels.iter().skip(k).step_by(4).zip(t::SCAN) {
            *block.get_mut(p).ok_or(Error::Internal)? = level;
        }
    }
    Ok(())
}

/// The 8x8 blocks with levels, as CodedBlockPatternLuma.
fn pattern(levels: &Levels) -> u8 {
    levels.iter().enumerate().fold(0, |pattern, (b, levels)| {
        pattern | u8::from(levels.iter().any(|&level| level != 0)) << b
    })
}

impl Decision<'_> {
    /// Whether coding the levels of an 8x8 block, which leave `gain` less
    /// squared error than none, costs less than leaving them out.
    fn pays(&self, levels: &[i32; 64], gain: i64) -> Result<bool> {
        let rate = self.contexts.eight_rate(levels);
        Ok(self.priced(gain)? > i128::from(t::rate_weight(self.qp)?) * i128::from(rate))
    }

    /// A [`t8::Quant::gain`] in the units of [`Decision::cost`].
    fn priced(&self, gain: i64) -> Result<i128> {
        Ok((i128::from(gain) * i128::from(self.cost(1, 0)?)) >> t8::GAIN_SHIFT)
    }

    /// Codes the luma of the inter macroblock `candidate`, predicted from
    /// `predicted`, with the 8x8 transform where that costs less than its
    /// 4x4 levels do, and refines the 8x8 levels. The choice compares levels
    /// that are not refined yet, and takes the error of the 8x8 ones from
    /// their coefficients, so that a macroblock that keeps the 4x4 transform
    /// needs no inverse transform.
    pub(super) fn eight(
        &self,
        candidate: &mut Candidate,
        predicted: &Tile,
        eight: &mut Eight,
    ) -> Result<()> {
        let Some(inter) = candidate.inter.as_ref() else {
            return Ok(());
        };
        if !self.context.eight
            || !inter.sizes_transform()
            || candidate.state.cabac.patterns().0 == 0
        {
            return Ok(());
        }
        let four = &candidate.luma.levels;
        let (mut blocks, mut coded) = (0, 0);
        for block in four {
            let levels = block
                .iter()
                .map(|&level| u32::from(level != 0))
                .sum::<u32>();
            blocks += u32::from(levels != 0);
            coded += levels;
        }
        if blocks <= FEW && coded >= DENSE * blocks {
            return Ok(());
        }
        let Eight {
            luma,
            levels,
            forwards,
        } = eight;
        let quant = t8::Quant::of(self.qp)?;
        let mut gains = 0;
        for (b, ((levels, forward), blocks)) in levels
            .iter_mut()
            .zip(forwards.iter_mut())
            .zip(luma.levels.chunks_exact_mut(4))
            .enumerate()
        {
            let at = Tile::at(b % 2 * 8, b / 2 * 8);
            *forward = t8::forward(&self.source.0, &predicted.0, at, STRIDE)?;
            let coded = quant.coded(forward);
            let mut gain = 0;
            *levels = [0; 64];
            if coded != 0 {
                for (level, &p) in levels.iter_mut().zip(&*t8::SCAN) {
                    if coded >> p & 1 != 0 {
                        *level = quant.level(forward, p)?;
                        gain += quant.gain(forward, p, *level)?;
                    }
                }
                if self.pays(levels, gain)? {
                    gains += gain;
                } else {
                    *levels = [0; 64];
                }
            }
            scatter(levels, blocks)?;
        }
        let error = i128::from(predicted.error(self.source, 0, 0, 16)?)
            - i128::from(self.luma_error(&candidate.luma)?);
        let weight = i128::from(t::rate_weight(self.qp)?);
        let worse = i128::from(self.cost(1, 0)?) * error - self.priced(gains)?;
        luma.eight = true;
        luma.mode = None;
        let chroma = candidate.state.cabac.patterns().1;
        let patterns = (pattern(levels), chroma);
        if patterns.0 == 0 {
            luma.eight = false;
        }
        let (mut rate, mut mb) = self.rate(luma, &candidate.chroma, Some(inter), patterns)?;
        let more = worse + weight * (i128::from(rate) - i128::from(candidate.key.rate));
        if more >= 0 {
            return Ok(());
        }
        luma.modes = [2; 16];
        luma.dc = [0; 16];
        luma.tile.clone_from(predicted);
        for (b, ((levels, forward), blocks)) in levels
            .iter_mut()
            .zip(forwards.iter())
            .zip(luma.levels.chunks_exact_mut(4))
            .enumerate()
        {
            if levels.iter().all(|&level| level == 0) {
                continue;
            }
            let (before, after) = self.refine_eight(levels, forward, quant)?;
            rate = (rate + after).wrapping_sub(before);
            scatter(levels, blocks)?;
            let mut placed = [0; 64];
            for (&level, &p) in levels.iter().zip(&*t8::SCAN) {
                *placed.get_mut(p).ok_or(Error::Internal)? = level;
            }
            match quant.residual(&placed) {
                Ok(residual) => luma.tile.add8(b % 2 * 8, b / 2 * 8, &residual)?,
                Err(Error::Coefficient) => return Ok(()),
                Err(error) => return Err(error),
            }
        }
        let refined = (pattern(levels), chroma);
        luma.eight = refined.0 != 0;
        match admit(luma, &candidate.chroma, Some(inter), self.context) {
            Ok(()) => {}
            Err(Error::Coefficient | Error::Syntax | Error::MacroblockLimit) => return Ok(()),
            Err(error) => return Err(error),
        }
        // The levels of a block add their own rate to the rest of the
        // macroblock's, which changes only with the coded block pattern.
        if refined != patterns {
            (rate, mb) = self.rate(luma, &candidate.chroma, Some(inter), refined)?;
        }
        let distortion = self.luma_error(luma)? + self.chroma_error(&candidate.chroma)?;
        candidate.key.cost = self.cost(distortion, rate)?;
        candidate.key.rate = rate;
        candidate.state.cabac = mb;
        std::mem::swap(&mut candidate.luma, luma);
        Ok(())
    }

    /// Tries the nearest level, one less and none for the last small levels
    /// of an 8x8 block, and leaves the block out where that costs less.
    /// Returns the rate of the levels before and after.
    fn refine_eight(
        &self,
        levels: &mut [i32; 64],
        forward: &t8::Forward,
        quant: &t8::Quant,
    ) -> Result<(u32, u32)> {
        let weight = i128::from(t::rate_weight(self.qp)?);
        let before = self.contexts.eight_rate(levels);
        let mut rate = before;
        let mut found = 0;
        for i in (0..64).rev() {
            if found == REFINED {
                break;
            }
            let level = *levels.get(i).ok_or(Error::Internal)?;
            if !(1..=2).contains(&level.unsigned_abs()) {
                continue;
            }
            found += 1;
            let p = *t8::SCAN.get(i).ok_or(Error::Internal)?;
            let nearest = quant.nearest_level(forward, p)?;
            let mut kept = level;
            for level in [nearest, nearest - nearest.signum(), 0] {
                if level == kept {
                    continue;
                }
                *levels.get_mut(i).ok_or(Error::Internal)? = level;
                let tried = self.contexts.eight_rate(levels);
                let gain = quant.gain(forward, p, level)? - quant.gain(forward, p, kept)?;
                if self.priced(gain)? > weight * (i128::from(tried) - i128::from(rate)) {
                    kept = level;
                    rate = tried;
                } else {
                    *levels.get_mut(i).ok_or(Error::Internal)? = kept;
                }
            }
        }
        let mut gain = 0;
        for (&level, &p) in levels.iter().zip(&*t8::SCAN) {
            if level != 0 {
                gain += quant.gain(forward, p, level)?;
            }
        }
        if self.priced(gain)? <= weight * i128::from(rate) {
            *levels = [0; 64];
            rate = 0;
        }
        Ok((before, rate))
    }
}
