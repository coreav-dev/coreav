#![forbid(unsafe_code)]

use crate::{Error, Result};
use coreav_kernels_h264::Auto;

pub(crate) fn pixels() -> Auto {
    #[cfg(feature = "scalar")]
    {
        Auto::scalar()
    }
    #[cfg(not(feature = "scalar"))]
    {
        static PIXELS: std::sync::OnceLock<Auto> = std::sync::OnceLock::new();
        *PIXELS.get_or_init(|| Auto::detect().without_avx512())
    }
}

#[allow(dead_code, reason = "the differential fuzz target's entry point")]
pub(crate) fn sad(a: &[u8], b: &[u8]) -> Result<u64> {
    if a.len() != b.len() {
        return Err(Error::Internal);
    }
    Sad::new(a.len())?.row(a, b)
}

#[derive(Clone, Copy)]
pub(crate) struct Sad {
    width: usize,
    #[cfg(all(target_arch = "x86_64", not(feature = "scalar")))]
    simd: Option<crate::simd::Avx2>,
}

impl Sad {
    #[inline]
    pub(crate) fn new(width: usize) -> Result<Self> {
        if width > 16 {
            return Err(Error::Internal);
        }
        Ok(Self {
            width,
            #[cfg(all(target_arch = "x86_64", not(feature = "scalar")))]
            simd: arithmetic(),
        })
    }

    #[inline]
    pub(crate) fn row(self, a: &[u8], b: &[u8]) -> Result<u64> {
        let a = a.get(..self.width).ok_or(Error::Internal)?;
        let b = b.get(..self.width).ok_or(Error::Internal)?;
        #[cfg(all(target_arch = "x86_64", not(feature = "scalar")))]
        if let Some(simd) = self.simd {
            return Ok(simd.sad(a, b));
        }
        Ok(a.iter()
            .zip(b)
            .map(|(&a, &b)| u64::from(a.abs_diff(b)))
            .sum())
    }
}

/// The sums of absolute differences between one `width` by `height` source
/// block and four candidate blocks, for widths 4, 8 and 16 and heights 1 to 16.
pub(crate) fn sad_x4(
    source: &[u8],
    source_stride: usize,
    candidates: [&[u8]; 4],
    stride: usize,
    (width, height): (usize, usize),
) -> Result<[u64; 4]> {
    #[cfg(all(target_arch = "x86_64", not(feature = "scalar")))]
    if let Some(simd) = arithmetic() {
        return simd
            .sad_x4(source, source_stride, candidates, stride, (width, height))
            .ok_or(Error::Internal);
    }
    if !matches!(width, 4 | 8 | 16)
        || !(1..=16).contains(&height)
        || source_stride < width
        || stride < width
    {
        return Err(Error::Internal);
    }
    let sad = Sad::new(width)?;
    let mut totals = [0; 4];
    for (total, candidate) in totals.iter_mut().zip(candidates) {
        for y in 0..height {
            let source = source.get(y * source_stride..).ok_or(Error::Internal)?;
            let candidate = candidate.get(y * stride..).ok_or(Error::Internal)?;
            *total += sad.row(source, candidate)?;
        }
    }
    Ok(totals)
}

/// The sums of absolute differences between one `width` by `height` source
/// block and four candidate blocks, each the rounded average of two blocks
/// read with the same stride, for widths 4, 8 and 16 and heights 1 to 16.
pub(crate) fn sad_x4_avg(
    source: &[u8],
    source_stride: usize,
    candidates: [[&[u8]; 2]; 4],
    stride: usize,
    (width, height): (usize, usize),
) -> Result<[u64; 4]> {
    #[cfg(all(target_arch = "x86_64", not(feature = "scalar")))]
    if let Some(simd) = arithmetic() {
        return simd
            .sad_x4_avg(source, source_stride, candidates, stride, (width, height))
            .ok_or(Error::Internal);
    }
    if !matches!(width, 4 | 8 | 16)
        || !(1..=16).contains(&height)
        || source_stride < width
        || stride < width
    {
        return Err(Error::Internal);
    }
    let mut totals = [0; 4];
    for (total, [a, b]) in totals.iter_mut().zip(candidates) {
        for y in 0..height {
            let s = row(source, y * source_stride, width)?;
            let (a, b) = (row(a, y * stride, width)?, row(b, y * stride, width)?);
            *total += s
                .iter()
                .zip(a.iter().zip(b))
                .map(|(&s, (&a, &b))| u64::from(s.abs_diff(average(a, b))))
                .sum::<u64>();
        }
    }
    Ok(totals)
}

/// The `width` samples of a row that starts at `at`.
#[inline]
fn row(samples: &[u8], at: usize, width: usize) -> Result<&[u8]> {
    samples
        .get(at..)
        .and_then(|row| row.get(..width))
        .ok_or(Error::Internal)
}

/// The rounded average of two samples, as in Equations 8-250 to 8-261.
#[inline]
pub(crate) fn average(a: u8, b: u8) -> u8 {
    ((u16::from(a) + u16::from(b) + 1) >> 1) as u8
}

#[cfg(all(target_arch = "x86_64", not(feature = "scalar")))]
pub(crate) fn arithmetic() -> Option<crate::simd::Avx2> {
    static SIMD: std::sync::OnceLock<Option<crate::simd::Avx2>> = std::sync::OnceLock::new();
    *SIMD.get_or_init(crate::simd::Avx2::detect)
}

/// The 4x4 blocks of a macroblock, luma before Cb and Cr, as bytes.
pub(crate) struct Packed {
    /// The magnitudes of each block's levels in scanning order, 255 for any
    /// larger.
    pub(crate) magnitudes: [[u8; 16]; 24],
    /// A bit for each level of each block that is not 0.
    pub(crate) coded: [u16; 24],
    /// The bitwise or of the magnitudes of each four blocks.
    pub(crate) wide: [u8; 6],
}

impl Packed {
    pub(crate) const EMPTY: Self = Self {
        magnitudes: [[0; 16]; 24],
        coded: [0; 24],
        wide: [0; 6],
    };

    /// The magnitudes and bits of the block `index`.
    #[inline]
    pub(crate) fn block(&self, index: usize) -> Option<([u8; 16], u16)> {
        Some((*self.magnitudes.get(index)?, *self.coded.get(index)?))
    }

    /// The number of levels that are not 0 in each four blocks, and the
    /// bitwise or of their magnitudes.
    #[inline]
    pub(crate) fn groups(&self) -> [(usize, u8); 6] {
        let mut groups = self.wide.map(|wide| (0, wide));
        for ((count, _), coded) in groups.iter_mut().zip(self.coded.chunks_exact(4)) {
            let bits = coded
                .iter()
                .fold(0, |bits, &block| bits << 16 | u64::from(block));
            *count = bits.count_ones() as usize;
        }
        groups
    }
}

/// The magnitudes of the levels of one 4x4 block, given in raster order, and
/// a bit for each that is not 0, as [`Packed`] holds them.
#[inline]
pub(crate) fn pack(levels: &[i32; 16]) -> ([u8; 16], u16) {
    #[cfg(all(target_arch = "x86_64", not(feature = "scalar")))]
    if let Some(simd) = arithmetic() {
        return simd.pack(levels);
    }
    pack_scalar(levels)
}

/// The patterns reorder as [`crate::transform::SCAN`] does and compile to one
/// shuffle.
#[inline]
pub(crate) fn pack_scalar(levels: &[i32; 16]) -> ([u8; 16], u16) {
    let [a, b, f, g, c, e, h, m, d, i, l, n, j, k, o, p] =
        levels.map(|level| level.unsigned_abs().min(255) as u8);
    let magnitudes = [a, b, c, d, e, f, g, h, i, j, k, l, m, n, o, p];
    let all = u128::from_le_bytes(magnitudes);
    let high = u16::from(coded((all >> 64) as u64));
    (magnitudes, high << 8 | u16::from(coded(all as u64)))
}

/// A bit for each byte of `bytes` that is not 0, the lowest first.
#[inline]
fn coded(bytes: u64) -> u8 {
    const LOW: u64 = u64::from_le_bytes([0x7f; 8]);
    let nonzero = (((bytes & LOW) + LOW) | bytes) >> 7 & u64::from_le_bytes([1; 8]);
    (nonzero.wrapping_mul(0x0102_0408_1020_4080) >> 56) as u8
}

/// Packs the 4x4 blocks of a macroblock. The first level of each chroma
/// block, and with `separate_dc` of each luma block, counts as 0.
#[inline]
pub(crate) fn pack_macroblock(
    luma: &[[i32; 16]; 16],
    chroma: &[[[i32; 16]; 4]; 2],
    separate_dc: bool,
) -> Packed {
    #[cfg(all(target_arch = "x86_64", not(feature = "scalar")))]
    if let Some(simd) = arithmetic() {
        return simd.pack_macroblock(luma, chroma, separate_dc);
    }
    pack_macroblock_scalar(luma, chroma, separate_dc)
}

pub(crate) fn pack_macroblock_scalar(
    luma: &[[i32; 16]; 16],
    chroma: &[[[i32; 16]; 4]; 2],
    separate_dc: bool,
) -> Packed {
    let mut packed = Packed::EMPTY;
    let groups = luma.chunks_exact(4).map(|group| (group, separate_dc));
    let groups = groups.chain(chroma.iter().map(|group| (group.as_slice(), true)));
    let slots = packed.magnitudes.chunks_exact_mut(4);
    let slots = slots.zip(packed.coded.chunks_exact_mut(4));
    for ((group, dc), ((magnitudes, bits), wide)) in groups.zip(slots.zip(&mut packed.wide)) {
        let mut all = 0;
        for ((levels, magnitudes), bits) in group.iter().zip(magnitudes).zip(bits) {
            (*magnitudes, *bits) = pack_scalar(levels);
            if dc {
                magnitudes[0] = 0;
                *bits &= !1;
            }
            all |= u128::from_le_bytes(*magnitudes);
        }
        *wide = all
            .to_le_bytes()
            .iter()
            .fold(0, |wide, &level| wide | level);
    }
    packed
}

/// Writes the rounded averages of the `width` by `height` samples of `a` and
/// `b`, whose rows are `stride` apart, to `out`, for widths 4, 8 and 16 and
/// up to 16 rows.
pub(crate) fn average_rows(
    out: &mut [u8],
    out_stride: usize,
    [a, b]: [&[u8]; 2],
    stride: usize,
    (width, height): (usize, usize),
) -> Result<()> {
    #[cfg(all(target_arch = "x86_64", not(feature = "scalar")))]
    if let Some(simd) = arithmetic() {
        return simd
            .average_rows(out, out_stride, [a, b], stride, (width, height))
            .ok_or(Error::Internal);
    }
    average_rows_scalar(out, out_stride, [a, b], stride, (width, height))
}

pub(crate) fn average_rows_scalar(
    out: &mut [u8],
    out_stride: usize,
    [a, b]: [&[u8]; 2],
    stride: usize,
    (width, height): (usize, usize),
) -> Result<()> {
    if !matches!(width, 4 | 8 | 16)
        || !(1..=16).contains(&height)
        || out_stride < width
        || stride < width
    {
        return Err(Error::Internal);
    }
    let extent = |stride: usize| (height - 1).checked_mul(stride)?.checked_add(width);
    let out = extent(out_stride)
        .and_then(|extent| out.get_mut(..extent))
        .ok_or(Error::Internal)?;
    let within = |plane: &[u8]| extent(stride).is_some_and(|extent| extent <= plane.len());
    if !within(a) || !within(b) {
        return Err(Error::Internal);
    }
    for (out, (a, b)) in out
        .chunks_mut(out_stride)
        .zip(a.chunks(stride).zip(b.chunks(stride)))
    {
        for (out, (&a, &b)) in out.iter_mut().zip(a.iter().zip(b)).take(width) {
            *out = average(a, b);
        }
    }
    Ok(())
}

/// Moves the bytes of each word of `columns` down by one and puts the rounded
/// mean of its 4x4 block of the four `rows` in the top byte. A row holds four
/// samples for each word.
pub(crate) fn quarter_row(rows: [&[u8]; 4], columns: &mut [u32]) -> Result<()> {
    #[cfg(all(target_arch = "x86_64", not(feature = "scalar")))]
    if let Some(simd) = arithmetic() {
        return simd.quarter_row(rows, columns).ok_or(Error::Internal);
    }
    quarter_row_scalar(rows, columns)
}

pub(crate) fn quarter_row_scalar(rows: [&[u8]; 4], columns: &mut [u32]) -> Result<()> {
    let samples = columns.len().checked_mul(4).ok_or(Error::Internal)?;
    if rows.iter().any(|row| row.len() != samples) {
        return Err(Error::Internal);
    }
    let [a, b, c, d] = rows.map(|row| row.chunks_exact(4));
    for (column, (((a, b), c), d)) in columns.iter_mut().zip(a.zip(b).zip(c).zip(d)) {
        let sum: u32 = [a, b, c, d]
            .into_iter()
            .flatten()
            .map(|&v| u32::from(v))
            .sum();
        *column = *column >> 8 | ((sum + 8) / 16) << 24;
    }
    Ok(())
}

/// The coefficients of `transform8::Forward` of the 8x8 residual at `at`.
pub(crate) fn forward8(
    source: &[u8],
    predicted: &[u8],
    at: usize,
    stride: usize,
) -> Result<[i32; 64]> {
    let (source, predicted) = square(source, predicted, at, stride, 8)?;
    #[cfg(all(target_arch = "x86_64", not(feature = "scalar")))]
    if let Some(simd) = arithmetic() {
        return simd
            .forward8(source, predicted, stride)
            .ok_or(Error::Internal);
    }
    crate::transform8::forward_scalar(source, predicted, stride)
}

/// The `width` by `width` areas at `at` of both planes, for widths 4, 8
/// and 16 and a stride of at least the width.
fn square<'a>(
    source: &'a [u8],
    predicted: &'a [u8],
    at: usize,
    stride: usize,
    width: usize,
) -> Result<(&'a [u8], &'a [u8])> {
    if !matches!(width, 4 | 8 | 16) || stride < width {
        return Err(Error::Internal);
    }
    let extent = (width - 1)
        .checked_mul(stride)
        .and_then(|n| n.checked_add(width))
        .ok_or(Error::Internal)?;
    let area = |plane: &'a [u8]| {
        plane
            .get(at..)
            .and_then(|s| s.get(..extent))
            .ok_or(Error::Internal)
    };
    Ok((area(source)?, area(predicted)?))
}

/// The sum of squared differences of a `width` by `width` area.
pub(crate) fn ssd(
    source: &[u8],
    predicted: &[u8],
    at: usize,
    stride: usize,
    width: usize,
) -> Result<u64> {
    let (source, predicted) = square(source, predicted, at, stride, width)?;
    #[cfg(all(target_arch = "x86_64", not(feature = "scalar")))]
    if let Some(simd) = arithmetic() {
        return simd
            .ssd(source, predicted, stride, width)
            .ok_or(Error::Internal);
    }
    ssd_scalar(source, predicted, stride, width)
}

pub(crate) fn ssd_scalar(
    source: &[u8],
    predicted: &[u8],
    stride: usize,
    width: usize,
) -> Result<u64> {
    let mut sum = 0u64;
    for y in 0..width {
        let start = y * stride;
        let a = source.get(start..start + width).ok_or(Error::Internal)?;
        let b = predicted.get(start..start + width).ok_or(Error::Internal)?;
        for (&a, &b) in a.iter().zip(b) {
            let d = u64::from(a.abs_diff(b));
            sum += d * d;
        }
    }
    Ok(sum)
}

/// The SATD of one 4x4 block of raster samples.
pub(crate) fn satd4(source: &[u8; 16], predicted: &[u8; 16]) -> Result<u64> {
    #[cfg(all(target_arch = "x86_64", not(feature = "scalar")))]
    if let Some(simd) = arithmetic() {
        return Ok(simd.satd4(source, predicted));
    }
    crate::transform::satd(source, predicted, 0, 4)
}

pub(crate) fn satd(
    source: &[u8],
    predicted: &[u8],
    at: usize,
    stride: usize,
    width: usize,
) -> Result<u64> {
    let (source, predicted) = square(source, predicted, at, stride, width)?;
    #[cfg(all(target_arch = "x86_64", not(feature = "scalar")))]
    if let Some(simd) = arithmetic() {
        return simd
            .satd(source, predicted, stride, width)
            .ok_or(Error::Internal);
    }
    let mut sum = 0;
    for y in (0..width).step_by(4) {
        for x in (0..width).step_by(4) {
            sum += crate::transform::satd(source, predicted, y * stride + x, stride)?;
        }
    }
    Ok(sum)
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::indexing_slicing)]
mod tests {
    use super::*;
    use crate::transform::SCAN;

    #[test]
    fn packed_blocks_hold_the_saturated_levels_in_scanning_order() {
        const WIDE: [i32; 12] = [
            i32::MIN,
            i32::MIN + 1,
            i32::MAX,
            -65_536,
            65_536,
            65_535,
            -32_768,
            32_767,
            -256,
            256,
            -255,
            254,
        ];
        let mut seed = 0x9e37_79b9u32;
        let mut next = || {
            seed ^= seed << 13;
            seed ^= seed >> 17;
            seed ^= seed << 5;
            seed
        };
        for round in 0..4000 {
            let mut block = || -> [i32; 16] {
                std::array::from_fn(|_| match (next() % 8, round % 4) {
                    (0..5, _) => 0,
                    (5, _) => (next() % 5) as i32 - 2,
                    (6, 3) => WIDE[next() as usize % WIDE.len()],
                    _ => (next() % 520) as i32 - 260,
                })
            };
            let luma: [[i32; 16]; 16] = std::array::from_fn(|_| block());
            let chroma: [[[i32; 16]; 4]; 2] =
                std::array::from_fn(|_| std::array::from_fn(|_| block()));
            let want = |levels: &[i32; 16]| {
                let level = |i: usize| levels[SCAN[i]].unsigned_abs().min(255) as u8;
                let coded = (0..16)
                    .filter(|&i| level(i) != 0)
                    .map(|i| 1 << i)
                    .sum::<u16>();
                (std::array::from_fn(level), coded)
            };
            for levels in luma.iter().chain(chroma.as_flattened()) {
                assert_eq!(pack(levels), want(levels));
                assert_eq!(pack_scalar(levels), want(levels));
            }
            for separate_dc in [false, true] {
                for packed in [
                    pack_macroblock(&luma, &chroma, separate_dc),
                    pack_macroblock_scalar(&luma, &chroma, separate_dc),
                ] {
                    let mut groups = [(0, 0); 6];
                    for (k, levels) in luma.iter().chain(chroma.as_flattened()).enumerate() {
                        let mut levels = *levels;
                        if separate_dc || k >= 16 {
                            levels[0] = 0;
                        }
                        assert_eq!(packed.block(k), Some(want(&levels)), "{round} {k}");
                        for level in want(&levels).0 {
                            groups[k / 4].0 += usize::from(level != 0);
                            groups[k / 4].1 |= level;
                        }
                    }
                    assert_eq!(packed.block(24), None);
                    assert_eq!(packed.groups(), groups, "{round}");
                }
            }
        }
    }

    #[test]
    fn quarter_rows_hold_the_rounded_means_of_four_rows_of_blocks() {
        let sample = |x: usize, y: usize| (x * 37 + y * 101 + x * y % 251) as u8;
        for width in 0..=70 {
            let mut columns = vec![0x0403_0201u32; width];
            let mut want = columns.clone();
            for top in (0..24).step_by(4) {
                let rows: [Vec<u8>; 4] = std::array::from_fn(|row| {
                    (0..width * 4)
                        .map(|x| match top {
                            0 => 0,
                            4 => 255,
                            _ => sample(x, top + row),
                        })
                        .collect()
                });
                let rows = rows.each_ref().map(Vec::as_slice);
                for (x, word) in want.iter_mut().enumerate() {
                    let block = rows.iter().flat_map(|row| &row[x * 4..x * 4 + 4]);
                    let mean = (block.map(|&v| u32::from(v)).sum::<u32>() + 8) / 16;
                    let [_, a, b, c] = word.to_le_bytes();
                    *word = u32::from_le_bytes([a, b, c, mean as u8]);
                }
                assert_eq!(quarter_row(rows, &mut columns), Ok(()));
                assert_eq!(columns, want, "{width} {top}");
                for k in 0..4 {
                    let mut rows = rows;
                    rows[k] = &rows[k][..(width * 4).saturating_sub(1)];
                    let refused = if width == 0 {
                        Ok(())
                    } else {
                        Err(Error::Internal)
                    };
                    assert_eq!(quarter_row(rows, &mut columns), refused);
                    assert_eq!(columns, want);
                }
            }
        }
    }

    #[test]
    fn block_satd_matches_the_area_satd() {
        let mut seed = 0x9e37_79b9_7f4a_7c15u64;
        let mut next = || {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            seed as u8
        };
        #[cfg(all(target_arch = "x86_64", not(feature = "scalar")))]
        if std::is_x86_feature_detected!("avx2") {
            assert!(
                arithmetic().is_some(),
                "AVX2 hosts must test the vector SATD"
            );
        }
        let mut cases = Vec::new();
        for pattern in 0..1u32 << 16 {
            let a: [u8; 16] = std::array::from_fn(|k| if pattern >> k & 1 != 0 { 255 } else { 0 });
            cases.push((a, a.map(|v| 255 - v)));
            cases.push((a, [0; 16]));
            cases.push(([0; 16], a));
        }
        cases.extend((0..2000).map(|_| {
            (
                std::array::from_fn(|_| next()),
                std::array::from_fn(|_| next()),
            )
        }));
        for (a, b) in cases {
            let want = crate::transform::satd(&a, &b, 0, 4).unwrap();
            assert_eq!(satd4(&a, &b), Ok(want));
            assert_eq!(satd(&a, &b, 0, 4, 4), Ok(want));
        }
    }

    #[test]
    fn averaged_rows_round_up_and_leave_other_samples() {
        for width in [4, 8, 16] {
            for height in 1..=16 {
                let extent = (height - 1) * 40 + width;
                let a: Vec<u8> = (0..extent).map(|i| (i * 167 + i / 7) as u8).collect();
                let b: Vec<u8> = (0..extent).map(|i| (i * 59 + 13) as u8).collect();
                let mut out = vec![7; (height - 1) * 21 + width];
                let len = out.len();
                let want: Vec<u8> = (0..len)
                    .map(|i| {
                        let (y, x) = (i / 21, i % 21);
                        if x < width {
                            let at = y * 40 + x;
                            (u16::from(a[at]) + u16::from(b[at])).div_ceil(2) as u8
                        } else {
                            7
                        }
                    })
                    .collect();
                let shape = (width, height);
                assert_eq!(average_rows(&mut out, 21, [&a, &b], 40, shape), Ok(()));
                assert_eq!(out, want);
                let refused = Err(Error::Internal);
                let short = &a[..extent - 1];
                assert_eq!(average_rows(&mut out, 21, [short, &b], 40, shape), refused);
                assert_eq!(average_rows(&mut out, 21, [&b, short], 40, shape), refused);
                let short = &mut out[..len - 1];
                assert_eq!(average_rows(short, 21, [&a, &b], 40, shape), refused);
                assert_eq!(out, want);
            }
        }
    }

    #[test]
    fn squared_differences_match_the_scalar_sum_and_refuse_bad_areas() {
        let buffer: Vec<u8> = (0..4096usize).map(|i| (i * 167 + i / 7) as u8).collect();
        for width in [4, 8, 16] {
            for stride in [width, width + 1, 24, 48] {
                let extent = (width - 1) * stride + width;
                for at in [0, 1, 5, 31] {
                    let a = &buffer[..at + extent];
                    let b = &buffer[100..100 + at + extent];
                    let want = ssd_scalar(&a[at..], &b[at..], stride, width).unwrap();
                    let mut naive = 0;
                    for y in 0..width {
                        for x in 0..width {
                            let d =
                                u64::from(a[at + y * stride + x].abs_diff(b[at + y * stride + x]));
                            naive += d * d;
                        }
                    }
                    assert_eq!(want, naive);
                    assert_eq!(ssd(a, b, at, stride, width), Ok(want));
                    assert_eq!(
                        ssd(&a[..a.len() - 1], b, at, stride, width),
                        Err(Error::Internal)
                    );
                    assert_eq!(
                        ssd(a, &b[..b.len() - 1], at, stride, width),
                        Err(Error::Internal)
                    );
                }
            }
            let white = vec![255; (width - 1) * 32 + width];
            let black = vec![0; white.len()];
            let most = (width * width * 255 * 255) as u64;
            assert_eq!(ssd(&white, &black, 0, 32, width), Ok(most));
            assert_eq!(ssd(&black, &white, 0, 32, width), Ok(most));
            assert_eq!(
                ssd(&white, &black, 0, width - 1, width),
                Err(Error::Internal)
            );
        }
        assert_eq!(ssd(&buffer, &buffer, 0, 16, 12), Err(Error::Internal));
    }

    #[test]
    fn averaged_four_candidate_sad_sums_rounded_up_means_and_refuses_unadmitted_shapes() {
        let mut seed = 0x3c6e_f372_fe94_f82bu64;
        let mut next = || {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            seed
        };
        let buffer: Vec<u8> = (0..1 << 15).map(|_| next() as u8).collect();
        for width in [4, 8, 16] {
            for height in 1..=16 {
                for (source_stride, stride) in [(width, width), (21, 80), (16, 1984)] {
                    let extent = |stride: usize| (height - 1) * stride + width;
                    let source = &buffer[..extent(source_stride)];
                    let offsets = [1, 2, 3, 4, 5, 6, 7, 8].map(|_| (next() % 2048) as usize);
                    let pair = |k: usize| {
                        [offsets[2 * k], offsets[2 * k + 1]].map(|o| &buffer[o..o + extent(stride)])
                    };
                    let candidates = [pair(0), pair(1), pair(2), pair(3)];
                    let want = candidates.map(|[a, b]| {
                        (0..height)
                            .flat_map(|y| (0..width).map(move |x| (y, x)))
                            .map(|(y, x)| {
                                let mean = (u32::from(a[y * stride + x])
                                    + u32::from(b[y * stride + x]))
                                .div_ceil(2);
                                u64::from(u32::from(source[y * source_stride + x]).abs_diff(mean))
                            })
                            .sum::<u64>()
                    });
                    assert_eq!(
                        sad_x4_avg(source, source_stride, candidates, stride, (width, height)),
                        Ok(want)
                    );
                    let [a, ..] = candidates;
                    let short = [&a[0][..a[0].len() - 1], a[1]];
                    assert_eq!(
                        sad_x4_avg(
                            source,
                            source_stride,
                            [short, a, a, a],
                            stride,
                            (width, height)
                        ),
                        Err(Error::Internal)
                    );
                }
            }
        }
        let block = [0u8; 16 * 17];
        for (width, height) in [(2, 4), (12, 4), (32, 4), (4, 0), (4, 17)] {
            assert_eq!(
                sad_x4_avg(&block, 16, [[&block[..]; 2]; 4], 16, (width, height)),
                Err(Error::Internal)
            );
        }
    }

    #[test]
    fn satd_matches_scalar_for_every_full_swing_4x4_pattern() -> Result<()> {
        let b = [0; 16];
        for bits in 0..=u16::MAX {
            let a = std::array::from_fn::<_, 16, _>(|i| if bits & (1 << i) == 0 { 0 } else { 255 });
            assert_eq!(satd(&a, &b, 0, 4, 4), crate::transform::satd(&a, &b, 0, 4));
        }
        Ok(())
    }

    #[test]
    fn satd_matches_scalar_for_square_sizes_strides_and_extents() -> Result<()> {
        let mut seed = 0xcad28563147e9b0fu64;
        for width in [4, 8, 16] {
            for padding in [0, 1, 5, 31] {
                let stride = width + padding;
                for offset in 0..32 {
                    let extent = offset + (width - 1) * stride + width;
                    for pattern in 0..20 {
                        let mut a = vec![0; extent];
                        let mut b = vec![0; extent];
                        for (i, (a, b)) in a.iter_mut().zip(&mut b).enumerate() {
                            seed ^= seed << 13;
                            seed ^= seed >> 7;
                            seed ^= seed << 17;
                            *a = match pattern {
                                0 => 0,
                                1 => 255,
                                2 => {
                                    if i % 2 == 0 {
                                        255
                                    } else {
                                        0
                                    }
                                }
                                3 => {
                                    if i / stride % 2 == 0 {
                                        255
                                    } else {
                                        0
                                    }
                                }
                                _ => seed as u8,
                            };
                            *b = if pattern < 4 {
                                255 - *a
                            } else {
                                (seed >> 32) as u8
                            };
                        }
                        let mut want = 0;
                        for y in (0..width).step_by(4) {
                            for x in (0..width).step_by(4) {
                                want += crate::transform::satd(
                                    &a,
                                    &b,
                                    offset + y * stride + x,
                                    stride,
                                )?;
                            }
                        }
                        assert_eq!(satd(&a, &b, offset, stride, width), Ok(want));
                        #[cfg(all(target_arch = "x86_64", not(feature = "scalar")))]
                        if let Some(simd) = arithmetic() {
                            assert_eq!(
                                simd.satd(
                                    a.get(offset..).ok_or(Error::Internal)?,
                                    b.get(offset..).ok_or(Error::Internal)?,
                                    stride,
                                    width
                                ),
                                Some(want)
                            );
                        }
                        assert_eq!(
                            satd(
                                a.get(..extent - 1).ok_or(Error::Internal)?,
                                &b,
                                offset,
                                stride,
                                width
                            ),
                            Err(Error::Internal)
                        );
                        assert_eq!(
                            satd(
                                &a,
                                b.get(..extent - 1).ok_or(Error::Internal)?,
                                offset,
                                stride,
                                width
                            ),
                            Err(Error::Internal)
                        );
                    }
                }
            }
        }
        for (at, stride, width) in [
            (0, 4, 0),
            (0, 4, 3),
            (0, 3, 4),
            (usize::MAX, 4, 4),
            (0, usize::MAX, 4),
        ] {
            assert_eq!(
                satd(&[0; 256], &[0; 256], at, stride, width),
                Err(Error::Internal)
            );
            #[cfg(all(target_arch = "x86_64", not(feature = "scalar")))]
            if let Some(simd) = arithmetic() {
                assert_eq!(simd.satd(&[], &[], stride, width), None);
            }
        }
        Ok(())
    }

    #[test]
    fn sad_matches_scalar_on_extremes_random_unaligned_and_final_byte_rows() {
        let mut seed = 0x98f2d65b3a17c40du64;
        for len in 0..=16 {
            for offset in 0..32 {
                for _ in 0..32 {
                    let mut a = vec![0; offset + len];
                    let mut b = a.clone();
                    for v in a.iter_mut().chain(&mut b) {
                        seed ^= seed << 13;
                        seed ^= seed >> 7;
                        seed ^= seed << 17;
                        *v = seed as u8;
                    }
                    let a = &a[offset..];
                    let b = &b[offset..];
                    let want = a
                        .iter()
                        .zip(b)
                        .map(|(&a, &b)| u64::from(a.abs_diff(b)))
                        .sum();
                    assert_eq!(sad(a, b), Ok(want));
                    #[cfg(all(target_arch = "x86_64", not(feature = "scalar")))]
                    if let Some(simd) = crate::simd::Avx2::detect() {
                        assert_eq!(simd.sad(a, b), want);
                    }
                }
            }
            for a in 0..=255u8 {
                for b in [0, 1, 127, 128, 254, 255] {
                    assert_eq!(
                        sad(&vec![a; len], &vec![b; len]),
                        Ok(u64::from(a.abs_diff(b)) * len as u64)
                    );
                }
            }
        }
        assert_eq!(sad(&[0; 17], &[0; 17]), Err(Error::Internal));
        assert_eq!(sad(&[0; 16], &[0; 15]), Err(Error::Internal));
    }

    #[test]
    fn four_candidate_sad_matches_per_row_sums_and_admits_exact_extents() {
        let mut seed = 0x51f1_5e3c_a2b4_9d07u64;
        let mut next = || {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            seed
        };
        let naive = |a: &[u8], sa: usize, b: &[u8], sb: usize, w: usize, h: usize| -> u64 {
            (0..h)
                .flat_map(|y| (0..w).map(move |x| (y, x)))
                .map(|(y, x)| u64::from(a[y * sa + x].abs_diff(b[y * sb + x])))
                .sum()
        };
        for width in [4, 8, 16] {
            for height in 1..=16 {
                for (source_stride, stride) in [(21, 21), (16, 704), (width, width), (37, 96)] {
                    if source_stride < width {
                        continue;
                    }
                    for round in 0..24 {
                        let extent = |s: usize| (height - 1) * s + width;
                        let mut source = vec![0; extent(source_stride) + 3];
                        let mut plane = vec![0; extent(stride) + 64];
                        for v in source.iter_mut().chain(&mut plane) {
                            *v = match round {
                                0 => 0,
                                1 => 255,
                                _ => next() as u8,
                            };
                        }
                        if round == 1 {
                            plane.fill(0);
                        }
                        let offsets =
                            [0, 1, 17, 63].map(|o| o % (plane.len() - extent(stride) + 1));
                        let blocks = offsets.map(|o| &plane[o..o + extent(stride)]);
                        let source = &source[3..];
                        let want =
                            blocks.map(|b| naive(source, source_stride, b, stride, width, height));
                        let got = sad_x4(source, source_stride, blocks, stride, (width, height));
                        assert_eq!(got, Ok(want), "{width}x{height} {source_stride} {stride}");
                        let short = [
                            blocks[0],
                            blocks[1],
                            &blocks[2][..extent(stride) - 1],
                            blocks[3],
                        ];
                        assert_eq!(
                            sad_x4(source, source_stride, short, stride, (width, height)),
                            Err(Error::Internal)
                        );
                        assert_eq!(
                            sad_x4(
                                &source[..extent(source_stride) - 1],
                                source_stride,
                                blocks,
                                stride,
                                (width, height)
                            ),
                            Err(Error::Internal)
                        );
                    }
                }
            }
        }
        let block = [0u8; 16 * 21];
        for (width, height) in [(2, 4), (12, 8), (16, 0), (16, 17), (8, 0), (4, 17), (0, 1)] {
            assert_eq!(
                sad_x4(&block, 21, [&block; 4], 21, (width, height)),
                Err(Error::Internal)
            );
        }
        assert_eq!(
            sad_x4(&block, 15, [&block; 4], 21, (16, 4)),
            Err(Error::Internal)
        );
        assert_eq!(
            sad_x4(&block, 21, [&block; 4], 7, (8, 4)),
            Err(Error::Internal)
        );
    }

    #[test]
    fn four_candidate_sad_dispatch_matches_naive_sums_on_random_shapes() {
        let mut seed = 0xdead_beef_cafe_f00du64;
        let mut next = || {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            seed
        };
        let mut buffer = vec![0u8; 40_000];
        let mut admitted_calls = 0;
        for round in 0..20_000 {
            for v in buffer.iter_mut().take(4096) {
                *v = next() as u8;
            }
            if round % 1000 == 0 {
                for v in buffer.iter_mut() {
                    *v = next() as u8;
                }
            }
            let w = (next() % 20) as usize;
            let h = (next() % 18) as usize;
            let ss = w + (next() % 30) as usize;
            let cs = w + (next() % 30) as usize;
            let extent = |s: usize| h.saturating_sub(1) * s + w;
            let length = |e: usize, r: u64| e.saturating_add_signed((r % 3) as isize - 1);
            let at = (next() % 64) as usize;
            let source = &buffer[at..at + length(extent(ss), next())];
            let candidates = [0, 1, 2, 3].map(|_| {
                let at = 64 + (next() % 8192) as usize;
                &buffer[at..at + length(extent(cs), next())]
            });
            let admitted = matches!(w, 4 | 8 | 16)
                && (1..=16).contains(&h)
                && source.len() >= extent(ss)
                && candidates.iter().all(|c| c.len() >= extent(cs));
            let want = if admitted {
                admitted_calls += 1;
                Ok(candidates.map(|c| {
                    (0..h)
                        .flat_map(|y| (0..w).map(move |x| (y, x)))
                        .map(|(y, x)| u64::from(source[y * ss + x].abs_diff(c[y * cs + x])))
                        .sum::<u64>()
                }))
            } else {
                Err(Error::Internal)
            };
            assert_eq!(
                sad_x4(source, ss, candidates, cs, (w, h)),
                want,
                "{w}x{h} {ss} {cs}"
            );
        }
        assert!(admitted_calls > 200);
    }

    #[test]
    fn block_sad_admits_width_once_and_reads_exactly_width_bytes_per_row() {
        assert!(Sad::new(17).is_err());
        let mut seed = 0x3c6e_f372_fe94_f82bu64;
        for width in 0..=16 {
            let block = Sad::new(width).unwrap();
            for _ in 0..256 {
                let mut a = [0; 24];
                let mut b = [0; 24];
                for v in a.iter_mut().chain(&mut b) {
                    seed ^= seed << 13;
                    seed ^= seed >> 7;
                    seed ^= seed << 17;
                    *v = seed as u8;
                }
                let want = a[..width]
                    .iter()
                    .zip(&b[..width])
                    .map(|(&a, &b)| u64::from(a.abs_diff(b)))
                    .sum();
                assert_eq!(block.row(&a, &b), Ok(want));
                assert_eq!(block.row(&a[..width], &b[..width]), Ok(want));
                assert_eq!(sad(&a[..width], &b[..width]), Ok(want));
                if width > 0 {
                    assert_eq!(block.row(&a[..width - 1], &b), Err(Error::Internal));
                    assert_eq!(block.row(&a, &b[..width - 1]), Err(Error::Internal));
                }
            }
        }
    }

    #[test]
    fn scalar_feature_overrides_pixel_dispatch() {
        #[cfg(feature = "scalar")]
        assert!(!pixels().uses_simd());
        #[cfg(all(target_arch = "x86_64", not(feature = "scalar")))]
        {
            assert_eq!(pixels().uses_simd(), std::is_x86_feature_detected!("avx2"));
            assert_eq!(
                arithmetic().is_some(),
                std::is_x86_feature_detected!("avx2")
            );
        }
    }
}
