use crate::{BitDepth, BlockMut, BlockSize, Component, Error, IntraMode};

/// Main/Main10 intra prediction controls, after syntax and chroma derivation.
#[derive(Clone, Copy, Debug)]
pub struct IntraPrediction {
    /// Sample depth of the component.
    pub depth: BitDepth,
    /// Luma or 4:2:0 chroma filtering rules.
    pub component: Component,
    /// Resolved planar, DC or angular prediction mode.
    pub mode: IntraMode,
    /// The SPS `strong_intra_smoothing_enabled_flag`.
    pub strong_smoothing: bool,
}

fn get<T: Copy>(samples: &[T], index: usize) -> Result<T, Error> {
    samples.get(index).copied().ok_or(Error::Buffer)
}

fn angle(mode: u8) -> i32 {
    match mode {
        2 | 34 => 32,
        3 | 33 => 26,
        4 | 32 => 21,
        5 | 31 => 17,
        6 | 30 => 13,
        7 | 29 => 9,
        8 | 28 => 5,
        9 | 27 => 2,
        11 | 25 => -2,
        12 | 24 => -5,
        13 | 23 => -9,
        14 | 22 => -13,
        15 | 21 => -17,
        16 | 20 => -21,
        17 | 19 => -26,
        18 => -32,
        _ => 0,
    }
}

fn inv_angle(mode: u8) -> i32 {
    match mode {
        11 | 25 => -4096,
        12 | 24 => -1638,
        13 | 23 => -910,
        14 | 22 => -630,
        15 | 21 => -482,
        16 | 20 => -390,
        17 | 19 => -315,
        18 => -256,
        _ => 0,
    }
}

fn angular_ref<T: Copy>(p: &[T], corner: i32, mode: u8, index: i32) -> Result<T, Error> {
    let distance = if index < 0 {
        -((index * inv_angle(mode) + 128) >> 8)
    } else {
        index
    };
    let offset = if mode >= 18 {
        corner + distance
    } else {
        corner - distance
    };
    get(p, usize::try_from(offset).map_err(|_| Error::Buffer)?)
}

/// Predicts a square block using H.265 8.4.4.2, including substitution and filtering.
///
/// The first `4*N+1` references are ordered from `p[-1][2*N-1]` up the left
/// edge to `p[-1][-1]`, then right to `p[2*N-1][-1]`. `None` means unavailable
/// according to the caller's coding-order, slice, tile and constrained-intra rules.
/// Extra references are ignored. Available samples must fit `depth`, which only builds with
/// debug assertions verify.
/// Output padding is unchanged. Invalid inputs are rejected before output writes.
pub fn predict_intra(
    config: IntraPrediction,
    references: &[Option<u16>],
    mut output: BlockMut<'_, u16>,
) -> Result<(), Error> {
    let p = reference_samples(config, references, output.size)?;
    match output.size.side() {
        4 => predict::<4>(config, core::hint::black_box(&p), &mut output),
        8 => predict::<8>(config, core::hint::black_box(&p), &mut output),
        16 => predict::<16>(config, core::hint::black_box(&p), &mut output),
        _ => predict::<32>(config, core::hint::black_box(&p), &mut output),
    }?;
    core::hint::black_box(&mut output);
    match output.size.side() {
        4 => predict::<4>(config, &p, &mut output),
        8 => predict::<8>(config, &p, &mut output),
        16 => predict::<16>(config, &p, &mut output),
        _ => predict::<32>(config, &p, &mut output),
    }
}

type References = [u16; crate::REFERENCE_SAMPLES];
type MainReference = [u16; 98];

/// The references and their unfiltered copy, the left column, the projected reference and
/// the transposed block of a horizontal mode.
const SCRATCH_BYTES: usize = 2 * core::mem::size_of::<References>()
    + core::mem::size_of::<[u16; 32]>()
    + core::mem::size_of::<MainReference>()
    + core::mem::size_of::<[[u16; 32]; 32]>();
const _: () = assert!(SCRATCH_BYTES <= crate::SCRATCH_BYTES);

fn reference_samples(
    config: IntraPrediction,
    references: &[Option<u16>],
    size: BlockSize,
) -> Result<References, Error> {
    let n = size.side();
    let references = references.get(..4 * n + 1).ok_or(Error::Buffer)?;
    let mut p = [0; crate::REFERENCE_SAMPLES];
    let mut available = true;
    for (sample, reference) in p.iter_mut().zip(references) {
        *sample = reference.unwrap_or(0);
        available &= reference.is_some();
    }
    if crate::domain::refuses(&p, config.depth.max_sample()) {
        return Err(Error::Sample);
    }
    if !available {
        let mut previous = references
            .iter()
            .find_map(|&reference| reference)
            .unwrap_or(1 << (config.depth.bits() - 1));
        for (sample, reference) in p.iter_mut().zip(references) {
            previous = reference.unwrap_or(previous);
            *sample = previous;
        }
    }
    let mode = i32::from(config.mode.number());
    let distance = mode.abs_diff(26).min(mode.abs_diff(10));
    let threshold = match n {
        8 => 7,
        16 => 1,
        _ => 0,
    };
    if config.component == Component::Luma && mode != 1 && n != 4 && distance > threshold {
        smooth(config, &mut p, n)?;
    }
    Ok(p)
}

/// Filters every reference but the first and last, by 8.4.4.2.3.
fn smooth(config: IntraPrediction, p: &mut References, n: usize) -> Result<(), Error> {
    let original = *p;
    let [first, quarter, corner, middle, last] = [
        get(&original, 0)?,
        get(&original, n)?,
        get(&original, 2 * n)?,
        get(&original, 3 * n)?,
        get(&original, 4 * n)?,
    ];
    let flat = |end: u16, middle: u16| {
        (i32::from(corner) + i32::from(end) - 2 * i32::from(middle)).abs()
            < (1 << (config.depth.bits() - 5))
    };
    if config.strong_smoothing && n == 32 && flat(last, middle) && flat(first, quarter) {
        let (left, above) = p.split_at_mut_checked(65).ok_or(Error::Buffer)?;
        for (distance, sample) in (0..64u16).zip(left.iter_mut().rev()) {
            *sample = ((64 - distance) * corner + distance * first + 32) >> 6;
        }
        for (distance, sample) in (1..64u16).zip(above) {
            *sample = ((64 - distance) * corner + distance * last + 32) >> 6;
        }
        return Ok(());
    }
    let after = original.get(2..=4 * n).ok_or(Error::Buffer)?;
    let centre = original.get(1..).ok_or(Error::Buffer)?;
    let filtered = p.get_mut(1..).ok_or(Error::Buffer)?;
    for (((sample, &a), &b), &c) in filtered.iter_mut().zip(&original).zip(centre).zip(after) {
        *sample = (a + 2 * b + c + 2) >> 2;
    }
    Ok(())
}

fn row<const N: usize>(samples: &[u16], start: usize) -> Result<&[u16; N], Error> {
    samples
        .get(start..)
        .and_then(|samples| samples.first_chunk())
        .ok_or(Error::Buffer)
}

/// Every weighted sum below stays under 65,536: the weights of one sample add up to at most
/// 64, rounding adds at most 32, and samples are at most 1,023.
fn predict<const N: usize>(
    config: IntraPrediction,
    p: &References,
    output: &mut BlockMut<'_, u16>,
) -> Result<(), Error> {
    let c = 2 * N;
    let shift = N.ilog2() + 1;
    let mode = config.mode.number();
    let luma_boundary = config.component == Component::Luma && N < 32;
    let top: &[u16; N] = row(p, c + 1)?;
    let mut left = [0; N];
    for (sample, &reference) in left.iter_mut().rev().zip(row::<N>(p, c - N)?) {
        *sample = reference;
    }
    let stride = output.stride;
    let mut rows = output
        .data
        .chunks_mut(stride)
        .filter_map(|row| row.first_chunk_mut::<N>());
    match mode {
        0 => {
            let right = get(p, c + N + 1)?;
            let bottom = get(p, c - N - 1)?;
            for (y, (row, &left)) in rows.zip(&left).enumerate() {
                let y = y as u16;
                let n = N as u16;
                for (x, (sample, &above)) in (0..n).zip(row.iter_mut().zip(top)) {
                    *sample = ((n - 1 - x) * left
                        + (x + 1) * right
                        + (n - 1 - y) * above
                        + (y + 1) * bottom
                        + n)
                        >> shift;
                }
            }
        }
        1 => {
            let sum: u32 = top.iter().chain(&left).map(|&v| u32::from(v)).sum();
            let dc = ((sum + N as u32) >> shift) as u16;
            for (row, &left) in rows.by_ref().zip(&left) {
                row.fill(dc);
                if let (true, Some(sample)) = (luma_boundary, row.first_mut()) {
                    *sample = (left + 3 * dc + 2) >> 2;
                }
            }
            if luma_boundary {
                let first: &mut [u16; N] = output.data.first_chunk_mut().ok_or(Error::Buffer)?;
                for (sample, &above) in first.iter_mut().zip(top) {
                    *sample = (above + 3 * dc + 2) >> 2;
                }
                let ends = get(&left, 0)? + get(top, 0)?;
                *first.first_mut().ok_or(Error::Buffer)? = (ends + 2 * dc + 2) >> 2;
            }
        }
        _ => {
            let reference = main_reference::<N>(p, mode)?;
            let angle = angle(mode);
            let line = |position: usize, samples: &mut [u16; N]| -> Result<(), Error> {
                let delta = (position as i32 + 1) * angle;
                let first = (N as i32 + (delta >> 5) + 1) as usize;
                let fraction = (delta & 31) as u16;
                let near: &[u16; N] = row(&reference, first)?;
                let far: &[u16; N] = row(&reference, first + 1)?;
                for ((sample, &near), &far) in samples.iter_mut().zip(near).zip(far) {
                    *sample = ((32 - fraction) * near + fraction * far + 16) >> 5;
                }
                Ok(())
            };
            if mode >= 18 {
                for (y, row) in rows.take(N).enumerate() {
                    line(y, row)?;
                }
            } else {
                let mut columns = [[0; N]; N];
                for (x, column) in columns.iter_mut().enumerate() {
                    line(x, column)?;
                }
                for (y, row) in rows.take(N).enumerate() {
                    for (sample, column) in row.iter_mut().zip(&columns) {
                        *sample = get(column, y)?;
                    }
                }
            }
            if luma_boundary && (mode == 26 || mode == 10) {
                let corner = i32::from(get(p, c)?);
                let edge = |sample: u16, side: u16| {
                    config.depth.clip(i64::from(
                        i32::from(sample) + ((i32::from(side) - corner) >> 1),
                    ))
                };
                if mode == 26 {
                    let above = get(top, 0)?;
                    for (row, &left) in output.data.chunks_mut(stride).zip(&left) {
                        *row.first_mut().ok_or(Error::Buffer)? = edge(above, left);
                    }
                } else {
                    let left = get(&left, 0)?;
                    for (sample, &above) in output.data.iter_mut().zip(top) {
                        *sample = edge(left, above);
                    }
                }
            }
        }
    }
    Ok(())
}

/// Projects both edges on the prediction direction. Index `N` holds the corner. The entry
/// after the last reference is read only with weight zero.
fn main_reference<const N: usize>(p: &References, mode: u8) -> Result<MainReference, Error> {
    let c = 2 * N;
    let mut reference = [0; 98];
    let positive = reference.get_mut(N..=3 * N).ok_or(Error::Buffer)?;
    if mode >= 18 {
        positive.copy_from_slice(p.get(c..=4 * N).ok_or(Error::Buffer)?);
    } else {
        let edge = p.get(..=c).ok_or(Error::Buffer)?;
        for (sample, &value) in positive.iter_mut().zip(edge.iter().rev()) {
            *sample = value;
        }
    }
    for index in ((N as i32 * angle(mode)) >> 5) + 1..0 {
        *reference
            .get_mut((N as i32 + index) as usize)
            .ok_or(Error::Buffer)? = angular_ref(p, c as i32, mode, index)?;
    }
    Ok(reference)
}

#[cfg(any(test, feature = "test-support"))]
#[doc(hidden)]
pub fn predict_intra_reference(
    config: IntraPrediction,
    references: &[Option<u16>],
    mut output: BlockMut<'_, u16>,
) -> Result<(), Error> {
    let p = reference_samples_reference(config, references, output.size)?;
    prediction_samples_reference(config, &p, &mut output)
}

#[cfg(any(test, feature = "test-support"))]
fn reference_samples_reference(
    config: IntraPrediction,
    references: &[Option<u16>],
    size: BlockSize,
) -> Result<[i32; crate::REFERENCE_SAMPLES], Error> {
    let n = size.side();
    let count = 4 * n + 1;
    let references = references.get(..count).ok_or(Error::Buffer)?;
    if references
        .iter()
        .flatten()
        .any(|&v| v > config.depth.max_sample())
    {
        return Err(Error::Sample);
    }
    let mut p = [0_i32; crate::REFERENCE_SAMPLES];
    let mut previous = references
        .iter()
        .flatten()
        .next()
        .copied()
        .unwrap_or(1 << (config.depth.bits() - 1));
    for (reference, sample) in references.iter().zip(p.iter_mut()) {
        previous = reference.unwrap_or(previous);
        *sample = i32::from(previous);
    }
    let c = 2 * n;
    let mode = config.mode.number();
    let luma = config.component == Component::Luma;
    let distance = i32::from(mode)
        .abs_diff(26)
        .min(i32::from(mode).abs_diff(10));
    let threshold = match n {
        8 => 7,
        16 => 1,
        _ => 0,
    };
    if luma && mode != 1 && n != 4 && distance > threshold {
        let original = p;
        let corner = get(&original, c)?;
        let strong = config.strong_smoothing
            && n == 32
            && (corner + get(&original, 4 * n)? - 2 * get(&original, c + n)?).abs()
                < (1 << (config.depth.bits() - 5))
            && (corner + get(&original, 0)? - 2 * get(&original, n)?).abs()
                < (1 << (config.depth.bits() - 5));
        for i in 1..4 * n {
            let value = if strong {
                let (distance, endpoint) = if i < c {
                    (c - i, get(&original, 0)?)
                } else {
                    (i - c, get(&original, 4 * n)?)
                };
                ((64 - distance as i32) * corner + distance as i32 * endpoint + 32) >> 6
            } else {
                (get(&original, i - 1)? + 2 * get(&original, i)? + get(&original, i + 1)? + 2) >> 2
            };
            *p.get_mut(i).ok_or(Error::Buffer)? = value;
        }
    }
    Ok(p)
}

#[cfg(any(test, feature = "test-support"))]
fn prediction_samples_reference(
    config: IntraPrediction,
    p: &[i32],
    output: &mut BlockMut<'_, u16>,
) -> Result<(), Error> {
    let n = output.size.side();
    let c = 2 * n;
    let mode = config.mode.number();
    let luma = config.component == Component::Luma;
    let mut sum = n as i32;
    for i in 0..n {
        sum += get(p, c - 1 - i)? + get(p, c + 1 + i)?;
    }
    let dc = sum >> (output.size.log2() + 1);
    for y in 0..n {
        for x in 0..n {
            let top = get(p, c + 1 + x)?;
            let left = get(p, c - 1 - y)?;
            let value = match mode {
                0 => {
                    ((n - 1 - x) as i32 * left
                        + (x + 1) as i32 * get(p, c + n + 1)?
                        + (n - 1 - y) as i32 * top
                        + (y + 1) as i32 * get(p, c - n - 1)?
                        + n as i32)
                        >> (output.size.log2() + 1)
                }
                1 if luma && n < 32 && x == 0 && y == 0 => (left + 2 * dc + top + 2) >> 2,
                1 if luma && n < 32 && y == 0 => (top + 3 * dc + 2) >> 2,
                1 if luma && n < 32 && x == 0 => (left + 3 * dc + 2) >> 2,
                1 => dc,
                26 if luma && n < 32 && x == 0 => top + ((left - get(p, c)?) >> 1),
                10 if luma && n < 32 && y == 0 => left + ((top - get(p, c)?) >> 1),
                _ => {
                    let (position, along) = if mode >= 18 { (y, x) } else { (x, y) };
                    let delta = (position as i32 + 1) * angle(mode);
                    let index = along as i32 + (delta >> 5) + 1;
                    let fraction = delta & 31;
                    let first = angular_ref(p, c as i32, mode, index)?;
                    if fraction == 0 {
                        first
                    } else {
                        ((32 - fraction) * first
                            + fraction * angular_ref(p, c as i32, mode, index + 1)?
                            + 16)
                            >> 5
                    }
                }
            };
            output.put(x, y, config.depth.clip(i64::from(value)))?;
        }
    }
    Ok(())
}
