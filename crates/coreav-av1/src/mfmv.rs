//! The motion field estimation process (7.9), which projects the motion
//! vectors saved with the reference frames onto the frame being decoded,
//! and the motion field motion vector storage process (7.19), which
//! chooses the vectors a decoded frame saves.

use crate::error::Result;
use crate::frame::{FrameHeader, FrameType, get_relative_dist};
use crate::mv::{Mv, NONE};
use crate::refs::{Reference, SavedMv};
use crate::sequence::SequenceHeader;
use crate::tables::{
    ALTREF_FRAME, ALTREF2_FRAME, BWDREF_FRAME, DIV_MULT, GOLDEN_FRAME, INTRA_FRAME, LAST_FRAME,
    LAST2_FRAME, MAX_FRAME_DISTANCE, MAX_OFFSET_HEIGHT, MAX_OFFSET_WIDTH, MFMV_STACK_SIZE,
    MI_SIZE_LOG2,
};
use crate::tile::{FrameBlocks, at, filled};

/// `REFMVS_LIMIT`.
const REFMVS_LIMIT: i32 = (1 << 12) - 1;

/// The invalid motion vector component that `MotionFieldMvs` starts with.
const INVALID: i16 = i16::MIN;

/// `MotionFieldMvs`: for each reference frame from `LAST_FRAME` to
/// `ALTREF_FRAME`, a motion vector on the 8x8 luma grid of the frame.
#[derive(Clone, Debug)]
pub(crate) struct MotionField {
    w8: usize,
    h8: usize,
    mvs: Vec<[i16; 2]>,
}

impl MotionField {
    /// The bytes [`motion_field_estimation`] allocates for a frame of
    /// `mi_rows` by `mi_cols` 4x4 blocks.
    pub(crate) fn bytes_for(mi_rows: u32, mi_cols: u32) -> u64 {
        let positions = u64::from(mi_rows >> 1) * u64::from(mi_cols >> 1);
        positions * ALTREF_FRAME as u64 * size_of::<[i16; 2]>() as u64
    }

    fn index(&self, ref_frame: usize, y8: usize, x8: usize) -> Option<usize> {
        let r = ref_frame.checked_sub(LAST_FRAME)?;
        (r < ALTREF_FRAME && y8 < self.h8 && x8 < self.w8)
            .then(|| (r * self.h8 + y8) * self.w8 + x8)
    }

    /// `MotionFieldMvs[ refFrame ][ y8 ][ x8 ]`, or `None` where it holds
    /// the invalid motion vector.
    pub(crate) fn get(&self, ref_frame: i8, y8: usize, x8: usize) -> Option<Mv> {
        let i = self.index(usize::try_from(ref_frame).ok()?, y8, x8)?;
        let mv = *self.mvs.get(i)?;
        (mv[0] != INVALID).then(|| [i32::from(mv[0]), i32::from(mv[1])])
    }

    fn set(&mut self, ref_frame: usize, y8: usize, x8: usize, mv: Mv) {
        if let Some(slot) = self
            .index(ref_frame, y8, x8)
            .and_then(|i| self.mvs.get_mut(i))
        {
            *slot = [mv[0] as i16, mv[1] as i16];
        }
    }
}

/// The motion field estimation process (7.9.1) of a frame with header
/// `hdr`, whose references from `LAST_FRAME` on are `refs`.
pub(crate) fn motion_field_estimation(
    seq: &SequenceHeader,
    hdr: &FrameHeader,
    refs: &[Reference],
) -> Result<MotionField> {
    let w8 = hdr.size.mi_cols as usize >> 1;
    let h8 = hdr.size.mi_rows as usize >> 1;
    let len = w8.checked_mul(h8).and_then(|n| n.checked_mul(ALTREF_FRAME));
    let mut field = MotionField {
        w8,
        h8,
        mvs: filled(len, [INVALID; 2])?,
    };
    let dist = |a: u32, b: u32| get_relative_dist(seq, a, b);
    let hint = |r: usize| at(&hdr.order_hints, r);
    let mut project =
        |src: usize, dst_sign: i32| projection(seq, hdr, refs, &mut field, src, dst_sign);
    let last_alt_order_hint = refs
        .first()
        .map_or(0, |r| at(&r.slot.saved_order_hints, ALTREF_FRAME));
    if last_alt_order_hint != hint(GOLDEN_FRAME) {
        project(LAST_FRAME, -1);
    }
    let mut ref_stamp = MFMV_STACK_SIZE as i32 - 2;
    if dist(hint(BWDREF_FRAME), hdr.order_hint) > 0 && project(BWDREF_FRAME, 1) {
        ref_stamp -= 1;
    }
    if dist(hint(ALTREF2_FRAME), hdr.order_hint) > 0 && project(ALTREF2_FRAME, 1) {
        ref_stamp -= 1;
    }
    if dist(hint(ALTREF_FRAME), hdr.order_hint) > 0 && ref_stamp >= 0 && project(ALTREF_FRAME, 1) {
        ref_stamp -= 1;
    }
    if ref_stamp >= 0 {
        project(LAST2_FRAME, -1);
    }
    Ok(field)
}

/// The projection process (7.9.2) of the motion vectors saved with the
/// reference `src`: whether the reference could be projected.
fn projection(
    seq: &SequenceHeader,
    hdr: &FrameHeader,
    refs: &[Reference],
    field: &mut MotionField,
    src: usize,
    dst_sign: i32,
) -> bool {
    let Some(r) = src.checked_sub(LAST_FRAME).and_then(|i| refs.get(i)) else {
        return false;
    };
    if r.slot.mi_rows != hdr.size.mi_rows
        || r.slot.mi_cols != hdr.size.mi_cols
        || matches!(r.slot.frame_type, FrameType::IntraOnly | FrameType::Key)
    {
        return false;
    }
    let dist = |a: u32, b: u32| get_relative_dist(seq, a, b);
    let hint = |r: usize| at(&hdr.order_hints, r);
    let (w8, h8) = (field.w8, field.h8);
    for y8 in 0..h8 {
        for x8 in 0..w8 {
            let Some(saved) = r.stored.mvs.get(y8 * w8 + x8) else {
                continue;
            };
            let Ok(src_ref) = usize::try_from(saved.ref_frame) else {
                continue;
            };
            if src_ref == INTRA_FRAME {
                continue;
            }
            let ref_to_cur = dist(hint(src), hdr.order_hint);
            let ref_offset = dist(hint(src), at(&r.slot.saved_order_hints, src_ref));
            let max = MAX_FRAME_DISTANCE as i32;
            if ref_to_cur.abs() > max || ref_offset.abs() > max || ref_offset <= 0 {
                continue;
            }
            let mv = [i32::from(saved.mv[0]), i32::from(saved.mv[1])];
            let proj_mv = get_mv_projection(mv, ref_to_cur * dst_sign, ref_offset);
            let pos_y8 = project(y8, proj_mv[0], dst_sign, h8, MAX_OFFSET_HEIGHT);
            let pos_x8 = project(x8, proj_mv[1], dst_sign, w8, MAX_OFFSET_WIDTH);
            let (Some(pos_y8), Some(pos_x8)) = (pos_y8, pos_x8) else {
                continue;
            };
            #[cfg(test)]
            if dst_sign > 0 {
                crate::tile::tests::coverage::backward_projection();
            }
            for dst in LAST_FRAME..=ALTREF_FRAME {
                let ref_to_dst = dist(hdr.order_hint, hint(dst));
                field.set(
                    dst,
                    pos_y8,
                    pos_x8,
                    get_mv_projection(mv, ref_to_dst, ref_offset),
                );
            }
        }
    }
    true
}

/// The get mv projection process (7.9.3), for a positive `denominator`.
pub(crate) fn get_mv_projection(mv: Mv, numerator: i32, denominator: i32) -> Mv {
    let max = MAX_FRAME_DISTANCE as i32;
    let clipped_denominator = denominator.min(max);
    let clipped_numerator = numerator.clamp(-max, max);
    let div_mult = i64::from(at(&DIV_MULT, clipped_denominator.max(0) as usize));
    mv.map(|v| {
        let x = i64::from(v) * i64::from(clipped_numerator) * div_mult;
        let scaled = if x >= 0 {
            (x + (1 << 13)) >> 14
        } else {
            -((-x + (1 << 13)) >> 14)
        };
        scaled.clamp(-(1 << 14) + 1, (1 << 14) - 1) as i32
    })
}

/// `project( v8, delta, dstSign, max8, maxOff8 )` of the get block
/// position process (7.9.4): the projected position, or `None` where it
/// clears `posValid`.
fn project(v8: usize, delta: i32, dst_sign: i32, max8: usize, max_off8: usize) -> Option<usize> {
    let shift = 3 + 1 + MI_SIZE_LOG2 as u32;
    let base8 = ((v8 >> 3) << 3) as i64;
    let offset8 = if delta >= 0 {
        i64::from(delta >> shift)
    } else {
        -i64::from((-delta) >> shift)
    };
    let v8 = v8 as i64 + i64::from(dst_sign) * offset8;
    let max_off8 = max_off8 as i64;
    let valid = v8 >= 0 && v8 < max8 as i64 && v8 >= base8 - max_off8 && v8 < base8 + 8 + max_off8;
    valid.then_some(v8 as usize)
}

/// The motion field motion vector storage process (7.19) at the odd rows
/// and columns of `blocks`, the vectors the reference frame update process
/// saves (`Stored::mvs`).
pub(crate) fn stored_mvs(
    seq: &SequenceHeader,
    hdr: &FrameHeader,
    blocks: &FrameBlocks,
) -> Result<Vec<SavedMv>> {
    let w8 = hdr.size.mi_cols as usize >> 1;
    let h8 = hdr.size.mi_rows as usize >> 1;
    let none = SavedMv {
        ref_frame: NONE,
        mv: [0, 0],
    };
    let mut out = filled(w8.checked_mul(h8), none)?;
    for (i, saved) in out.iter_mut().enumerate() {
        let mi = blocks.mi(2 * (i / w8.max(1)) + 1, 2 * (i % w8.max(1)) + 1);
        for list in 0..2 {
            let r = at(&mi.ref_frame, list);
            let Ok(ref_frame) = usize::try_from(r) else {
                continue;
            };
            if ref_frame == INTRA_FRAME {
                continue;
            }
            if get_relative_dist(seq, at(&hdr.order_hints, ref_frame), hdr.order_hint) < 0 {
                let mv = mi.mv_at(list);
                if mv[0].abs() <= REFMVS_LIMIT && mv[1].abs() <= REFMVS_LIMIT {
                    *saved = SavedMv {
                        ref_frame: r,
                        mv: [mv[0] as i16, mv[1] as i16],
                    };
                }
            }
        }
    }
    Ok(out)
}
