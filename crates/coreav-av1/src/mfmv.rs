//! The motion field estimation process (7.9), which projects the motion
//! vectors saved with the reference frames onto the frame being decoded,
//! and the motion field motion vector storage process (7.19), which
//! chooses the vectors a decoded frame saves.

use crate::blocks::FrameBlocks;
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
use crate::tile::{at, filled};

/// `REFMVS_LIMIT`.
const REFMVS_LIMIT: i32 = (1 << 12) - 1;

/// What the projection process (7.9.2) writes at one position of
/// `MotionFieldMvs`: the saved motion vector and `refOffset`, the distance
/// it spans, from which `MotionFieldMvs[ ref ]` follows for every `ref`.
/// The distance is above 0, or 0 where no vector was projected.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct Projected {
    mv: [i16; 2],
    ref_offset: u8,
}

/// `MotionFieldMvs`: for each reference frame from `LAST_FRAME` to
/// `ALTREF_FRAME`, a motion vector on the 8x8 luma grid of the frame. The
/// projection process writes all of a position's vectors at once and from
/// one saved vector, so that vector is kept and scaled when it is read.
#[derive(Clone, Debug)]
pub(crate) struct MotionField {
    w8: usize,
    h8: usize,
    /// `refToDst`: the distance from the frame to each reference frame.
    ref_to_dst: [i32; ALTREF_FRAME + 1],
    projected: Vec<Projected>,
}

impl MotionField {
    /// The bytes [`motion_field_estimation`] allocates for a frame of
    /// `mi_rows` by `mi_cols` 4x4 blocks.
    pub(crate) fn bytes_for(mi_rows: u32, mi_cols: u32) -> u64 {
        let positions = u64::from(mi_rows >> 1) * u64::from(mi_cols >> 1);
        positions * size_of::<Projected>() as u64
    }

    /// `MotionFieldMvs[ refFrame ][ y8 ][ x8 ]`, or `None` where it holds
    /// the invalid motion vector.
    pub(crate) fn get(&self, ref_frame: i8, y8: usize, x8: usize) -> Option<Mv> {
        let r = usize::try_from(ref_frame)
            .ok()
            .filter(|&r| r >= LAST_FRAME)?;
        let ref_to_dst = *self.ref_to_dst.get(r)?;
        if y8 >= self.h8 || x8 >= self.w8 {
            return None;
        }
        let p = self.projected.get(y8 * self.w8 + x8)?;
        (p.ref_offset != 0)
            .then(|| get_mv_projection(p.mv.map(i32::from), ref_to_dst, i32::from(p.ref_offset)))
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
    let dist = |a: u32, b: u32| get_relative_dist(seq, a, b);
    let hint = |r: usize| at(&hdr.order_hints, r);
    let mut field = MotionField {
        w8,
        h8,
        ref_to_dst: std::array::from_fn(|r| dist(hdr.order_hint, hint(r))),
        projected: filled(w8.checked_mul(h8), Projected::default())?,
    };
    debug_assert_eq!(
        size_of_val(&field.projected[..]) as u64,
        MotionField::bytes_for(hdr.size.mi_rows, hdr.size.mi_cols)
    );
    let mut project =
        |src: usize, dst_sign: i32| projection(seq, hdr, refs, &mut field, src, dst_sign);
    let last_alt_order_hint = refs
        .first()
        .map_or(0, |r| at(&r.slot.saved_order_hints, ALTREF_FRAME));
    if last_alt_order_hint != hint(GOLDEN_FRAME) {
        project(LAST_FRAME, -1)?;
    }
    let mut ref_stamp = MFMV_STACK_SIZE as i32 - 2;
    if dist(hint(BWDREF_FRAME), hdr.order_hint) > 0 && project(BWDREF_FRAME, 1)? {
        ref_stamp -= 1;
    }
    if dist(hint(ALTREF2_FRAME), hdr.order_hint) > 0 && project(ALTREF2_FRAME, 1)? {
        ref_stamp -= 1;
    }
    if dist(hint(ALTREF_FRAME), hdr.order_hint) > 0 && ref_stamp >= 0 && project(ALTREF_FRAME, 1)? {
        ref_stamp -= 1;
    }
    if ref_stamp >= 0 {
        project(LAST2_FRAME, -1)?;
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
) -> Result<bool> {
    let Some(r) = src.checked_sub(LAST_FRAME).and_then(|i| refs.get(i)) else {
        return Ok(false);
    };
    if r.slot.mi_rows != hdr.size.mi_rows
        || r.slot.mi_cols != hdr.size.mi_cols
        || matches!(r.slot.frame_type, FrameType::IntraOnly | FrameType::Key)
    {
        return Ok(false);
    }
    let max = MAX_FRAME_DISTANCE as i32;
    let src_hint = at(&hdr.order_hints, src);
    let ref_to_cur = get_relative_dist(seq, src_hint, hdr.order_hint);
    if ref_to_cur.abs() > max {
        return Ok(true);
    }
    // `refOffset` for each `srcRef`, 0 where the process projects nothing.
    let ref_offsets: [u8; ALTREF_FRAME + 1] = std::array::from_fn(|src_ref| {
        let offset = get_relative_dist(seq, src_hint, at(&r.slot.saved_order_hints, src_ref));
        if src_ref != INTRA_FRAME && (1..=max).contains(&offset) {
            offset as u8
        } else {
            0
        }
    });
    let (w8, h8) = (field.w8, field.h8);
    if w8 == 0 {
        return Ok(true);
    }
    let from = r.stored.saved()?;
    #[cfg(test)]
    let mut one_by_one = field.projected.clone();
    #[cfg(test)]
    tests::project_one_by_one(
        &from.mvs,
        &ref_offsets,
        ref_to_cur,
        dst_sign,
        (w8, h8),
        &mut one_by_one,
    );
    project_mvs(
        &from.mvs,
        &ref_offsets,
        ref_to_cur,
        dst_sign,
        (w8, h8),
        &mut field.projected,
    );
    #[cfg(test)]
    assert_eq!(field.projected, one_by_one);
    Ok(true)
}

/// Projects each of the saved vectors `mvs` of a reference (7.9.2) to where
/// it leads on a grid `w8` by `h8`, finding that once for each run of equal
/// ones in a row.
fn project_mvs(
    mvs: &[SavedMv],
    ref_offsets: &[u8; ALTREF_FRAME + 1],
    ref_to_cur: i32,
    dst_sign: i32,
    (w8, h8): (usize, usize),
    projected: &mut [Projected],
) {
    let mut projection = MvProjection::new(ref_to_cur * dst_sign);
    for (y8, row) in mvs.chunks_exact(w8).take(h8).enumerate() {
        let mut last = None;
        // Where the row it leads to starts, the columns it moves by and what
        // it leaves there.
        let mut to = None;
        for (x8, saved) in row.iter().enumerate() {
            if last != Some(saved) {
                last = Some(saved);
                let ref_offset = usize::try_from(saved.ref_frame).map_or(0, |i| at(ref_offsets, i));
                to = if ref_offset == 0 {
                    None
                } else {
                    let [down, right] = projection.of(saved.mv, ref_offset);
                    let pos_y8 = moved(y8, offset8(down, dst_sign), h8, MAX_OFFSET_HEIGHT);
                    let left = Projected {
                        mv: saved.mv,
                        ref_offset,
                    };
                    pos_y8.map(|pos_y8| (pos_y8 * w8, offset8(right, dst_sign), left))
                };
            }
            let Some((start, right, left)) = to else {
                continue;
            };
            let Some(pos_x8) = moved(x8, right, w8, MAX_OFFSET_WIDTH) else {
                continue;
            };
            #[cfg(test)]
            if dst_sign > 0 {
                crate::tile::tests::coverage::backward_projection();
            }
            if let Some(p) = projected.get_mut(start + pos_x8) {
                *p = left;
            }
        }
    }
}

/// The get mv projection process (7.9.3) with one numerator, which keeps
/// its last result: the positions of a block saved the same vector.
struct MvProjection {
    numerator: i32,
    last: ([i16; 2], u8),
    projected: Mv,
}

impl MvProjection {
    fn new(numerator: i32) -> Self {
        MvProjection {
            numerator,
            last: ([0; 2], 1),
            projected: [0; 2],
        }
    }

    fn of(&mut self, mv: [i16; 2], denominator: u8) -> Mv {
        if self.last != (mv, denominator) {
            self.last = (mv, denominator);
            self.projected =
                get_mv_projection(mv.map(i32::from), self.numerator, i32::from(denominator));
        }
        self.projected
    }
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

/// `dstSign * offset8` of `project( v8, delta, dstSign, max8, maxOff8 )` in
/// the get block position process (7.9.4).
fn offset8(delta: i32, dst_sign: i32) -> i64 {
    let shift = 3 + 1 + MI_SIZE_LOG2 as u32;
    let offset8 = if delta >= 0 {
        delta >> shift
    } else {
        -((-delta) >> shift)
    };
    i64::from(dst_sign * offset8)
}

/// The rest of `project( )`: `v8` moved by `offset8`, or `None` where it
/// clears `posValid`.
fn moved(v8: usize, offset8: i64, max8: usize, max_off8: usize) -> Option<usize> {
    let base8 = ((v8 >> 3) << 3) as i64;
    let v8 = v8 as i64 + offset8;
    let max_off8 = max_off8 as i64;
    let valid = v8 >= 0 && v8 < max8 as i64 && v8 >= base8 - max_off8 && v8 < base8 + 8 + max_off8;
    valid.then_some(v8 as usize)
}

/// The motion field motion vector storage process (7.19) at the odd rows
/// and columns of `blocks`, the vectors the reference frame update process
/// saves (`Saved::mvs`).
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
    // Whether each reference frame comes before the frame, the only ones
    // whose motion vectors are saved.
    let before: [bool; ALTREF_FRAME + 1] = std::array::from_fn(|r| {
        r != INTRA_FRAME && get_relative_dist(seq, at(&hdr.order_hints, r), hdr.order_hint) < 0
    });
    if !before.contains(&true) {
        #[cfg(test)]
        assert_eq!(out, tests::stored_one_by_one(seq, hdr, blocks));
        return Ok(out);
    }
    for (y8, row) in out.chunks_exact_mut(w8.max(1)).enumerate() {
        blocks.for_odd_cols(2 * y8 + 1, |x8, mi| {
            let mut saved = none;
            for (list, &r) in mi.ref_frame.iter().enumerate() {
                if !usize::try_from(r).is_ok_and(|r| at(&before, r)) {
                    continue;
                }
                let mv = mi.mv_at(list);
                if mv[0].abs() <= REFMVS_LIMIT && mv[1].abs() <= REFMVS_LIMIT {
                    saved = SavedMv {
                        ref_frame: r,
                        mv: [mv[0] as i16, mv[1] as i16],
                    };
                }
            }
            if let Some(to) = row.get_mut(x8) {
                to.fill(saved);
            }
        });
    }
    #[cfg(test)]
    assert_eq!(out, tests::stored_one_by_one(seq, hdr, blocks));
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The process of 7.19, which decides at every position alone.
    pub(super) fn stored_one_by_one(
        seq: &SequenceHeader,
        hdr: &FrameHeader,
        blocks: &FrameBlocks,
    ) -> Vec<SavedMv> {
        let (rows, cols) = (hdr.size.mi_rows as usize, hdr.size.mi_cols as usize);
        let positions = (1..rows)
            .step_by(2)
            .flat_map(|r| (1..cols).step_by(2).map(move |c| (r, c)));
        positions
            .map(|(row, col)| {
                let mi = blocks.mi(row, col);
                let mut saved = SavedMv {
                    ref_frame: NONE,
                    mv: [0, 0],
                };
                for list in 0..2 {
                    let r = mi.ref_frame[list];
                    if r <= INTRA_FRAME as i8 {
                        continue;
                    }
                    let hint = hdr.order_hints[r as usize];
                    let mv = mi.mv_at(list);
                    if get_relative_dist(seq, hint, hdr.order_hint) < 0
                        && mv.iter().all(|v| v.abs() <= REFMVS_LIMIT)
                    {
                        saved = SavedMv {
                            ref_frame: r,
                            mv: mv.map(|v| v as i16),
                        };
                    }
                }
                saved
            })
            .collect()
    }

    /// The projection process (7.9.2) at every position alone, with 7.9.4 as it
    /// is written.
    pub(super) fn project_one_by_one(
        mvs: &[SavedMv],
        ref_offsets: &[u8; ALTREF_FRAME + 1],
        ref_to_cur: i32,
        dst_sign: i32,
        (w8, h8): (usize, usize),
        projected: &mut [Projected],
    ) {
        let project = |v8: usize, delta: i32, max8: usize, max_off8: i32| {
            let v8 = v8 as i32;
            let base8 = (v8 >> 3) << 3;
            let offset8 = delta.signum() * (delta.abs() >> 6);
            let to = v8 + dst_sign * offset8;
            let out =
                to < 0 || to >= max8 as i32 || to < base8 - max_off8 || to >= base8 + 8 + max_off8;
            (!out).then_some(to as usize)
        };
        for (y8, x8) in (0..h8).flat_map(|y8| (0..w8).map(move |x8| (y8, x8))) {
            let saved = mvs[y8 * w8 + x8];
            if saved.ref_frame <= INTRA_FRAME as i8 {
                continue;
            }
            let ref_offset = ref_offsets[saved.ref_frame as usize];
            if ref_offset == 0 {
                continue;
            }
            let [down, right] = get_mv_projection(
                saved.mv.map(i32::from),
                ref_to_cur * dst_sign,
                i32::from(ref_offset),
            );
            let to = (project(y8, down, h8, 0), project(x8, right, w8, 8));
            if let (Some(pos_y8), Some(pos_x8)) = to {
                projected[pos_y8 * w8 + pos_x8] = Projected {
                    mv: saved.mv,
                    ref_offset,
                };
            }
        }
    }

    /// Runs of every length, some past a row's end, whose vectors lead over
    /// each edge of the frame and of the 64x64 blocks and as far as columns
    /// may move.
    #[test]
    fn projected_runs_are_their_vectors_one_by_one() {
        let mut state = 0x9e37_79b9_7f4a_7c15u64;
        let mut below = |n: u64| {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            (state % n) as usize
        };
        let (mut kept, mut left_out) = (0, 0);
        for round in 0..4000 {
            let (w8, h8) = (1 + below(40), 1 + below(20));
            let ref_offsets = std::array::from_fn(|r| if r == 0 { 0 } else { below(5) as u8 });
            let ref_to_cur = below(9) as i32 - 4;
            let dst_sign = if round % 2 == 0 { 1 } else { -1 };
            let mut mvs = Vec::new();
            while mvs.len() < w8 * h8 {
                let most = [1, 64, 700, REFMVS_LIMIT as u64][below(4)];
                let mv = [0; 2].map(|_: i32| below(2 * most + 1) as i16 - most as i16);
                let ref_frame = below(9) as i8 - 1;
                let length = 1 + below(2 * w8 as u64);
                mvs.extend((0..length).map(|_| SavedMv { ref_frame, mv }));
            }
            mvs.truncate(w8 * h8);
            let mut runs = vec![Projected::default(); w8 * h8];
            let mut alone = runs.clone();
            let size = (w8, h8);
            project_mvs(&mvs, &ref_offsets, ref_to_cur, dst_sign, size, &mut runs);
            project_one_by_one(&mvs, &ref_offsets, ref_to_cur, dst_sign, size, &mut alone);
            assert_eq!(runs, alone, "{round}");
            kept += runs.iter().filter(|p| p.ref_offset != 0).count();
            left_out += runs.iter().filter(|p| p.ref_offset == 0).count();
        }
        assert!(kept > 100_000 && left_out > 100_000, "{kept} {left_out}");
    }

    /// 7.9.3 and 7.9.4 worked by hand: rounding away from zero at a half, both
    /// clips, and the row or column of 8 a position may not leave.
    #[test]
    fn projection_by_hand() {
        let project = |v8, delta, dst_sign, max8, max_off8| {
            moved(v8, offset8(delta, dst_sign), max8, max_off8)
        };
        assert_eq!(get_mv_projection([1, -1], 1, 2), [1, -1]);
        assert_eq!(get_mv_projection([1, -1], 1, 3), [0, 0]);
        assert_eq!(get_mv_projection([10, -10], 40, 1), [310, -310]);
        assert_eq!(get_mv_projection([10, -10], -40, 1), [-310, 310]);
        assert_eq!(get_mv_projection([4095, -4095], 31, 1), [16383, -16383]);
        assert_eq!(project(7, 64, 1, 32, 0), None);
        assert_eq!(project(6, 64, 1, 32, 0), Some(7));
        assert_eq!(project(6, 127, 1, 32, 0), Some(7));
        assert_eq!(project(8, 64, -1, 32, 0), None);
        assert_eq!(project(9, -127, 1, 32, 0), Some(8));
        assert_eq!(project(15, 8 * 64, 1, 32, 8), Some(23));
        assert_eq!(project(15, 9 * 64, 1, 32, 8), None);
        assert_eq!(project(15, 64, 1, 16, 8), None);
    }

    #[test]
    fn a_kept_projection_is_that_of_its_vector_and_distance() {
        let vectors = [[0, 0], [0, 64], [64, 0], [-512, 512]];
        for numerator in [-31, -1, 3] {
            let mut projection = MvProjection::new(numerator);
            for (mv, denominator) in vectors
                .into_iter()
                .flat_map(|mv| [1, 1, 2, 31].map(|d| (mv, d)))
                .chain(vectors.map(|mv| (mv, 31)))
            {
                assert_eq!(
                    projection.of(mv, denominator),
                    get_mv_projection(mv.map(i32::from), numerator, i32::from(denominator))
                );
            }
        }
    }
}
