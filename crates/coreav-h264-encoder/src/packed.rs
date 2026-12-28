#![forbid(unsafe_code)]
//! The levels of a macroblock's 4x4 blocks as saturated magnitudes in
//! scanning order, with a bit for each that is not 0.

#[derive(Clone, Copy)]
pub(crate) struct Packed {
    pub(crate) levels: [[u8; 16]; 24],
    pub(crate) masks: [u16; 24],
    /// The bitwise or of the magnitudes of each group of four blocks.
    pub(crate) wide: [u8; 6],
}

impl Packed {
    pub(crate) const EMPTY: Self = Self {
        levels: [[0; 16]; 24],
        masks: [0; 24],
        wide: [0; 6],
    };

    /// The bits of four blocks.
    pub(crate) fn group(&self, group: usize) -> u64 {
        self.masks
            .get(4 * group..4 * group + 4)
            .map_or(0, |m| m.iter().rev().fold(0, |all, &m| all << 16 | u64::from(m)))
    }
}

/// The magnitudes of one block and its bits.
#[inline]
pub(crate) fn one(levels: &[i32; 16]) -> ([u8; 16], u16) {
    #[cfg(all(target_arch = "x86_64", not(feature = "scalar")))]
    if let Some(simd) = crate::kernels::arithmetic() {
        return simd.pack(levels);
    }
    scalar(levels)
}

pub(crate) fn scalar(levels: &[i32; 16]) -> ([u8; 16], u16) {
    let mut out = [0; 16];
    let mut mask = 0;
    for (i, (out, &p)) in out.iter_mut().zip(&crate::transform::SCAN).enumerate() {
        *out = levels.get(p).map_or(0, |l| l.unsigned_abs().min(255)) as u8;
        mask |= u16::from(*out != 0) << i;
    }
    (out, mask)
}

/// Packs the blocks of a macroblock. With `separate_dc` the first level of
/// each luma block counts as 0, as it does in each chroma block.
#[inline]
pub(crate) fn macroblock(
    luma: &[[i32; 16]; 16],
    chroma: &[[[i32; 16]; 4]; 2],
    separate_dc: bool,
    out: &mut Packed,
) {
    #[cfg(all(target_arch = "x86_64", not(feature = "scalar")))]
    if let Some(simd) = crate::kernels::arithmetic() {
        return simd.pack_macroblock(luma, chroma, separate_dc, out);
    }
    out.wide = [0; 6];
    for (k, block) in luma.iter().chain(chroma.as_flattened()).enumerate() {
        let (mut levels, mut mask) = scalar(block);
        if separate_dc || k >= 16 {
            levels[0] = 0;
            mask &= !1;
        }
        if let (Some(l), Some(m), Some(w)) =
            (out.levels.get_mut(k), out.masks.get_mut(k), out.wide.get_mut(k / 4))
        {
            *w |= levels.iter().fold(0, |a, &b| a | b);
            *l = levels;
            *m = mask;
        }
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::indexing_slicing)]
mod tests {
    #[test]
    fn packed_levels_match_the_scan() {
        let mut state = 7u64;
        let mut next = || {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            state
        };
        for round in 0..20_000 {
            let mut block = || {
                std::array::from_fn::<i32, 16, _>(|_| match (next() % 8, round % 4) {
                    (0..5, _) => 0,
                    (5, _) => (next() % 5) as i32 - 2,
                    (6, 3) => (next() % 80_000) as i32 - 40_000,
                    (7, 3) => [-i32::MAX, i32::MAX, -32768, 32767, 255, -255, 256, 65536]
                        [(next() % 8) as usize],
                    _ => (next() % 600) as i32 - 300,
                })
            };
            let luma: [[i32; 16]; 16] = std::array::from_fn(|_| block());
            let chroma: [[[i32; 16]; 4]; 2] =
                std::array::from_fn(|_| std::array::from_fn(|_| block()));
            for b in &luma {
                assert_eq!(super::one(b), super::scalar(b));
            }
            for dc in [false, true] {
                let mut got = super::Packed::EMPTY;
                super::macroblock(&luma, &chroma, dc, &mut got);
                let mut wide = [0; 6];
                for (k, b) in luma.iter().chain(chroma.as_flattened()).enumerate() {
                    let (mut l, mut m) = super::scalar(b);
                    if dc || k > 15 {
                        l[0] = 0;
                        m &= !1;
                    }
                    assert_eq!((got.levels[k], got.masks[k]), (l, m));
                    wide[k / 4] |= l.iter().fold(0, |a, &b| a | b);
                }
                assert_eq!(got.wide, wide);
            }
        }
    }
}
