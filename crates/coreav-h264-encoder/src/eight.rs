#![forbid(unsafe_code)]

use super::*;
use crate::transform8 as t8;

/// The levels of each 8x8 luma block of a macroblock, in scanning order.
type Levels = [[i32; 64]; 4];

/// The most levels refined in an 8x8 block, last in scanning order first.
const REFINED: usize = 2;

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

impl Decision<'_> {
    /// Whether coding the levels of an 8x8 block, which leave `gain` less
    /// squared error than none, costs less than leaving them out.
    fn pays(&self, levels: &[i32; 64], gain: i64) -> Result<bool> {
        let rate = self.contexts.eight_rate(levels);
        Ok(self.priced(gain)? > i128::from(t::rate_weight(self.qp)?) * i128::from(rate))
    }

    /// A [`t8::Quant::gain`] in the units of [`Decision::cost`].
    fn priced(&self, gain: i64) -> Result<i128> {
        Ok(i128::from(gain) * i128::from(self.cost(1, 0)?) >> t8::GAIN_SHIFT)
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
        luma.eight = true;
        luma.mode = None;
        let patterns = summarise(luma, &candidate.chroma, false).0;
        if patterns.0 == 0 {
            luma.eight = false;
        }
        let (rate, _) = self.rate(luma, &candidate.chroma, Some(inter), patterns)?;
        let error = i128::from(predicted.error(self.source, 0, 0, 16)?)
            - i128::from(self.luma_error(&candidate.luma)?);
        let weight = i128::from(t::rate_weight(self.qp)?);
        let more = i128::from(self.cost(1, 0)?) * error - self.priced(gains)?
            + weight * (i128::from(rate) - i128::from(candidate.key.rate));
        {
            let four = &candidate.luma.levels;
            let blocks = four.iter().filter(|b| b.iter().any(|&l| l != 0)).count();
            let count = four.iter().flatten().filter(|&&l| l != 0).count();
            let sum: u32 = four.iter().flatten().map(|l| l.unsigned_abs()).sum();
            let quads = four.chunks(4).filter(|q| q.iter().flatten().any(|&l| l != 0)).count();
            let single = four.chunks(4).filter(|q| q.iter().filter(|b| b.iter().any(|&l| l != 0)).count() == 1).count();
            let count8 = levels.iter().flatten().filter(|&&l| l != 0).count();
            println!("{} {} {blocks} {count} {sum} {quads} {single} {count8} {} {} {} {} {}", self.qp, u8::from(self.context.b_slice), more / weight, candidate.key.rate, rate, i128::from(self.cost(1, 0)?) * error / weight, self.priced(gains)? / weight);
        }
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
            self.refine_eight(levels, forward, quant)?;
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
        let patterns = summarise(luma, &candidate.chroma, false).0;
        luma.eight = patterns.0 != 0;
        match admit(luma, &candidate.chroma, Some(inter), self.context) {
            Ok(()) => {}
            Err(Error::Coefficient | Error::Syntax | Error::MacroblockLimit) => return Ok(()),
            Err(error) => return Err(error),
        }
        let (rate, mb) = self.rate(luma, &candidate.chroma, Some(inter), patterns)?;
        let distortion = self.luma_error(luma)? + self.chroma_error(&candidate.chroma)?;
        candidate.key.cost = self.cost(distortion, rate)?;
        candidate.key.rate = rate;
        candidate.state.cabac = mb;
        std::mem::swap(&mut candidate.luma, luma);
        Ok(())
    }

    /// Tries the nearest level, one less and none for the last small levels
    /// of an 8x8 block, and leaves the block out where that costs less.
    fn refine_eight(
        &self,
        levels: &mut [i32; 64],
        forward: &t8::Forward,
        quant: &t8::Quant,
    ) -> Result<()> {
        let weight = i128::from(t::rate_weight(self.qp)?);
        let mut rate = self.contexts.eight_rate(levels);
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
        if !self.pays(levels, gain)? {
            *levels = [0; 64];
        }
        Ok(())
    }
}
