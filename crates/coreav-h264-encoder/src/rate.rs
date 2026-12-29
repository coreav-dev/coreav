#![forbid(unsafe_code)]

use crate::{Error, Plane, RateMode, Result};

/// How much finer an I picture is quantized than the P pictures: every
/// picture up to the next I picture is predicted from it.
pub(crate) const I_QP_OFFSET: i8 = -3;

/// How much coarser a B picture outside a run of three is quantized than
/// the P pictures.
pub(crate) const B_QP_OFFSET: i8 = 4;

/// How much coarser the middle B picture of a run of three, a reference
/// picture, is quantized than the P pictures.
pub(crate) const MIDDLE_QP_OFFSET: i8 = 5;

/// How much coarser the outer B pictures of a run of three are quantized
/// than the P pictures.
pub(crate) const OUTER_QP_OFFSET: i8 = 6;

/// The QP of a picture quantized `offset` coarser than the P pictures, or of
/// a picture of a sequence of I pictures alone (`intra`). A CRF needs the
/// picture's [`activity`].
pub(crate) fn picture_qp(
    mode: RateMode,
    activity: Option<u64>,
    intra: bool,
    offset: i8,
) -> Result<u8> {
    let limited = |qp: i16| u8::try_from(qp.clamp(10, 51)).map_err(|_| Error::Internal);
    let crf = match mode {
        RateMode::FixedQp(qp) => return limited(i16::from(qp) + i16::from(offset)),
        RateMode::Crf(crf) => crf,
    };
    let correction = match activity.ok_or(Error::Internal)? {
        0..8 => -1i16,
        8..12 => 0,
        12..24 => 1,
        _ => 2,
    };
    let correction = correction
        .checked_sub(i16::from(intra))
        .ok_or(Error::Limit)?
        .max(-1);
    let qp = i16::from(crf)
        .checked_add(correction + i16::from(offset))
        .ok_or(Error::Limit)?;
    limited(qp)
}

/// The mean distance of the visible samples from the mean of their 8x8 block,
/// rounded down. Blocks at the right and bottom edges may be smaller.
pub(crate) fn activity(luma: Plane<'_>) -> Result<u64> {
    let mut sad = 0u64;
    let mut buffer = [0; 256];
    for top in (0..luma.height).step_by(8) {
        let mut rows = [&[][..]; 8];
        for (row, y) in rows.iter_mut().zip(top..luma.height) {
            let start = y * luma.stride;
            *row = luma
                .bytes
                .get(start..start + luma.width)
                .ok_or(Error::Internal)?;
        }
        let whole = if luma.height - top < 8 {
            0
        } else {
            luma.width / 16 * 16
        };
        for start in (0..whole).step_by(buffer.len()) {
            let end = whole.min(start + buffer.len());
            let means = buffer.get_mut(..end - start).ok_or(Error::Internal)?;
            let mut columns = [0; 256];
            let part = |row| <[u8]>::get(row, start..end).ok_or(Error::Internal);
            let [a, b, c, d, e, f, g, h] = rows;
            add_rows(&mut columns, [part(a)?, part(b)?, part(c)?, part(d)?]);
            add_rows(&mut columns, [part(e)?, part(f)?, part(g)?, part(h)?]);
            for (means, columns) in means.chunks_exact_mut(8).zip(columns.chunks_exact(8)) {
                let mean = columns.iter().sum::<u16>() / 64;
                means.fill(u8::try_from(mean).map_err(|_| Error::Internal)?);
            }
            for row in &rows {
                sad += u64::from(row_sad(part(row)?, means));
            }
        }
        for x in (whole..luma.width).step_by(8) {
            sad += u64::from(edge_sad(&rows, x..(x + 8).min(luma.width))?);
        }
    }
    let samples = luma.width.checked_mul(luma.height).ok_or(Error::Limit)?;
    Ok(sad / u64::try_from(samples).map_err(|_| Error::Limit)?)
}

/// Add the samples of four rows to the sums of their columns. Out of line,
/// like [`row_sad`], because the compiler adds sample by sample when it
/// inlines this into its caller.
#[inline(never)]
fn add_rows(columns: &mut [u16; 256], [a, b, c, d]: [&[u8]; 4]) {
    for ((((sum, &a), &b), &c), &d) in columns.iter_mut().zip(a).zip(b).zip(c).zip(d) {
        *sum += u16::from(a) + u16::from(b) + u16::from(c) + u16::from(d);
    }
}

/// The distances of a row of whole blocks from their means, added up. With
/// the means read from memory, 16 at a time, this compiles to the x86-64
/// instruction for sums of absolute differences; inlined, it does not.
#[inline(never)]
fn row_sad(row: &[u8], means: &[u8]) -> u32 {
    row.chunks_exact(16)
        .zip(means.chunks_exact(16))
        .map(|(row, means)| {
            row.iter()
                .zip(means)
                .map(|(&sample, &mean)| u32::from(sample.abs_diff(mean)))
                .sum::<u32>()
        })
        .sum()
}

fn edge_sad(rows: &[&[u8]; 8], columns: std::ops::Range<usize>) -> Result<u32> {
    let block = || {
        rows.iter()
            .filter_map(|row| row.get(columns.clone()))
            .flatten()
            .map(|&s| u32::from(s))
    };
    let samples = u32::try_from(block().count()).map_err(|_| Error::Internal)?;
    let mean = block()
        .sum::<u32>()
        .checked_div(samples)
        .ok_or(Error::Internal)?;
    Ok(block().map(|s| s.abs_diff(mean)).sum())
}
