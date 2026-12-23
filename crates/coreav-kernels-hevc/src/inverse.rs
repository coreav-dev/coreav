use crate::tables::{DCT_BASIS, DST_BASIS};
use crate::{BitDepth, Block, BlockMut, Error};

pub(crate) struct Scratch<const N: usize> {
    scaled: [[i32; N]; N],
    intermediate: [[i32; N]; N],
}

/// The already-derived inverse transform path for a transform unit.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum InverseTransform {
    /// Integer inverse DCT for chroma or a luma block larger than 4x4.
    Dct,
    /// The 4x4 intra-luma integer inverse DST.
    IntraLumaDst4,
    /// Transform skip: inverse scale and shift, but no matrix multiplication.
    Skip,
    /// Transquant bypass: coefficients are residuals; no scaling or shifting.
    Bypass,
}

/// Controls for inverse scaling and transformation, with syntax resolved by the caller.
#[derive(Clone, Copy, Debug)]
pub struct Reconstruction {
    /// Sample depth of the component.
    pub depth: BitDepth,
    /// Transform selection, including skip and bypass distinctions.
    pub transform: InverseTransform,
    /// Effective component QP after depth offset and chroma-QP derivation (8.6.1).
    pub qp: u8,
}

#[expect(clippy::indexing_slicing, reason = "compile-time table construction")]
const fn dct<const N: usize>() -> [[i32; N]; N] {
    let mut matrix = [[0; N]; N];
    let mut frequency = 0;
    while frequency < N {
        let mut position = 0;
        while position < N {
            matrix[frequency][position] = DCT_BASIS[frequency * (32 / N)][position] as i32;
            position += 1;
        }
        frequency += 1;
    }
    matrix
}

#[expect(clippy::indexing_slicing, reason = "compile-time table construction")]
const fn dst() -> [[i32; 4]; 4] {
    let mut matrix = [[0; 4]; 4];
    let mut frequency = 0;
    while frequency < 4 {
        let mut position = 0;
        while position < 4 {
            matrix[frequency][position] = DST_BASIS[frequency][position] as i32;
            position += 1;
        }
        frequency += 1;
    }
    matrix
}

pub(crate) const DST_4: [[i32; 4]; 4] = dst();
pub(crate) const DCT_4: [[i32; 4]; 4] = dct();
pub(crate) const DCT_8: [[i32; 8]; 8] = dct();
pub(crate) const DCT_16: [[i32; 16]; 16] = dct();
pub(crate) const DCT_32: [[i32; 32]; 32] = dct();

/// Converts quantized coefficient levels into residual samples (H.265 8.6.2–8.6.4).
///
/// `scaling` contains at least `N*N` nonzero, fully expanded, row-major effective
/// scaling factors, including the substituted DC factor. A disabled scaling list
/// is supplied as all 16s. Bypass ignores `scaling` and `qp` entirely.
/// Main/Main10 transform skip and intra-luma DST are valid only at 4x4.
/// Coefficients and residuals use independent checked strides; their sizes must
/// agree. The signed-16 coefficient domain and intermediate clipping implement
/// the non-extended transform range. Padding is unchanged.
/// Invalid inputs are rejected before output writes.
pub fn inverse_residual(
    config: Reconstruction,
    coefficients: Block<'_, i16>,
    scaling: &[u8],
    output: BlockMut<'_, i32>,
) -> Result<(), Error> {
    inverse(config, coefficients, scaling, output, true)
}

/// Scales and transforms coefficient levels and adds the residual to `samples`, clipping to
/// the sample depth (H.265 8.6.2-8.6.4 and equation 8-325).
///
/// `scaling` follows [`inverse_residual`]; `None` stands for a disabled scaling list. The
/// block's current samples are its prediction and must fit the depth. Invalid inputs are
/// rejected before any sample is written, and padding is untouched.
pub fn reconstruct_residual(
    config: Reconstruction,
    coefficients: Block<'_, i16>,
    scaling: Option<&[u8]>,
    samples: BlockMut<'_, u16>,
) -> Result<(), Error> {
    #[cfg(all(not(feature = "scalar"), target_arch = "x86_64"))]
    if !matches!(
        config.transform,
        InverseTransform::Skip | InverseTransform::Bypass
    ) && let Some(vector) = crate::simd::Avx2::detect()
    {
        if coefficients.size != samples.size {
            return Err(Error::BlockSize);
        }
        let n = coefficients.size.side();
        if config.transform == InverseTransform::IntraLumaDst4 && n != 4 {
            return Err(Error::Transform);
        }
        let scaling = check_scaling(config, n, scaling)?;
        let quantizer = Quantizer::new(config, coefficients.size);
        let max = config.depth.max_sample();
        return match n {
            4 => vector.reconstruct_4(
                config.transform == InverseTransform::IntraLumaDst4,
                quantizer,
                coefficients,
                scaling,
                samples,
                max,
            ),
            8 => vector.reconstruct::<8>(quantizer, coefficients, scaling, samples, max),
            16 => vector.reconstruct::<16>(quantizer, coefficients, scaling, samples, max),
            _ => vector.reconstruct::<32>(quantizer, coefficients, scaling, samples, max),
        };
    }
    reconstruct_residual_scalar(config, coefficients, scaling, samples)
}

#[doc(hidden)]
pub fn reconstruct_residual_scalar(
    config: Reconstruction,
    coefficients: Block<'_, i16>,
    scaling: Option<&[u8]>,
    samples: BlockMut<'_, u16>,
) -> Result<(), Error> {
    let size = coefficients.size;
    if size != samples.size {
        return Err(Error::BlockSize);
    }
    let mut residual = [0; 32 * 32];
    inverse(
        config,
        coefficients,
        scaling.unwrap_or(&FLAT),
        BlockMut::new(&mut residual, size.side(), size)?,
        false,
    )?;
    add_in_place_scalar(
        config.depth,
        Block::new(&residual, size.side(), size)?,
        samples,
    )
}

static FLAT: [u8; 32 * 32] = [16; 32 * 32];

fn check_scaling(config: Reconstruction, n: usize, scaling: Option<&[u8]>) -> Result<&[u8], Error> {
    if config.qp > 51 + 6 * (config.depth.bits() - 8) {
        return Err(Error::Qp);
    }
    let Some(scaling) = scaling else {
        return Ok(&FLAT);
    };
    let scaling = scaling.get(..n * n).ok_or(Error::Buffer)?;
    if scaling.contains(&0) {
        return Err(Error::Scaling);
    }
    Ok(scaling)
}

#[cfg(any(test, feature = "test-support"))]
#[doc(hidden)]
pub fn inverse_residual_scalar(
    config: Reconstruction,
    coefficients: Block<'_, i16>,
    scaling: &[u8],
    output: BlockMut<'_, i32>,
) -> Result<(), Error> {
    inverse(config, coefficients, scaling, output, false)
}

#[derive(Clone, Copy)]
pub(crate) struct Quantizer {
    pub(crate) level_scale: i32,
    pub(crate) left: u32,
    pub(crate) right: u32,
    pub(crate) shift: u32,
}

impl Quantizer {
    fn new(config: Reconstruction, size: crate::BlockSize) -> Self {
        Self {
            level_scale: match config.qp % 6 {
                0 => 40,
                1 => 45,
                2 => 51,
                3 => 57,
                4 => 64,
                _ => 72,
            },
            left: u32::from(config.qp / 6),
            right: u32::from(config.depth.bits()) + size.log2() - 5,
            shift: 20 - u32::from(config.depth.bits()),
        }
    }
}

fn inverse(
    config: Reconstruction,
    coefficients: Block<'_, i16>,
    scaling: &[u8],
    mut output: BlockMut<'_, i32>,
    _automatic: bool,
) -> Result<(), Error> {
    if coefficients.size != output.size {
        return Err(Error::BlockSize);
    }
    let n = coefficients.size.side();
    if matches!(
        config.transform,
        InverseTransform::Skip | InverseTransform::IntraLumaDst4
    ) && n != 4
    {
        return Err(Error::Transform);
    }
    if config.transform == InverseTransform::Bypass {
        for y in 0..n {
            for x in 0..n {
                output.put(x, y, i32::from(coefficients.at(x, y)?))?;
            }
        }
        return Ok(());
    }
    if config.qp > 51 + 6 * (config.depth.bits() - 8) {
        return Err(Error::Qp);
    }
    let scaling = scaling.get(..n * n).ok_or(Error::Buffer)?;
    if scaling.contains(&0) {
        return Err(Error::Scaling);
    }
    #[cfg(all(not(feature = "scalar"), target_arch = "x86_64"))]
    if let Some(vector) = _automatic.then(crate::simd::Avx2::detect).flatten() {
        let quantizer = Quantizer::new(config, coefficients.size);
        match (n, config.transform) {
            (_, InverseTransform::Skip | InverseTransform::Bypass) => {}
            (4, transform) => {
                return vector.inverse_4(
                    transform == InverseTransform::IntraLumaDst4,
                    quantizer,
                    coefficients,
                    scaling,
                    output,
                );
            }
            (8, _) => return vector.inverse::<8>(quantizer, coefficients, scaling, output),
            (16, _) => return vector.inverse::<16>(quantizer, coefficients, scaling, output),
            _ => return vector.inverse::<32>(quantizer, coefficients, scaling, output),
        }
    }
    match (n, config.transform) {
        (4, InverseTransform::IntraLumaDst4) => {
            transform(config, &DST_4, coefficients, scaling, output)
        }
        (4, _) => transform(config, &DCT_4, coefficients, scaling, output),
        (8, _) => mirrored(config, &DCT_8, coefficients, scaling, output),
        (16, _) => mirrored(config, &DCT_16, coefficients, scaling, output),
        _ => mirrored(config, &DCT_32, coefficients, scaling, output),
    }
}

fn transform<const N: usize>(
    config: Reconstruction,
    matrix: &[[i32; N]; N],
    coefficients: Block<'_, i16>,
    scaling: &[u8],
    output: BlockMut<'_, i32>,
) -> Result<(), Error> {
    multiply::<N, false>(config, matrix, coefficients, scaling, output)
}

fn mirrored<const N: usize>(
    config: Reconstruction,
    matrix: &[[i32; N]; N],
    coefficients: Block<'_, i16>,
    scaling: &[u8],
    output: BlockMut<'_, i32>,
) -> Result<(), Error> {
    multiply::<N, true>(config, matrix, coefficients, scaling, output)
}

fn multiply<const N: usize, const MIRRORED: bool>(
    config: Reconstruction,
    matrix: &[[i32; N]; N],
    coefficients: Block<'_, i16>,
    scaling: &[u8],
    output: BlockMut<'_, i32>,
) -> Result<(), Error> {
    let mut scratch = Scratch::<N> {
        scaled: [[0; N]; N],
        intermediate: [[0; N]; N],
    };
    let quantizer = Quantizer::new(config, coefficients.size);
    let scale_shift = quantizer.right;
    let level_scale = i64::from(quantizer.level_scale);
    let mut rows = 0;
    let mut columns = 0;
    for (y, (scaled, factors)) in scratch
        .scaled
        .iter_mut()
        .zip(scaling.chunks_exact(N))
        .enumerate()
    {
        let levels = coefficients
            .data
            .get(y * coefficients.stride..)
            .and_then(<[i16]>::first_chunk::<N>)
            .ok_or(Error::Buffer)?;
        if levels.iter().fold(0, |any, &level| any | level) == 0 {
            continue;
        }
        for ((value, &level), &factor) in scaled.iter_mut().zip(levels).zip(factors) {
            let product = (i64::from(level) * i64::from(factor) * level_scale) << quantizer.left;
            *value =
                ((product + (1 << (scale_shift - 1))) >> scale_shift).clamp(-32768, 32767) as i32;
        }
        if let Some(last) = scaled.iter().rposition(|&value| value != 0) {
            rows = y + 1;
            columns = columns.max(last + 1);
        }
    }
    let shift = quantizer.shift;
    let round = 1 << (shift - 1);
    if config.transform == InverseTransform::Skip {
        let ts_shift = 5 + coefficients.size.log2();
        for (y, scaled) in scratch.scaled.iter().enumerate() {
            let residuals = output
                .data
                .get_mut(y * output.stride..)
                .and_then(<[i32]>::first_chunk_mut::<N>)
                .ok_or(Error::Buffer)?;
            for (residual, &value) in residuals.iter_mut().zip(scaled) {
                *residual = ((value << ts_shift) + round) >> shift;
            }
        }
        return Ok(());
    }
    if MIRRORED {
        let (even, odd) = scratch.intermediate.split_at_mut(N / 2);
        for (frequency, (scaled, weights)) in
            scratch.scaled.iter().zip(matrix).enumerate().take(rows)
        {
            let parts: &mut [[i32; N]] = if frequency % 2 == 0 { even } else { odd };
            for (index, &weight) in weights.iter().take(N / 2).enumerate() {
                let part = if frequency % 2 == 0 {
                    index
                } else {
                    N / 2 - 1 - index
                };
                let sums = parts.get_mut(part).ok_or(Error::Buffer)?;
                for (sum, &value) in sums.iter_mut().zip(scaled).take(columns) {
                    *sum += weight * value;
                }
            }
        }
        for (low, high) in even.iter_mut().zip(odd.iter_mut().rev()) {
            for (first, second) in low.iter_mut().zip(high.iter_mut()).take(columns) {
                let (sum, difference) = (*first + *second, *first - *second);
                *first = ((sum + 64) >> 7).clamp(-32768, 32767);
                *second = ((difference + 64) >> 7).clamp(-32768, 32767);
            }
        }
    } else {
        for (scaled, weights) in scratch.scaled.iter().zip(matrix).take(rows) {
            for (sums, &weight) in scratch.intermediate.iter_mut().zip(weights) {
                for (sum, &value) in sums.iter_mut().zip(scaled).take(columns) {
                    *sum += weight * value;
                }
            }
        }
        for sums in &mut scratch.intermediate {
            for sum in sums.iter_mut().take(columns) {
                *sum = ((*sum + 64) >> 7).clamp(-32768, 32767);
            }
        }
    }
    for (y, intermediate) in scratch.intermediate.iter().enumerate() {
        let residuals = output
            .data
            .get_mut(y * output.stride..)
            .and_then(<[i32]>::first_chunk_mut::<N>)
            .ok_or(Error::Buffer)?;
        if MIRRORED {
            let mut parts = [[0; N]; 2];
            for (position, (&value, weights)) in
                intermediate.iter().zip(matrix).enumerate().take(columns)
            {
                let part = parts.get_mut(position % 2).ok_or(Error::Buffer)?;
                for (sum, &weight) in part.iter_mut().zip(weights).take(N / 2) {
                    *sum += value * weight;
                }
            }
            let [even, odd] = parts;
            let (low, high) = residuals.split_at_mut(N / 2);
            for ((first, second), (even, odd)) in low
                .iter_mut()
                .zip(high.iter_mut().rev())
                .zip(even.into_iter().zip(odd))
            {
                *first = (even + odd + round) >> shift;
                *second = (even - odd + round) >> shift;
            }
        } else {
            let mut sums = [0; N];
            for (&value, weights) in intermediate.iter().zip(matrix).take(columns) {
                for (sum, &weight) in sums.iter_mut().zip(weights) {
                    *sum += value * weight;
                }
            }
            for (residual, sum) in residuals.iter_mut().zip(sums) {
                *residual = (sum + round) >> shift;
            }
        }
    }
    Ok(())
}

#[expect(clippy::indexing_slicing, reason = "compile-time table check")]
const fn mirror_symmetric<const N: usize>(matrix: &[[i32; N]; N]) -> bool {
    let mut frequency = 0;
    while frequency < N {
        let mut position = 0;
        while position < N {
            let sign = if frequency % 2 == 0 { 1 } else { -1 };
            if matrix[frequency][N - 1 - position] != sign * matrix[frequency][position] {
                return false;
            }
            position += 1;
        }
        frequency += 1;
    }
    true
}

const _: () =
    assert!(mirror_symmetric(&DCT_8) && mirror_symmetric(&DCT_16) && mirror_symmetric(&DCT_32));

/// Clips prediction plus residual to the sample depth (H.265 equation 8-325).
///
/// Sizes must agree; input and output strides may differ. Prediction samples
/// must fit `depth`, residuals may span all of `i32`, and padding is untouched.
/// Invalid inputs are rejected before output writes.
pub fn add_residual(
    depth: BitDepth,
    prediction: Block<'_, u16>,
    residual: Block<'_, i32>,
    output: BlockMut<'_, u16>,
) -> Result<(), Error> {
    if prediction.size != residual.size || prediction.size != output.size {
        return Err(Error::BlockSize);
    }
    #[cfg(all(not(feature = "scalar"), target_arch = "x86_64"))]
    if let Some(vector) = crate::simd::Avx2::detect() {
        return vector.add_residual(prediction, residual, output, depth.max_sample());
    }
    add_scalar(depth, prediction, residual, output)
}

/// Adds a residual to the samples it reconstructs, clipping to the sample depth.
///
/// The block's current samples are the prediction of equation 8-325 and must fit
/// `depth`; residuals may span all of `i32`. Sizes must agree, strides may
/// differ, and padding is untouched. Invalid inputs are rejected before writes.
pub fn add_residual_in_place(
    depth: BitDepth,
    residual: Block<'_, i32>,
    samples: BlockMut<'_, u16>,
) -> Result<(), Error> {
    if residual.size != samples.size {
        return Err(Error::BlockSize);
    }
    #[cfg(all(not(feature = "scalar"), target_arch = "x86_64"))]
    if let Some(vector) = crate::simd::Avx2::detect() {
        return vector.add_residual_in_place(residual, samples, depth.max_sample());
    }
    add_in_place_scalar(depth, residual, samples)
}

#[cfg(any(test, feature = "test-support"))]
#[doc(hidden)]
pub fn add_residual_scalar(
    depth: BitDepth,
    prediction: Block<'_, u16>,
    residual: Block<'_, i32>,
    output: BlockMut<'_, u16>,
) -> Result<(), Error> {
    if prediction.size != residual.size || prediction.size != output.size {
        return Err(Error::BlockSize);
    }
    add_scalar(depth, prediction, residual, output)
}

#[cfg(any(test, feature = "test-support"))]
#[doc(hidden)]
pub fn add_residual_in_place_scalar(
    depth: BitDepth,
    residual: Block<'_, i32>,
    samples: BlockMut<'_, u16>,
) -> Result<(), Error> {
    if residual.size != samples.size {
        return Err(Error::BlockSize);
    }
    add_in_place_scalar(depth, residual, samples)
}

fn add_in_place_scalar(
    depth: BitDepth,
    residual: Block<'_, i32>,
    samples: BlockMut<'_, u16>,
) -> Result<(), Error> {
    let n = samples.size.side();
    let max = depth.max_sample();
    for y in 0..n {
        let row = samples
            .data
            .get(y * samples.stride..y * samples.stride + n)
            .ok_or(Error::Buffer)?;
        if crate::domain::exceeds(row, max) {
            return Err(Error::Sample);
        }
    }
    for y in 0..n {
        let residual = residual
            .data
            .get(y * residual.stride..y * residual.stride + n)
            .ok_or(Error::Buffer)?;
        let row = samples
            .data
            .get_mut(y * samples.stride..y * samples.stride + n)
            .ok_or(Error::Buffer)?;
        for (sample, &residual) in row.iter_mut().zip(residual) {
            *sample = residual
                .saturating_add(i32::from(*sample))
                .clamp(0, i32::from(max)) as u16;
        }
    }
    Ok(())
}

fn add_scalar(
    depth: BitDepth,
    prediction: Block<'_, u16>,
    residual: Block<'_, i32>,
    output: BlockMut<'_, u16>,
) -> Result<(), Error> {
    match (depth.bits(), prediction.size.side()) {
        (8, 4) => add_rows::<4, 255>(prediction, residual, output),
        (8, 8) => add_rows::<8, 255>(prediction, residual, output),
        (8, 16) => add_rows::<16, 255>(prediction, residual, output),
        (8, _) => add_rows::<32, 255>(prediction, residual, output),
        (_, 4) => add_rows::<4, 1023>(prediction, residual, output),
        (_, 8) => add_rows::<8, 1023>(prediction, residual, output),
        (_, 16) => add_rows::<16, 1023>(prediction, residual, output),
        _ => add_rows::<32, 1023>(prediction, residual, output),
    }
}

fn add_rows<const N: usize, const MAX: u16>(
    prediction: Block<'_, u16>,
    residual: Block<'_, i32>,
    output: BlockMut<'_, u16>,
) -> Result<(), Error> {
    for y in 0..N {
        let row = prediction
            .data
            .get(y * prediction.stride..)
            .and_then(<[u16]>::first_chunk::<N>)
            .ok_or(Error::Buffer)?;
        if crate::domain::exceeds(row, MAX) {
            return Err(Error::Sample);
        }
    }
    for y in 0..N {
        let prediction = prediction
            .data
            .get(y * prediction.stride..)
            .and_then(<[u16]>::first_chunk::<N>)
            .ok_or(Error::Buffer)?;
        let residual = residual
            .data
            .get(y * residual.stride..)
            .and_then(<[i32]>::first_chunk::<N>)
            .ok_or(Error::Buffer)?;
        let output = output
            .data
            .get_mut(y * output.stride..)
            .and_then(<[u16]>::first_chunk_mut::<N>)
            .ok_or(Error::Buffer)?;
        for ((&prediction, &residual), sample) in prediction.iter().zip(residual).zip(output) {
            *sample = residual
                .saturating_add(i32::from(prediction))
                .clamp(0, i32::from(MAX)) as u16;
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests;
