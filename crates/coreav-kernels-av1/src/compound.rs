//! The compound and inter-intra parts of the inter prediction process
//! (section 7.11.3.1): the masks of sections 7.11.3.11 to 7.11.3.13, the
//! mask blend of 7.11.3.14 and the distance weights of 7.11.3.15.

#[cfg(all(target_arch = "x86_64", not(feature = "scalar")))]
use crate::simd::Avx2;
use crate::tables::{
    II_WEIGHTS_1D, MASK_MASTER_SIZE, MAX_FRAME_DISTANCE, MAX_SB_SIZE, QUANT_DIST_LOOKUP,
    QUANT_DIST_WEIGHT, WEDGE_CODEBOOK, WEDGE_HORIZONTAL, WEDGE_MASTER_OBLIQUE_EVEN,
    WEDGE_MASTER_OBLIQUE_ODD, WEDGE_MASTER_VERTICAL, WEDGE_OBLIQUE27, WEDGE_OBLIQUE63,
    WEDGE_OBLIQUE117, WEDGE_OBLIQUE153, WEDGE_VERTICAL,
};
use crate::{BitDepth, Pixel, PlaneMut, clip1, holds_rows, round2};

/// `InterPostRound` (section 7.11.3.2) of a prediction that is compound or
/// not.
pub fn inter_post_round(bit_depth: BitDepth, compound: bool) -> u32 {
    let (round0, round1) = inter_rounds(bit_depth, compound);
    14 - (round0 + round1)
}

/// `InterRound0` and `InterRound1` (section 7.11.3.2).
pub(crate) fn inter_rounds(bit_depth: BitDepth, compound: bool) -> (u32, u32) {
    let twelve = bit_depth == BitDepth::Twelve;
    let round0 = if twelve { 5 } else { 3 };
    let round1 = match (compound, twelve) {
        (true, _) => 7,
        (false, true) => 9,
        (false, false) => 11,
    };
    (round0, round1)
}

/// What a compound prediction is held less than its `pred[ i ][ j ]` by, so
/// that every value fits 16 bits: at 10 and 12 bits a reference can give
/// -20602 to 36983. A prediction that is not compound is held as it is.
pub const COMPOUND_BIAS: i64 = 8192;

/// How the two predictions of a compound block are combined.
#[derive(Clone, Copy, Debug)]
pub enum Blend<'a> {
    /// `COMPOUND_AVERAGE`.
    Average,
    /// `COMPOUND_DISTANCE`, with `FwdWeight` and `BckWeight` (section
    /// 7.11.3.15).
    Distance {
        /// `FwdWeight`, the weight of the first prediction.
        fwd: i64,
        /// `BckWeight`, the weight of the second.
        bck: i64,
    },
    /// The mask blend process (section 7.11.3.14) of `COMPOUND_WEDGE` and
    /// `COMPOUND_DIFFWTD`, with the luma `Mask` held as rows of `stride`
    /// weights.
    Mask(&'a Mask<'a>),
}

/// The luma `Mask` of a compound block and the subsampling of the plane it
/// blends.
#[derive(Clone, Copy, Debug)]
pub struct Mask<'a> {
    /// `Mask[ i ][ j ]` at `weights[ i * stride + j ]`, 0 to 64.
    pub weights: &'a [u8],
    /// The distance between two rows of `weights`.
    pub stride: usize,
    /// `subX` of the plane blended.
    pub sub_x: bool,
    /// `subY` of the plane blended.
    pub sub_y: bool,
}

impl Mask<'_> {
    /// `m` of the mask blend process at row `y` and column `x` of the
    /// plane blended.
    fn at(&self, y: usize, x: usize) -> Option<i64> {
        let w = |i: usize, j: usize| self.weights.get(i * self.stride + j).map(|&m| i64::from(m));
        Some(match (self.sub_x, self.sub_y) {
            (false, false) => w(y, x)?,
            (true, false) => round2(w(y, 2 * x)? + w(y, 2 * x + 1)?, 1),
            _ => round2(
                w(2 * y, 2 * x)?
                    + w(2 * y, 2 * x + 1)?
                    + w(2 * y + 1, 2 * x)?
                    + w(2 * y + 1, 2 * x + 1)?,
                2,
            ),
        })
    }

    /// Whether `weights` holds every weight a `w` by `h` block of the
    /// plane blended reads, for a subsampling an AV1 plane can have.
    fn covers(&self, w: usize, h: usize) -> bool {
        if self.sub_y && !self.sub_x {
            return false;
        }
        let w = w << u8::from(self.sub_x);
        let h = h << u8::from(self.sub_y);
        w <= self.stride && holds_rows(self.weights.len(), w, h, self.stride)
    }
}

/// Sets the `w` by `h` samples of `plane` at `(x, y)` to the compound
/// prediction of section 7.11.3.1 from `preds[ 0 ]` and `preds[ 1 ]`, each
/// `preds[ refList ][ i ][ j ]` less [`COMPOUND_BIAS`] at `[ i * stride + j ]`,
/// made with the compound rounding of section 7.11.3.2.
///
/// Returns `None`, writing nothing, when the block is outside `plane`, `w`
/// is above `stride`, a prediction holds fewer than `h` rows, or a mask
/// holds fewer weights than the block reads or is subsampled vertically
/// only.
#[allow(clippy::too_many_arguments)]
pub fn write_compound<P: Pixel>(
    plane: &mut PlaneMut<'_, P>,
    x: usize,
    y: usize,
    w: usize,
    h: usize,
    preds: [&[i16]; 2],
    stride: usize,
    blend: Blend<'_>,
    bit_depth: BitDepth,
) -> Option<()> {
    if !plane.holds(x, y, w, h)
        || w > stride
        || !preds.iter().all(|p| holds_rows(p.len(), w, h, stride))
        || matches!(blend, Blend::Mask(m) if !m.covers(w, h))
    {
        return None;
    }
    if w == 0 || h == 0 {
        return Some(());
    }
    let post = inter_post_round(bit_depth, true);
    #[cfg(all(target_arch = "x86_64", not(feature = "scalar")))]
    if let Some(avx2) = Avx2::detect() {
        let region = ((x, y), (w, h));
        avx2.write_compound(plane, region, preds, stride, blend, post, bit_depth);
        return Some(());
    }
    for i in 0..h {
        let row = plane.row_mut(x, y + i, w);
        for (j, sample) in row.iter_mut().enumerate() {
            let p0 = i64::from(*preds[0].get(i * stride + j)?) + COMPOUND_BIAS;
            let p1 = i64::from(*preds[1].get(i * stride + j)?) + COMPOUND_BIAS;
            let v = match blend {
                Blend::Average => round2(p0 + p1, 1 + post),
                Blend::Distance { fwd, bck } => round2(fwd * p0 + bck * p1, 4 + post),
                Blend::Mask(mask) => {
                    let m = mask.at(i, j)?;
                    round2(m * p0 + (64 - m) * p1, 6 + post)
                }
            };
            *sample = P::clip(v, bit_depth);
        }
    }
    Some(())
}

/// Blends the `w` by `h` samples of `plane` at `(x, y)`, which hold the
/// intra prediction of an inter-intra block, with its inter prediction
/// `pred[ i ][ j ]` at `[ i * stride + j ]` (made with the rounding of a
/// prediction that is not compound), by the mask blend process (section
/// 7.11.3.14).
///
/// Returns `None`, writing nothing, when the block is outside `plane`, `w`
/// is above `stride`, `pred` holds fewer than `h` rows, or the mask holds
/// fewer weights than the block reads or is subsampled vertically only.
#[allow(clippy::too_many_arguments)]
pub fn write_inter_intra<P: Pixel>(
    plane: &mut PlaneMut<'_, P>,
    x: usize,
    y: usize,
    w: usize,
    h: usize,
    pred: &[i16],
    stride: usize,
    mask: &Mask<'_>,
    bit_depth: BitDepth,
) -> Option<()> {
    if !plane.holds(x, y, w, h)
        || w > stride
        || !holds_rows(pred.len(), w, h, stride)
        || !mask.covers(w, h)
    {
        return None;
    }
    if w == 0 || h == 0 {
        return Some(());
    }
    #[cfg(all(target_arch = "x86_64", not(feature = "scalar")))]
    if let Some(avx2) = Avx2::detect() {
        avx2.write_inter_intra(plane, ((x, y), (w, h)), pred, stride, mask, bit_depth);
        return Some(());
    }
    let post = inter_post_round(bit_depth, false);
    for i in 0..h {
        let row = plane.row_mut(x, y + i, w);
        for (j, sample) in row.iter_mut().enumerate() {
            let m = mask.at(i, j)?;
            let pred0 = clip1(
                round2(i64::from(*pred.get(i * stride + j)?), post),
                bit_depth,
            );
            let pred1 = sample.get();
            *sample = P::clip(round2(m * pred1 + (64 - m) * pred0, 6), bit_depth);
        }
    }
    Some(())
}

/// `MasterMask[ dir ][ i ][ j ]` of `initialise_wedge_mask_table( )`
/// (section 7.11.3.11), from the one-dimensional tables it is built from.
fn master_mask(dir: usize, i: usize, j: usize) -> u8 {
    let last = MASK_MASTER_SIZE - 1;
    let oblique63 = |i: usize, j: usize| {
        let k = (j + i.div_ceil(2))
            .saturating_sub(MASK_MASTER_SIZE / 4)
            .min(last);
        let table = if i % 2 == 0 {
            &WEDGE_MASTER_OBLIQUE_EVEN
        } else {
            &WEDGE_MASTER_OBLIQUE_ODD
        };
        table.get(k).copied().unwrap_or(0)
    };
    let vertical = |j: usize| WEDGE_MASTER_VERTICAL.get(j).copied().unwrap_or(0);
    match dir {
        WEDGE_OBLIQUE63 => oblique63(i, j),
        WEDGE_OBLIQUE27 => oblique63(j, i),
        WEDGE_OBLIQUE117 => 64 - oblique63(i, last - j),
        WEDGE_OBLIQUE153 => 64 - oblique63(j, last - i),
        WEDGE_VERTICAL => vertical(j),
        WEDGE_HORIZONTAL => vertical(i),
        _ => 0,
    }
}

/// Sets `mask[ i * w + j ]` to `WedgeMasks[ MiSize ][ wedge_sign ][
/// wedge_index ][ i ][ j ]` (section 7.11.3.11) of a block of `w` by `h`
/// samples (`Block_Width[ MiSize ]` and `Block_Height[ MiSize ]`).
///
/// Returns `None`, writing nothing, when the block is not one of the sizes
/// that have geometric masks (8 to 32 samples a side, neither more than four times
/// the other), `wedge_index` is above 15, `wedge_sign` above 1, or `mask`
/// holds fewer than `w * h` weights.
pub fn wedge_mask(
    w: usize,
    h: usize,
    wedge_index: usize,
    wedge_sign: usize,
    mask: &mut [u8],
) -> Option<()> {
    let sides = [8, 16, 32];
    if !sides.contains(&w)
        || !sides.contains(&h)
        || w > 4 * h
        || h > 4 * w
        || wedge_sign > 1
        || mask.len() < w * h
    {
        return None;
    }
    let shape = match h.cmp(&w) {
        core::cmp::Ordering::Greater => 0,
        core::cmp::Ordering::Less => 1,
        core::cmp::Ordering::Equal => 2,
    };
    let &[dir, xoff, yoff] = WEDGE_CODEBOOK.get(shape)?.get(wedge_index)?;
    let xoff = MASK_MASTER_SIZE / 2 - ((usize::from(xoff) * w) >> 3);
    let yoff = MASK_MASTER_SIZE / 2 - ((usize::from(yoff) * h) >> 3);
    let dir = usize::from(dir);
    let sum: usize = (0..w)
        .map(|i| usize::from(master_mask(dir, yoff, xoff + i)))
        .sum::<usize>()
        + (1..h)
            .map(|i| usize::from(master_mask(dir, yoff + i, xoff)))
            .sum::<usize>();
    let avg = (sum + (w + h - 1) / 2) / (w + h - 1);
    let flip_sign = usize::from(avg < 32);
    for i in 0..h {
        for j in 0..w {
            let m = master_mask(dir, yoff + i, xoff + j);
            *mask.get_mut(i * w + j)? = if wedge_sign == flip_sign { m } else { 64 - m };
        }
    }
    Some(())
}

/// Sets `mask[ i * w + j ]` to `Mask[ i ][ j ]` of the difference weight
/// mask process (section 7.11.3.12) from `preds[ refList ][ i ][ j ]` at
/// `[ i * stride + j ]`, made with the compound rounding.
///
/// Returns `None`, writing nothing, when `w` is above `stride`, a
/// prediction holds fewer than `h` rows, or `mask` fewer than `w * h`
/// weights.
pub fn difference_weight_mask(
    preds: [&[i16]; 2],
    w: usize,
    h: usize,
    stride: usize,
    mask_type: bool,
    bit_depth: BitDepth,
    mask: &mut [u8],
) -> Option<()> {
    if w > stride || !preds.iter().all(|p| holds_rows(p.len(), w, h, stride)) || mask.len() < w * h
    {
        return None;
    }
    if w == 0 || h == 0 {
        return Some(());
    }
    let shift = bit_depth.bits() - 8 + inter_post_round(bit_depth, true);
    #[cfg(all(target_arch = "x86_64", not(feature = "scalar")))]
    if let Some(avx2) = Avx2::detect() {
        avx2.difference_weight_mask(preds, (w, h), stride, mask_type, shift, mask);
        return Some(());
    }
    for i in 0..h {
        for j in 0..w {
            let p0 = i64::from(*preds[0].get(i * stride + j)?);
            let p1 = i64::from(*preds[1].get(i * stride + j)?);
            let diff = round2((p0 - p1).abs(), shift);
            let m = (38 + diff / 16).clamp(0, 64) as u8;
            *mask.get_mut(i * w + j)? = if mask_type { 64 - m } else { m };
        }
    }
    Some(())
}

/// `interintra_mode`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum InterIntraMode {
    /// `II_DC_PRED`.
    Dc,
    /// `II_V_PRED`.
    V,
    /// `II_H_PRED`.
    H,
    /// `II_SMOOTH_PRED`.
    Smooth,
}

/// Sets `mask[ i * w + j ]` to `Mask[ i ][ j ]` of the intra mode variant
/// mask process (section 7.11.3.13) of a `w` by `h` region.
///
/// Returns `None`, writing nothing, when a side is not 1 to 128 samples or
/// `mask` holds fewer than `w * h` weights.
pub fn inter_intra_mask(mode: InterIntraMode, w: usize, h: usize, mask: &mut [u8]) -> Option<()> {
    if !(1..=MAX_SB_SIZE).contains(&w) || !(1..=MAX_SB_SIZE).contains(&h) || mask.len() < w * h {
        return None;
    }
    let size_scale = MAX_SB_SIZE / w.max(h);
    let weight = |k: usize| II_WEIGHTS_1D.get(k * size_scale).copied();
    for i in 0..h {
        for j in 0..w {
            *mask.get_mut(i * w + j)? = match mode {
                InterIntraMode::V => weight(i)?,
                InterIntraMode::H => weight(j)?,
                InterIntraMode::Smooth => weight(i.min(j))?,
                InterIntraMode::Dc => 32,
            };
        }
    }
    Some(())
}

/// `FwdWeight` and `BckWeight` of the distance weights process (section
/// 7.11.3.15) from `Abs( get_relative_dist( h, OrderHint ) )` of the first
/// and the second reference.
pub fn distance_weights(dist0: u32, dist1: u32) -> (i64, i64) {
    let clip = |d: u32| (d as usize).min(MAX_FRAME_DISTANCE);
    let (d0, d1) = (clip(dist1), clip(dist0));
    let order = d0 <= d1;
    let ordered = |[a, b]: [u8; 2]| {
        let (a, b) = (usize::from(a), usize::from(b));
        if order { (b, a) } else { (a, b) }
    };
    let i = if d0 == 0 || d1 == 0 {
        3
    } else {
        (0..3)
            .find(|&i| {
                let (c0, c1) = ordered(QUANT_DIST_WEIGHT.get(i).copied().unwrap_or_default());
                if order {
                    d0 * c0 > d1 * c1
                } else {
                    d0 * c0 < d1 * c1
                }
            })
            .unwrap_or(3)
    };
    let (fwd, bck) = ordered(QUANT_DIST_LOOKUP.get(i).copied().unwrap_or_default());
    (fwd as i64, bck as i64)
}

#[cfg(test)]
mod tests;
