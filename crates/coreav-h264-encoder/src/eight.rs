#![forbid(unsafe_code)]

use super::*;
use crate::transform8 as t8;

/// The levels of an 8x8 luma block in scanning order.
#[derive(Clone, Copy)]
struct Block {
    levels: [i32; 64],
    /// The bits of the levels that are not 0.
    coded: u64,
}

impl Block {
    const EMPTY: Self = Self {
        levels: [0; 64],
        coded: 0,
    };

    fn set(&mut self, i: usize, level: i32) -> Result<()> {
        *self.levels.get_mut(i).ok_or(Error::Internal)? = level;
        self.coded = self.coded & !(1 << i) | u64::from(level != 0) << i;
        Ok(())
    }

    /// The levels that are not 0 and their places in scanning order.
    fn iter(&self) -> impl Iterator<Item = (usize, i32)> + '_ {
        t8::bits(self.coded).map(|i| (i, self.levels.get(i).copied().unwrap_or(0)))
    }
}

/// The most levels refined in an 8x8 block, last in scanning order first.
const REFINED: usize = 2;

/// Up to `FEW` coded 4x4 blocks with `DENSE` levels each on average hardly
/// ever cost less with the 8x8 transform.
const FEW: u32 = 4;
const DENSE: u32 = 4;

/// What the trial of the 8x8 transform reuses from macroblock to macroblock.
pub(super) struct Eight {
    luma: Luma,
    blocks: [Block; 4],
    forwards: [t8::Forward; 4],
}

impl Eight {
    pub(super) fn new() -> Self {
        Self {
            luma: Luma::empty(),
            blocks: [Block::EMPTY; 4],
            forwards: [t8::Forward::zero(); 4],
        }
    }
}

/// Where four 4x4 blocks in a row keep each level of an 8x8 block in
/// scanning order, the way clause 7.3.5.3.2 interleaves them for CAVLC.
const PLACES: [u8; 64] = {
    let mut places = [0; 64];
    let mut i = 0;
    while i < 64 {
        #[allow(clippy::indexing_slicing)]
        {
            places[i] = (i % 4 * 16 + t::SCAN[i / 4]) as u8;
        }
        i += 1;
    }
    places
};

/// The levels in scanning order of the 8x8 block `b` of `levels`.
pub(super) fn gather(levels: &[[i32; 16]; 16], b: usize) -> Result<[i32; 64]> {
    let blocks: &[i32; 64] = levels
        .as_flattened()
        .get(64 * b..)
        .and_then(<[i32]>::first_chunk)
        .ok_or(Error::Internal)?;
    Ok(PLACES.map(|p| blocks.get(usize::from(p)).copied().unwrap_or(0)))
}

fn scatter(block: &Block, levels: &mut [[i32; 16]]) -> Result<()> {
    let levels = levels.as_flattened_mut();
    levels.fill(0);
    for (i, level) in block.iter() {
        let place = PLACES.get(i).map_or(0, |&p| usize::from(p));
        *levels.get_mut(place).ok_or(Error::Internal)? = level;
    }
    Ok(())
}

/// The 8x8 blocks with levels, as CodedBlockPatternLuma.
fn pattern(blocks: &[Block; 4]) -> u8 {
    blocks.iter().enumerate().fold(0, |pattern, (b, block)| {
        pattern | u8::from(block.coded != 0) << b
    })
}

impl Decision<'_> {
    /// Whether coding the levels of an 8x8 block, which leave `gain` less
    /// squared error than none, costs less than leaving them out.
    fn pays(&self, block: &Block, gain: i64) -> Result<bool> {
        let rate = self.contexts.eight_rate(&block.levels, block.coded);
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
        let (mut some, mut coded) = (0, 0);
        for block in four {
            let levels = block
                .iter()
                .map(|&level| u32::from(level != 0))
                .sum::<u32>();
            some += u32::from(levels != 0);
            coded += levels;
        }
        if some <= FEW && coded >= DENSE * some {
            return Ok(());
        }
        let Eight {
            luma,
            blocks,
            forwards,
        } = eight;
        let quant = t8::Quant::of(self.qp)?;
        let (index, scan) = (&*t8::INDEX, &*t8::SCAN);
        let mut gains = 0;
        for (b, ((block, forward), levels)) in blocks
            .iter_mut()
            .zip(forwards.iter_mut())
            .zip(luma.levels.chunks_exact_mut(4))
            .enumerate()
        {
            let at = Tile::at(b % 2 * 8, b / 2 * 8);
            *forward = t8::forward(&self.source.0, &predicted.0, at, STRIDE)?;
            let coded = quant.coded(forward);
            let mut gain = 0;
            *block = Block::EMPTY;
            if coded != 0 {
                for p in t8::bits(coded) {
                    let level = quant.level(forward, p)?;
                    gain += quant.gain(forward, p, level)?;
                    block.set(usize::from(*index.get(p).ok_or(Error::Internal)?), level)?;
                }
                if self.pays(block, gain)? {
                    gains += gain;
                } else {
                    *block = Block::EMPTY;
                }
            }
            scatter(block, levels)?;
        }
        let error = i128::from(predicted.error(self.source, 0, 0, 16)?)
            - i128::from(self.luma_error(&candidate.luma)?);
        let weight = i128::from(t::rate_weight(self.qp)?);
        let worse = i128::from(self.cost(1, 0)?) * error - self.priced(gains)?;
        luma.eight = true;
        luma.mode = None;
        let chroma = candidate.state.cabac.patterns().1;
        let patterns = (pattern(blocks), chroma);
        if patterns.0 == 0 {
            luma.eight = false;
        }
        let (mut rate, mb) = self.rate(luma, &candidate.chroma, Some(inter), patterns)?;
        let more = worse + weight * (i128::from(rate) - i128::from(candidate.key.rate));
        if more >= 0 {
            return Ok(());
        }
        luma.modes = [2; 16];
        luma.dc = [0; 16];
        luma.tile.clone_from(predicted);
        for (b, ((block, forward), levels)) in blocks
            .iter_mut()
            .zip(forwards.iter())
            .zip(luma.levels.chunks_exact_mut(4))
            .enumerate()
        {
            if block.coded == 0 {
                continue;
            }
            let (before, after) = self.refine_eight(block, forward, quant)?;
            rate = (rate + after).wrapping_sub(before);
            scatter(block, levels)?;
            let mut placed = [0; 64];
            for (i, level) in block.iter() {
                let p = *scan.get(i).ok_or(Error::Internal)?;
                *placed.get_mut(p).ok_or(Error::Internal)? = level;
            }
            match quant.residual(&placed) {
                Ok(residual) => luma.tile.add8(b % 2 * 8, b / 2 * 8, &residual)?,
                Err(Error::Coefficient) => return Ok(()),
                Err(error) => return Err(error),
            }
        }
        let packed = pack(luma, &candidate.chroma, false);
        match admit(&packed, luma, &candidate.chroma, Some(inter), self.context) {
            Ok(()) => {}
            Err(Error::Coefficient | Error::Syntax | Error::MacroblockLimit) => return Ok(()),
            Err(error) => return Err(error),
        }
        let distortion = self.luma_error(luma)? + self.chroma_error(&candidate.chroma)?;
        candidate.key.cost = self.cost(distortion, rate)?;
        candidate.key.rate = rate;
        candidate.state.cabac = mb;
        std::mem::swap(&mut candidate.luma, luma);
        Ok(())
    }

    /// Tries the nearest level, one less and none for the last small levels
    /// of an 8x8 block. A block that [`Decision::pays`] keeps a level, since
    /// each change makes it cost less, so the coded block pattern stays.
    /// Returns the rate of the levels before and after.
    fn refine_eight(
        &self,
        block: &mut Block,
        forward: &t8::Forward,
        quant: &t8::Quant,
    ) -> Result<(u32, u32)> {
        let weight = i128::from(t::rate_weight(self.qp)?);
        let before = self.contexts.eight_rate(&block.levels, block.coded);
        let mut rate = before;
        let mut found = 0;
        let mut rest = block.coded;
        while rest != 0 && found < REFINED {
            let i = 63 - rest.leading_zeros() as usize;
            rest &= !(1 << i);
            let level = *block.levels.get(i).ok_or(Error::Internal)?;
            if level.unsigned_abs() > 2 {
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
                block.set(i, level)?;
                let tried = self.contexts.eight_rate(&block.levels, block.coded);
                let gain = quant.gain(forward, p, level)? - quant.gain(forward, p, kept)?;
                if self.priced(gain)? > weight * (i128::from(tried) - i128::from(rate)) {
                    kept = level;
                    rate = tried;
                } else {
                    block.set(i, kept)?;
                }
            }
        }
        Ok((before, rate))
    }
}

#[cfg(test)]
#[allow(clippy::indexing_slicing, clippy::unwrap_used)]
mod tests {
    use super::*;
    use crate::motion::Layout;

    #[test]
    fn a_block_tracks_its_levels_at_every_place() {
        let mut block = Block::EMPTY;
        for i in 0..64 {
            block.set(i, -3).unwrap();
            assert_eq!(block.iter().collect::<Vec<_>>(), [(i, -3)]);
            block.set(i, 0).unwrap();
            assert_eq!(block.coded, 0);
        }
        assert_eq!(block.set(64, 1), Err(Error::Internal));
    }

    /// The outcomes that a choice between the transforms can have.
    #[derive(Debug, Default)]
    struct Outcomes {
        kept: usize,
        eight: usize,
        emptied: usize,
    }

    #[test]
    fn a_chosen_transform_leaves_the_rate_cost_and_samples_of_its_levels() {
        let mut seed = 0x6a09_e667u32;
        let mut next = || {
            seed ^= seed << 13;
            seed ^= seed >> 17;
            seed ^= seed << 5;
            seed
        };
        let mut seen = Outcomes::default();
        let mut eight = Eight::new();
        let csources = [Tile::empty(), Tile::empty()];
        for round in 0..4000 {
            let qp = [10, 16, 22, 28, 34, 40][round % 6];
            let quant = t::Quant::of(qp).unwrap();
            let contexts = cabac::Contexts::new(qp, 1).unwrap();
            let (mut source, mut predicted) = (Tile::empty(), Tile::empty());
            let step = 1 << (qp / 6);
            let sizes: [i32; 4] = std::array::from_fn(|_| (next() % (3 * step + 2)) as i32);
            let (across, down) = ((next() % 8) as i32, (next() % 8) as i32);
            for y in 0..16 {
                for x in 0..16 {
                    let at = Tile::at(x, y);
                    let wave = ((x as i32 * across + y as i32 * down) % 16 - 8).abs() - 4;
                    let noise = (next() % 3) as i32 - 1;
                    predicted.0[at] = 128;
                    source.0[at] =
                        (128 + wave * sizes[y / 8 * 2 + x / 8] / 4 + noise).clamp(0, 255) as u8;
                }
            }
            let decision = Decision {
                source: &source,
                csources: &csources,
                context: MbContext {
                    top: None,
                    left: None,
                    p_slice: true,
                    b_slice: false,
                    active: [1, 0],
                    eight: true,
                },
                contexts: &contexts,
                qp,
                compact: false,
                shifted: false,
                pending_skip: 0,
            };
            let mut luma = Luma::empty();
            luma.tile = predicted.clone();
            for k in 0..16 {
                let (x, y) = xy(k);
                luma.levels[k] = luma.tile.code(&source, x, y, quant).unwrap();
            }
            let chroma = Chroma {
                mode: 0,
                levels: [[[0; 16]; 4]; 2],
                dc: [[0; 4]; 2],
                tiles: csources.clone(),
            };
            let small = round % 8 == 7;
            let layout = if small {
                Layout::Sub([0, 1, 0, 0])
            } else {
                Layout::Whole
            };
            let inter = inter::Inter::new(layout).unwrap();
            let before = decision.candidate(luma, chroma, Some(inter), 0).unwrap();
            let mut after = before.clone();
            decision.eight(&mut after, &predicted, &mut eight).unwrap();

            if after.key == before.key {
                assert!(!after.luma.eight);
                assert_eq!(after.luma.levels, before.luma.levels);
                seen.kept += 1;
                continue;
            }
            assert!(!small, "{round}");
            assert_eq!(pattern(&eight.blocks), after.state.cabac.patterns().0);
            let coded = patterns(&after.luma, &after.chroma, false);
            assert_eq!(after.luma.eight, coded.0 != 0, "{round}");
            assert_eq!(after.state.cabac.patterns(), coded);
            let (rate, _) = decision
                .rate(&after.luma, &after.chroma, after.inter.as_ref(), coded)
                .unwrap();
            assert_eq!(after.key.rate, rate, "{round}");
            let error = decision.luma_error(&after.luma).unwrap();
            assert_eq!(after.key.cost, decision.cost(error, rate).unwrap());
            let mut tile = predicted.clone();
            for b in 0..4 {
                let mut placed = [0; 64];
                for (&level, &p) in gather(&after.luma.levels, b)
                    .unwrap()
                    .iter()
                    .zip(&*t8::SCAN)
                {
                    placed[p] = level;
                }
                let residual = t8::Quant::of(qp).unwrap().residual(&placed).unwrap();
                tile.add8(b % 2 * 8, b / 2 * 8, &residual).unwrap();
            }
            assert!(tile.0 == after.luma.tile.0, "{round}");
            if coded.0 == 0 {
                seen.emptied += 1;
            } else {
                seen.eight += 1;
            }
        }
        assert!(
            seen.kept > 100 && seen.eight > 100 && seen.emptied > 0,
            "{seen:?}"
        );
    }

    /// Gives the 8x8 transform a macroblock whose 4x4 levels are one level,
    /// so that it costs less for any levels, up to layers too large to code.
    #[test]
    fn a_chosen_transform_keeps_to_the_macroblock_limit() {
        let mut seed = 0x3c6e_f372u32;
        let mut next = move |count: u32| {
            seed ^= seed << 13;
            seed ^= seed >> 17;
            seed ^= seed << 5;
            (seed >> 8) % count
        };
        let (mut chosen, mut refused) = (0, 0);
        let mut eight = Eight::new();
        let predicted = Tile::empty();
        let csources = [Tile::empty(), Tile::empty()];
        let contexts = cabac::Contexts::new(0, 1).unwrap();
        let context = MbContext {
            top: None,
            left: None,
            p_slice: true,
            b_slice: false,
            active: [1, 0],
            eight: true,
        };
        for round in 0..2000 {
            let mut source = Tile::empty();
            let swing = 24 + next(64) as i32;
            for y in 0..16 {
                for x in 0..16 {
                    let sample = 128 + if next(2) == 0 { swing } else { -swing };
                    source.0[Tile::at(x, y)] = sample.clamp(0, 255) as u8;
                }
            }
            let decision = Decision {
                source: &source,
                csources: &csources,
                context,
                contexts: &contexts,
                qp: 0,
                compact: false,
                shifted: false,
                pending_skip: 0,
            };
            let mut luma = Luma::empty();
            luma.levels[0][0] = 1;
            let inter = inter::Inter::new(Layout::Whole).unwrap();
            let before = decision
                .candidate(luma, Chroma::empty(), Some(inter), 0)
                .unwrap();
            let mut after = before.clone();
            decision.eight(&mut after, &predicted, &mut eight).unwrap();
            let counted = |luma: &Luma| {
                let mut rate = levels::LayerRate::new(0, None);
                macroblock(
                    &mut rate,
                    luma,
                    &after.chroma,
                    after.inter.as_ref(),
                    context,
                )
                .map(|_| ())
            };
            if after.luma.eight {
                assert_eq!(counted(&after.luma), Ok(()), "{round}");
                chosen += 1;
            } else {
                assert!(after.key == before.key, "{round}");
                assert_eq!(after.luma.levels, before.luma.levels);
                assert_eq!(counted(&eight.luma), Err(Error::MacroblockLimit), "{round}");
                refused += 1;
            }
        }
        assert!(chosen > 200 && refused > 200, "{chosen} {refused}");
    }
}
