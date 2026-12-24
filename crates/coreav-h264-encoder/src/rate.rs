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
/// a picture of a sequence of I pictures alone (`intra`).
pub(crate) fn picture_qp(mode: RateMode, luma: Plane<'_>, intra: bool, offset: i8) -> Result<u8> {
    let limited = |qp: i16| u8::try_from(qp.clamp(10, 51)).map_err(|_| Error::Internal);
    let crf = match mode {
        RateMode::FixedQp(qp) => return limited(i16::from(qp) + i16::from(offset)),
        RateMode::Crf(crf) => crf,
    };
    let mut sad = 0u64;
    for by in (0..luma.height).step_by(8) {
        for bx in (0..luma.width).step_by(8) {
            let end_x = (bx + 8).min(luma.width);
            let end_y = (by + 8).min(luma.height);
            let samples = (end_x - bx) * (end_y - by);
            let mut sum = 0u64;
            for y in by..end_y {
                for x in bx..end_x {
                    sum = sum
                        .checked_add(u64::from(luma.sample(x, y)?))
                        .ok_or(Error::Limit)?;
                }
            }
            let mean = sum / u64::try_from(samples).map_err(|_| Error::Limit)?;
            for y in by..end_y {
                for x in bx..end_x {
                    sad = sad
                        .checked_add(u64::from(luma.sample(x, y)?).abs_diff(mean))
                        .ok_or(Error::Limit)?;
                }
            }
        }
    }
    let samples = luma.width.checked_mul(luma.height).ok_or(Error::Limit)?;
    let activity = sad / u64::try_from(samples).map_err(|_| Error::Limit)?;
    let correction = match activity {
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
