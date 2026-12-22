//! The mode info of inter frames (5.11.18 to 5.11.30), with the CDF
//! selection of 8.3.2, the has overlappable candidates process (7.10.3) and
//! the find warp samples process (7.10.4).

use crate::error::{Error, Result};
use crate::mv::{Mv, NONE};
use crate::symbol::Symbols;
use crate::tables::{
    ALTREF_FRAME, ALTREF2_FRAME, BLOCK_8X8, BLOCK_32X32, BWDREF_FRAME, COMP_NEWMV_CTXS,
    COMPOUND_AVERAGE, COMPOUND_DIFFWTD, COMPOUND_DISTANCE, COMPOUND_INTRA, COMPOUND_MODE_CTX_MAP,
    COMPOUND_REFERENCE, COMPOUND_WEDGE, EIGHTTAP, GLOBAL_GLOBALMV, GLOBALMV, GOLDEN_FRAME,
    INTRA_FRAME, LAST_FRAME, LAST2_FRAME, LAST3_FRAME, LEAST_SQUARES_SAMPLES_MAX, LOCALWARP,
    NEAR_NEARMV, NEAR_NEWMV, NEAREST_NEARESTMV, NEAREST_NEWMV, NEARESTMV, NEARMV, NEW_NEARESTMV,
    NEW_NEARMV, NEW_NEWMV, NEWMV, NUM_4X4_BLOCKS_HIGH, NUM_4X4_BLOCKS_WIDE, OBMC, REF_SCALE_SHIFT,
    SEG_LVL_GLOBALMV, SEG_LVL_REF_FRAME, SEG_LVL_SKIP, SIMPLE, SIZE_GROUP, SWITCHABLE, TRANSLATION,
    WEDGE_BITS,
};
use crate::tile::{Block, Tile, at, at2, block_height, block_width, symbol};

/// `UNIDIR_COMP_REFERENCE`, the value of `comp_ref_type` for two
/// references of the same group.
const UNIDIR_COMP_REFERENCE: usize = 0;

/// The reference frames of the blocks above and to the left
/// (`AboveRefFrame`, `LeftRefFrame`) and whether they are available.
#[derive(Clone, Copy)]
struct Neighbours {
    avail_u: bool,
    avail_l: bool,
    above: [i8; 2],
    left: [i8; 2],
}

impl Neighbours {
    fn above_intra(&self) -> bool {
        self.above[0] <= INTRA_FRAME as i8
    }

    fn left_intra(&self) -> bool {
        self.left[0] <= INTRA_FRAME as i8
    }

    fn above_single(&self) -> bool {
        self.above[1] <= INTRA_FRAME as i8
    }

    fn left_single(&self) -> bool {
        self.left[1] <= INTRA_FRAME as i8
    }

    /// `count_refs( frameType )` (8.3.2).
    fn count_refs(&self, frame_type: usize) -> usize {
        let f = frame_type as i8;
        let count = |avail: bool, refs: [i8; 2]| {
            if avail {
                refs.iter().filter(|&&r| r == f).count()
            } else {
                0
            }
        };
        count(self.avail_u, self.above) + count(self.avail_l, self.left)
    }

    fn counts(&self, frames: &[usize]) -> usize {
        frames.iter().map(|&f| self.count_refs(f)).sum()
    }
}

/// `ref_count_ctx( counts0, counts1 )` (8.3.2).
fn ref_count_ctx(counts0: usize, counts1: usize) -> usize {
    match counts0.cmp(&counts1) {
        core::cmp::Ordering::Less => 0,
        core::cmp::Ordering::Equal => 1,
        core::cmp::Ordering::Greater => 2,
    }
}

/// `check_backward( refFrame )` (8.3.2).
fn check_backward(ref_frame: i8) -> bool {
    (BWDREF_FRAME as i8..=ALTREF_FRAME as i8).contains(&ref_frame)
}

/// The reference counts that select the CDFs of the reference frame
/// syntax elements (8.3.2).
struct RefContexts;

impl RefContexts {
    /// `single_ref_p1` and `uni_comp_ref`.
    fn fwd_bwd(n: &Neighbours) -> usize {
        ref_count_ctx(
            n.counts(&[LAST_FRAME, LAST2_FRAME, LAST3_FRAME, GOLDEN_FRAME]),
            n.counts(&[BWDREF_FRAME, ALTREF2_FRAME, ALTREF_FRAME]),
        )
    }

    /// `comp_ref`, `single_ref_p3`.
    fn comp_ref(n: &Neighbours) -> usize {
        ref_count_ctx(
            n.counts(&[LAST_FRAME, LAST2_FRAME]),
            n.counts(&[LAST3_FRAME, GOLDEN_FRAME]),
        )
    }

    /// `comp_ref_p1`, `single_ref_p4`.
    fn comp_ref_p1(n: &Neighbours) -> usize {
        ref_count_ctx(n.count_refs(LAST_FRAME), n.count_refs(LAST2_FRAME))
    }

    /// `comp_ref_p2`, `single_ref_p5` and `uni_comp_ref_p2`.
    fn comp_ref_p2(n: &Neighbours) -> usize {
        ref_count_ctx(n.count_refs(LAST3_FRAME), n.count_refs(GOLDEN_FRAME))
    }

    /// `comp_bwdref`, `single_ref_p2`.
    fn comp_bwdref(n: &Neighbours) -> usize {
        ref_count_ctx(
            n.counts(&[BWDREF_FRAME, ALTREF2_FRAME]),
            n.count_refs(ALTREF_FRAME),
        )
    }

    /// `comp_bwdref_p1`, `single_ref_p6`.
    fn comp_bwdref_p1(n: &Neighbours) -> usize {
        ref_count_ctx(n.count_refs(BWDREF_FRAME), n.count_refs(ALTREF2_FRAME))
    }

    /// `uni_comp_ref_p1`.
    fn uni_comp_ref_p1(n: &Neighbours) -> usize {
        ref_count_ctx(
            n.count_refs(LAST2_FRAME),
            n.counts(&[LAST3_FRAME, GOLDEN_FRAME]),
        )
    }

    /// `comp_mode`.
    fn comp_mode(n: &Neighbours) -> usize {
        let (above0, left0) = (n.above[0], n.left[0]);
        match (n.avail_u, n.avail_l) {
            (true, true) => {
                if n.above_single() && n.left_single() {
                    usize::from(check_backward(above0) ^ check_backward(left0))
                } else if n.above_single() {
                    2 + usize::from(check_backward(above0) || n.above_intra())
                } else if n.left_single() {
                    2 + usize::from(check_backward(left0) || n.left_intra())
                } else {
                    4
                }
            }
            (true, false) => {
                if n.above_single() {
                    usize::from(check_backward(above0))
                } else {
                    3
                }
            }
            (false, true) => {
                if n.left_single() {
                    usize::from(check_backward(left0))
                } else {
                    3
                }
            }
            (false, false) => 1,
        }
    }

    /// `comp_ref_type`.
    fn comp_ref_type(n: &Neighbours) -> usize {
        let samedir = |a: i8, b: i8| (a >= BWDREF_FRAME as i8) == (b >= BWDREF_FRAME as i8);
        let [above0, above1] = n.above;
        let [left0, left1] = n.left;
        let above_comp_inter = n.avail_u && !n.above_intra() && !n.above_single();
        let left_comp_inter = n.avail_l && !n.left_intra() && !n.left_single();
        let above_uni_comp = above_comp_inter && samedir(above0, above1);
        let left_uni_comp = left_comp_inter && samedir(left0, left1);
        if n.avail_u && !n.above_intra() && n.avail_l && !n.left_intra() {
            let same = usize::from(samedir(above0, left0));
            if !above_comp_inter && !left_comp_inter {
                1 + 2 * same
            } else if !above_comp_inter {
                if left_uni_comp { 3 + same } else { 1 }
            } else if !left_comp_inter {
                if above_uni_comp { 3 + same } else { 1 }
            } else if !above_uni_comp && !left_uni_comp {
                0
            } else if !above_uni_comp || !left_uni_comp {
                2
            } else {
                3 + usize::from((above0 == BWDREF_FRAME as i8) == (left0 == BWDREF_FRAME as i8))
            }
        } else if n.avail_u && n.avail_l {
            if above_comp_inter {
                1 + 2 * usize::from(above_uni_comp)
            } else if left_comp_inter {
                1 + 2 * usize::from(left_uni_comp)
            } else {
                2
            }
        } else if above_comp_inter {
            4 * usize::from(above_uni_comp)
        } else if left_comp_inter {
            4 * usize::from(left_uni_comp)
        } else {
            2
        }
    }
}

/// `get_mode( refList )` (5.11.26): the single prediction mode of the
/// motion vector of list `ref_list` of a block with `YMode` `y_mode`.
fn get_mode(y_mode: usize, ref_list: usize) -> usize {
    if ref_list == 0 {
        match y_mode {
            m if m < NEAREST_NEARESTMV => m,
            NEW_NEWMV | NEW_NEARESTMV | NEW_NEARMV => NEWMV,
            NEAREST_NEARESTMV | NEAREST_NEWMV => NEARESTMV,
            NEAR_NEARMV | NEAR_NEWMV => NEARMV,
            _ => GLOBALMV,
        }
    } else {
        match y_mode {
            NEW_NEWMV | NEAREST_NEWMV | NEAR_NEWMV => NEWMV,
            NEAREST_NEARESTMV | NEW_NEARESTMV => NEARESTMV,
            NEAR_NEARMV | NEW_NEARMV => NEARMV,
            _ => GLOBALMV,
        }
    }
}

/// `has_nearmv( )` (5.11.23).
fn has_nearmv(y_mode: usize) -> bool {
    matches!(y_mode, NEARMV | NEAR_NEARMV | NEAR_NEWMV | NEW_NEARMV)
}

impl<S: Symbols> Tile<'_, S> {
    /// `inter_frame_mode_info( )` (5.11.18).
    pub(crate) fn inter_frame_mode_info(&mut self, b: &mut Block) -> Result<()> {
        b.use_intrabc = false;
        let refs = |avail: bool, r: usize, c: usize| {
            if avail {
                self.blocks.mi(r, c).ref_frame
            } else {
                [INTRA_FRAME as i8, NONE]
            }
        };
        let n = Neighbours {
            avail_u: b.avail_u,
            avail_l: b.avail_l,
            above: refs(b.avail_u, b.mi_row.wrapping_sub(1), b.mi_col),
            left: refs(b.avail_l, b.mi_row, b.mi_col.wrapping_sub(1)),
        };
        b.skip = false;
        self.inter_segment_id(b, true)?;
        self.read_skip_mode(b)?;
        if b.skip_mode {
            b.skip = true;
        } else {
            self.read_skip(b)?;
        }
        if !self.hdr.segmentation.seg_id_pre_skip {
            self.inter_segment_id(b, false)?;
        }
        b.lossless = at(&self.hdr.lossless_array, b.segment_id);
        self.read_cdef(b);
        self.read_delta_qindex(b)?;
        self.read_delta_lf(b)?;
        self.read_deltas = false;
        self.read_is_inter(b, &n)?;
        if b.is_inter {
            self.inter_block_mode_info(b, &n)
        } else {
            self.intra_block_mode_info(b)
        }
    }

    /// `inter_segment_id( preSkip )` (5.11.19).
    fn inter_segment_id(&mut self, b: &mut Block, pre_skip: bool) -> Result<()> {
        let seg = &self.hdr.segmentation;
        if !seg.enabled {
            b.segment_id = 0;
            return Ok(());
        }
        let predicted = self.get_segment_id(b);
        if !seg.update_map {
            b.segment_id = predicted;
            return Ok(());
        }
        if pre_skip && !seg.seg_id_pre_skip {
            b.segment_id = 0;
            return Ok(());
        }
        if !pre_skip && b.skip {
            self.set_seg_pred_context(b, 0);
            b.segment_id = self.read_segment_id(b)?;
            return Ok(());
        }
        if seg.temporal_update {
            let ctx = usize::from(at(&self.left_seg_pred, b.mi_row))
                + usize::from(at(&self.above_seg_pred, b.mi_col));
            let seg_id_predicted =
                symbol(&mut self.sd, self.cdf.segment_id_predicted.get_mut(ctx))?;
            b.segment_id = if seg_id_predicted == 1 {
                predicted
            } else {
                self.read_segment_id(b)?
            };
            self.set_seg_pred_context(b, seg_id_predicted as u8);
        } else {
            b.segment_id = self.read_segment_id(b)?;
        }
        Ok(())
    }

    /// Sets `AboveSegPredContext` and `LeftSegPredContext` over the block.
    fn set_seg_pred_context(&mut self, b: &Block, value: u8) {
        let bw4 = usize::from(at(&NUM_4X4_BLOCKS_WIDE, b.mi_size));
        let bh4 = usize::from(at(&NUM_4X4_BLOCKS_HIGH, b.mi_size));
        for ctx in self.above_seg_pred.iter_mut().skip(b.mi_col).take(bw4) {
            *ctx = value;
        }
        for ctx in self.left_seg_pred.iter_mut().skip(b.mi_row).take(bh4) {
            *ctx = value;
        }
    }

    /// `get_segment_id( )` (5.11.21): the smallest of `PrevSegmentIds`
    /// over the part of the block inside the frame.
    fn get_segment_id(&self, b: &Block) -> usize {
        let prev = &self.refs.prev_segment_ids;
        if prev.is_empty() {
            return 0;
        }
        let bw4 = usize::from(at(&NUM_4X4_BLOCKS_WIDE, b.mi_size));
        let bh4 = usize::from(at(&NUM_4X4_BLOCKS_HIGH, b.mi_size));
        let x_mis = bw4.min(self.mi_cols.saturating_sub(b.mi_col));
        let y_mis = bh4.min(self.mi_rows.saturating_sub(b.mi_row));
        let mut seg = 7;
        for y in 0..y_mis {
            for x in 0..x_mis {
                let i = (b.mi_row + y) * self.mi_cols + b.mi_col + x;
                seg = seg.min(usize::from(at(prev, i)));
            }
        }
        seg
    }

    /// `read_skip_mode( )` (5.11.10).
    fn read_skip_mode(&mut self, b: &mut Block) -> Result<()> {
        b.skip_mode = false;
        if self.seg_feature_active(b, SEG_LVL_SKIP)
            || self.seg_feature_active(b, SEG_LVL_REF_FRAME)
            || self.seg_feature_active(b, SEG_LVL_GLOBALMV)
            || !self.hdr.skip_mode_present
            || block_width(b.mi_size) < 8
            || block_height(b.mi_size) < 8
        {
            return Ok(());
        }
        let mut ctx = 0;
        if b.avail_u {
            ctx += usize::from(self.blocks.mi(b.mi_row - 1, b.mi_col).skip_mode);
        }
        if b.avail_l {
            ctx += usize::from(self.blocks.mi(b.mi_row, b.mi_col - 1).skip_mode);
        }
        b.skip_mode = symbol(&mut self.sd, self.cdf.skip_mode.get_mut(ctx))? == 1;
        Ok(())
    }

    /// `FeatureData[ segment_id ][ SEG_LVL_REF_FRAME ]`.
    fn segment_ref_frame(&self, b: &Block) -> i8 {
        at2(
            &self.hdr.segmentation.feature_data,
            b.segment_id,
            SEG_LVL_REF_FRAME,
        ) as i8
    }

    /// `read_is_inter( )` (5.11.20).
    fn read_is_inter(&mut self, b: &mut Block, n: &Neighbours) -> Result<()> {
        b.is_inter = if b.skip_mode {
            true
        } else if self.seg_feature_active(b, SEG_LVL_REF_FRAME) {
            self.segment_ref_frame(b) != INTRA_FRAME as i8
        } else if self.seg_feature_active(b, SEG_LVL_GLOBALMV) {
            true
        } else {
            let ctx = match (n.avail_u, n.avail_l) {
                (true, true) => {
                    if n.left_intra() && n.above_intra() {
                        3
                    } else {
                        usize::from(n.left_intra() || n.above_intra())
                    }
                }
                (true, false) => 2 * usize::from(n.above_intra()),
                (false, true) => 2 * usize::from(n.left_intra()),
                (false, false) => 0,
            };
            symbol(&mut self.sd, self.cdf.is_inter.get_mut(ctx))? == 1
        };
        Ok(())
    }

    /// `intra_block_mode_info( )` (5.11.22).
    fn intra_block_mode_info(&mut self, b: &mut Block) -> Result<()> {
        b.ref_frame = [INTRA_FRAME as i8, NONE];
        let ctx = usize::from(at(&SIZE_GROUP, b.mi_size));
        b.y_mode = symbol(&mut self.sd, self.cdf.y_mode.get_mut(ctx))?;
        self.intra_modes(b)
    }

    /// `inter_block_mode_info( )` (5.11.23).
    fn inter_block_mode_info(&mut self, b: &mut Block, n: &Neighbours) -> Result<()> {
        self.read_ref_frames(b, n)?;
        let is_compound = b.ref_frame[1] > INTRA_FRAME as i8;
        let stack = self.search(b).find_mv_stack(is_compound);
        b.y_mode = if b.skip_mode {
            NEAREST_NEARESTMV
        } else if self.seg_feature_active(b, SEG_LVL_SKIP)
            || self.seg_feature_active(b, SEG_LVL_GLOBALMV)
        {
            GLOBALMV
        } else if is_compound {
            let ctx = usize::from(at2(
                &COMPOUND_MODE_CTX_MAP,
                stack.ref_mv_context >> 1,
                stack.new_mv_context.min(COMP_NEWMV_CTXS - 1),
            ));
            NEAREST_NEARESTMV + symbol(&mut self.sd, self.cdf.compound_mode.get_mut(ctx))?
        } else if symbol(&mut self.sd, self.cdf.new_mv.get_mut(stack.new_mv_context))? == 0 {
            NEWMV
        } else if symbol(
            &mut self.sd,
            self.cdf.zero_mv.get_mut(stack.zero_mv_context),
        )? == 0
        {
            GLOBALMV
        } else if symbol(&mut self.sd, self.cdf.ref_mv.get_mut(stack.ref_mv_context))? == 0 {
            NEARESTMV
        } else {
            NEARMV
        };
        let mut ref_mv_idx = 0;
        let drl = if b.y_mode == NEWMV || b.y_mode == NEW_NEWMV {
            Some(0..2)
        } else if has_nearmv(b.y_mode) {
            ref_mv_idx = 1;
            Some(1..3)
        } else {
            None
        };
        for idx in drl.into_iter().flatten() {
            if stack.num_mv_found > idx + 1 {
                let ctx = usize::from(at(&stack.drl_ctx_stack, idx));
                if symbol(&mut self.sd, self.cdf.drl_mode.get_mut(ctx))? == 0 {
                    ref_mv_idx = idx;
                    break;
                }
                ref_mv_idx = idx + 1;
            }
        }
        for i in 0..1 + usize::from(is_compound) {
            let comp_mode = get_mode(b.y_mode, i);
            let pred_mv = if comp_mode == GLOBALMV {
                at(&stack.global_mvs, i)
            } else {
                let pos =
                    if comp_mode == NEARESTMV || (comp_mode == NEWMV && stack.num_mv_found <= 1) {
                        0
                    } else {
                        ref_mv_idx
                    };
                stack.ref_stack_mv(pos, i)
            };
            let mv = if comp_mode == NEWMV {
                self.read_mv(pred_mv, 0)?
            } else {
                pred_mv
            };
            if let Some(slot) = b.mv.get_mut(i) {
                *slot = mv;
            }
        }
        if b.mv
            .iter()
            .take(1 + usize::from(is_compound))
            .flatten()
            .any(|v| v.unsigned_abs() >= 1 << 14)
        {
            return Err(Error::Invalid("a motion vector is not valid (6.10.25)"));
        }
        self.read_interintra_mode(b, is_compound)?;
        self.read_motion_mode(b, is_compound)?;
        self.read_compound_type(b, is_compound)?;
        if usize::from(self.hdr.interpolation_filter) == SWITCHABLE {
            let dirs = if self.seq.enable_dual_filter { 2 } else { 1 };
            for dir in 0..dirs {
                let filter = if self.needs_interp_filter(b) {
                    let ctx = self.interp_filter_ctx(b, dir);
                    symbol(&mut self.sd, self.cdf.interp_filter.get_mut(ctx))?
                } else {
                    EIGHTTAP
                };
                if let Some(slot) = b.interp_filter.get_mut(dir) {
                    *slot = filter as u8;
                }
            }
            if !self.seq.enable_dual_filter {
                b.interp_filter[1] = b.interp_filter[0];
            }
        } else {
            b.interp_filter = [self.hdr.interpolation_filter; 2];
        }
        Ok(())
    }

    /// `GmType[ refFrame ]`.
    fn gm_type(&self, ref_frame: i8) -> usize {
        usize::try_from(ref_frame).map_or(0, |r| usize::from(at(&self.hdr.gm_type, r)))
    }

    /// `needs_interp_filter( )` (5.11.23).
    fn needs_interp_filter(&self, b: &Block) -> bool {
        let large = block_width(b.mi_size).min(block_height(b.mi_size)) >= 8;
        if b.skip_mode || b.motion_mode == LOCALWARP {
            false
        } else if large && b.y_mode == GLOBALMV {
            self.gm_type(b.ref_frame[0]) == TRANSLATION
        } else if large && b.y_mode == GLOBAL_GLOBALMV {
            self.gm_type(b.ref_frame[0]) == TRANSLATION
                || self.gm_type(b.ref_frame[1]) == TRANSLATION
        } else {
            true
        }
    }

    /// The context of `interp_filter[ dir ]` (8.3.2).
    fn interp_filter_ctx(&self, b: &Block, dir: usize) -> usize {
        let mut ctx = ((dir & 1) * 2 + usize::from(b.ref_frame[1] > INTRA_FRAME as i8)) * 4;
        let filter_type = |avail: bool, r: usize, c: usize| {
            let mi = self.blocks.mi(r, c);
            if avail && mi.ref_frame.contains(&b.ref_frame[0]) {
                usize::from(at(&mi.interp_filter, dir))
            } else {
                3
            }
        };
        let left_type = filter_type(b.avail_l, b.mi_row, b.mi_col.wrapping_sub(1));
        let above_type = filter_type(b.avail_u, b.mi_row.wrapping_sub(1), b.mi_col);
        ctx += if left_type == above_type {
            left_type
        } else if left_type == 3 {
            above_type
        } else if above_type == 3 {
            left_type
        } else {
            3
        };
        ctx
    }

    /// `read_ref_frames( )` (5.11.25).
    fn read_ref_frames(&mut self, b: &mut Block, n: &Neighbours) -> Result<()> {
        let r = |f: usize| f as i8;
        if b.skip_mode {
            b.ref_frame = self.hdr.skip_mode_frame.map(|f| f as i8);
            return Ok(());
        }
        if self.seg_feature_active(b, SEG_LVL_REF_FRAME) {
            b.ref_frame = [self.segment_ref_frame(b), NONE];
            return Ok(());
        }
        if self.seg_feature_active(b, SEG_LVL_SKIP) || self.seg_feature_active(b, SEG_LVL_GLOBALMV)
        {
            b.ref_frame = [r(LAST_FRAME), NONE];
            return Ok(());
        }
        let bw4 = usize::from(at(&NUM_4X4_BLOCKS_WIDE, b.mi_size));
        let bh4 = usize::from(at(&NUM_4X4_BLOCKS_HIGH, b.mi_size));
        let comp_mode = if self.hdr.reference_select && bw4.min(bh4) >= 2 {
            let ctx = RefContexts::comp_mode(n);
            symbol(&mut self.sd, self.cdf.comp_mode.get_mut(ctx))?
        } else {
            0
        };
        let cdf = &mut self.cdf;
        let sd = &mut self.sd;
        b.ref_frame = if comp_mode == COMPOUND_REFERENCE {
            let ctx = RefContexts::comp_ref_type(n);
            let comp_ref_type = symbol(sd, cdf.comp_ref_type.get_mut(ctx))?;
            let uni = |sd: &mut S, cdf: &mut crate::cdf::Cdfs, ctx: usize, i: usize| {
                symbol(sd, cdf.uni_comp_ref.get_mut(ctx).and_then(|c| c.get_mut(i)))
            };
            if comp_ref_type == UNIDIR_COMP_REFERENCE {
                if uni(sd, cdf, RefContexts::fwd_bwd(n), 0)? == 1 {
                    [r(BWDREF_FRAME), r(ALTREF_FRAME)]
                } else if uni(sd, cdf, RefContexts::uni_comp_ref_p1(n), 1)? == 1 {
                    if uni(sd, cdf, RefContexts::comp_ref_p2(n), 2)? == 1 {
                        [r(LAST_FRAME), r(GOLDEN_FRAME)]
                    } else {
                        [r(LAST_FRAME), r(LAST3_FRAME)]
                    }
                } else {
                    [r(LAST_FRAME), r(LAST2_FRAME)]
                }
            } else {
                let comp = |sd: &mut S, cdf: &mut crate::cdf::Cdfs, ctx: usize, i: usize| {
                    symbol(sd, cdf.comp_ref.get_mut(ctx).and_then(|c| c.get_mut(i)))
                };
                let first = if comp(sd, cdf, RefContexts::comp_ref(n), 0)? == 0 {
                    if comp(sd, cdf, RefContexts::comp_ref_p1(n), 1)? == 1 {
                        LAST2_FRAME
                    } else {
                        LAST_FRAME
                    }
                } else if comp(sd, cdf, RefContexts::comp_ref_p2(n), 2)? == 1 {
                    GOLDEN_FRAME
                } else {
                    LAST3_FRAME
                };
                let bwd = |sd: &mut S, cdf: &mut crate::cdf::Cdfs, ctx: usize, i: usize| {
                    symbol(sd, cdf.comp_bwd_ref.get_mut(ctx).and_then(|c| c.get_mut(i)))
                };
                let second = if bwd(sd, cdf, RefContexts::comp_bwdref(n), 0)? == 0 {
                    if bwd(sd, cdf, RefContexts::comp_bwdref_p1(n), 1)? == 1 {
                        ALTREF2_FRAME
                    } else {
                        BWDREF_FRAME
                    }
                } else {
                    ALTREF_FRAME
                };
                [r(first), r(second)]
            }
        } else {
            let single = |sd: &mut S, cdf: &mut crate::cdf::Cdfs, ctx: usize, i: usize| {
                symbol(sd, cdf.single_ref.get_mut(ctx).and_then(|c| c.get_mut(i)))
            };
            let first = if single(sd, cdf, RefContexts::fwd_bwd(n), 0)? == 1 {
                if single(sd, cdf, RefContexts::comp_bwdref(n), 1)? == 0 {
                    if single(sd, cdf, RefContexts::comp_bwdref_p1(n), 5)? == 1 {
                        ALTREF2_FRAME
                    } else {
                        BWDREF_FRAME
                    }
                } else {
                    ALTREF_FRAME
                }
            } else if single(sd, cdf, RefContexts::comp_ref(n), 2)? == 1 {
                if single(sd, cdf, RefContexts::comp_ref_p2(n), 4)? == 1 {
                    GOLDEN_FRAME
                } else {
                    LAST3_FRAME
                }
            } else if single(sd, cdf, RefContexts::comp_ref_p1(n), 3)? == 1 {
                LAST2_FRAME
            } else {
                LAST_FRAME
            };
            [r(first), NONE]
        };
        Ok(())
    }

    /// `read_interintra_mode( isCompound )` (5.11.28).
    fn read_interintra_mode(&mut self, b: &mut Block, is_compound: bool) -> Result<()> {
        b.interintra = false;
        if b.skip_mode
            || !self.seq.enable_interintra_compound
            || is_compound
            || !(BLOCK_8X8..=BLOCK_32X32).contains(&b.mi_size)
        {
            return Ok(());
        }
        let ctx = usize::from(at(&SIZE_GROUP, b.mi_size)).saturating_sub(1);
        b.interintra = symbol(&mut self.sd, self.cdf.inter_intra.get_mut(ctx))? == 1;
        if b.interintra {
            b.interintra_mode = symbol(&mut self.sd, self.cdf.inter_intra_mode.get_mut(ctx))?;
            b.ref_frame[1] = INTRA_FRAME as i8;
            b.angle_delta_y = 0;
            b.angle_delta_uv = 0;
            b.use_filter_intra = false;
            b.wedge_interintra =
                symbol(&mut self.sd, self.cdf.wedge_inter_intra.get_mut(b.mi_size))? == 1;
            if b.wedge_interintra {
                b.wedge_index = symbol(&mut self.sd, self.cdf.wedge_index.get_mut(b.mi_size))?;
                b.wedge_sign = 0;
            }
        }
        Ok(())
    }

    /// `is_scaled( refFrame )` (5.11.27).
    pub(crate) fn is_scaled(&self, ref_frame: i8) -> bool {
        let Some(r) = self.refs.get(ref_frame) else {
            return false;
        };
        let size = &self.hdr.size;
        let (fw, fh) = (u64::from(size.frame_width), u64::from(size.frame_height));
        let x_scale = ((u64::from(r.slot.upscaled_width) << REF_SCALE_SHIFT) + fw / 2) / fw.max(1);
        let y_scale = ((u64::from(r.slot.frame_height) << REF_SCALE_SHIFT) + fh / 2) / fh.max(1);
        let no_scale = 1 << REF_SCALE_SHIFT;
        x_scale != no_scale || y_scale != no_scale
    }

    /// `read_motion_mode( isCompound )` (5.11.27).
    fn read_motion_mode(&mut self, b: &mut Block, is_compound: bool) -> Result<()> {
        b.motion_mode = SIMPLE;
        if b.skip_mode
            || !self.hdr.is_motion_mode_switchable
            || block_width(b.mi_size).min(block_height(b.mi_size)) < 8
        {
            return Ok(());
        }
        if !self.hdr.force_integer_mv
            && (b.y_mode == GLOBALMV || b.y_mode == GLOBAL_GLOBALMV)
            && self.gm_type(b.ref_frame[0]) > TRANSLATION
        {
            return Ok(());
        }
        if is_compound
            || b.ref_frame[1] == INTRA_FRAME as i8
            || !self.has_overlappable_candidates(b)
        {
            return Ok(());
        }
        self.find_warp_samples(b);
        if self.hdr.force_integer_mv
            || b.num_samples == 0
            || !self.hdr.allow_warped_motion
            || self.is_scaled(b.ref_frame[0])
        {
            let use_obmc = symbol(&mut self.sd, self.cdf.use_obmc.get_mut(b.mi_size))? == 1;
            b.motion_mode = if use_obmc { OBMC } else { SIMPLE };
        } else {
            b.motion_mode = symbol(&mut self.sd, self.cdf.motion_mode.get_mut(b.mi_size))?;
        }
        Ok(())
    }

    /// `read_compound_type( isCompound )` (5.11.29).
    fn read_compound_type(&mut self, b: &mut Block, is_compound: bool) -> Result<()> {
        b.comp_group_idx = 0;
        b.compound_idx = 1;
        if b.skip_mode {
            b.compound_type = COMPOUND_AVERAGE;
            return Ok(());
        }
        if !is_compound {
            b.compound_type = match (b.interintra, b.wedge_interintra) {
                (true, true) => COMPOUND_WEDGE,
                (true, false) => COMPOUND_INTRA,
                (false, _) => COMPOUND_AVERAGE,
            };
            return Ok(());
        }
        let n = at(&WEDGE_BITS, b.mi_size);
        if self.seq.enable_masked_compound {
            let ctx = self.comp_group_idx_ctx(b);
            b.comp_group_idx = symbol(&mut self.sd, self.cdf.comp_group_idx.get_mut(ctx))? as u8;
        }
        b.compound_type = if b.comp_group_idx == 0 {
            if self.seq.enable_jnt_comp {
                let ctx = self.compound_idx_ctx(b);
                b.compound_idx = symbol(&mut self.sd, self.cdf.compound_idx.get_mut(ctx))? as u8;
                if b.compound_idx == 1 {
                    COMPOUND_AVERAGE
                } else {
                    COMPOUND_DISTANCE
                }
            } else {
                COMPOUND_AVERAGE
            }
        } else if n == 0 {
            COMPOUND_DIFFWTD
        } else {
            symbol(&mut self.sd, self.cdf.compound_type.get_mut(b.mi_size))?
        };
        if b.compound_type == COMPOUND_WEDGE {
            b.wedge_index = symbol(&mut self.sd, self.cdf.wedge_index.get_mut(b.mi_size))?;
            b.wedge_sign = self.sd.read_literal(1) as usize;
        } else if b.compound_type == COMPOUND_DIFFWTD {
            b.mask_type = self.sd.read_literal(1) as usize;
        }
        Ok(())
    }

    /// The reference frames and a value of an array of the mode info of
    /// the blocks above and to the left, where they are available.
    fn neighbour_info(
        &self,
        b: &Block,
        f: impl Fn(&crate::tile::ModeInfo) -> usize,
    ) -> [Option<([i8; 2], usize)>; 2] {
        let get = |avail: bool, r: usize, c: usize| {
            avail.then(|| {
                let mi = self.blocks.mi(r, c);
                (mi.ref_frame, f(&mi))
            })
        };
        [
            get(b.avail_u, b.mi_row.wrapping_sub(1), b.mi_col),
            get(b.avail_l, b.mi_row, b.mi_col.wrapping_sub(1)),
        ]
    }

    /// The context of `comp_group_idx` (8.3.2).
    fn comp_group_idx_ctx(&self, b: &Block) -> usize {
        let mut ctx = 0;
        for (refs, idx) in self
            .neighbour_info(b, |mi| usize::from(mi.comp_group_idx))
            .into_iter()
            .flatten()
        {
            if refs[1] > INTRA_FRAME as i8 {
                ctx += idx;
            } else if refs[0] == ALTREF_FRAME as i8 {
                ctx += 3;
            }
        }
        ctx.min(5)
    }

    /// The context of `compound_idx` (8.3.2).
    fn compound_idx_ctx(&self, b: &Block) -> usize {
        let dist = |r: i8| {
            let hint = usize::try_from(r).map_or(0, |r| at(&self.hdr.order_hints, r));
            crate::frame::get_relative_dist(self.seq, hint, self.hdr.order_hint).abs()
        };
        let mut ctx = if dist(b.ref_frame[0]) == dist(b.ref_frame[1]) {
            3
        } else {
            0
        };
        for (refs, idx) in self
            .neighbour_info(b, |mi| usize::from(mi.compound_idx))
            .into_iter()
            .flatten()
        {
            if refs[1] > INTRA_FRAME as i8 {
                ctx += idx;
            } else if refs[0] == ALTREF_FRAME as i8 {
                ctx += 1;
            }
        }
        ctx
    }

    /// The has overlappable candidates process (7.10.3).
    pub(crate) fn has_overlappable_candidates(&self, b: &Block) -> bool {
        let inter = |r: usize, c: usize| self.blocks.mi(r, c).ref_frame[0] > INTRA_FRAME as i8;
        if b.avail_u {
            let w4 = usize::from(at(&NUM_4X4_BLOCKS_WIDE, b.mi_size));
            let end = self.mi_cols.min(b.mi_col + w4);
            if (b.mi_col..end)
                .step_by(2)
                .any(|x4| inter(b.mi_row - 1, x4 | 1))
            {
                return true;
            }
        }
        if b.avail_l {
            let h4 = usize::from(at(&NUM_4X4_BLOCKS_HIGH, b.mi_size));
            let end = self.mi_rows.min(b.mi_row + h4);
            if (b.mi_row..end)
                .step_by(2)
                .any(|y4| inter(y4 | 1, b.mi_col - 1))
            {
                return true;
            }
        }
        false
    }

    /// The find warp samples process (7.10.4): `NumSamples`,
    /// `NumSamplesScanned` and `CandList` of the block.
    pub(crate) fn find_warp_samples(&self, b: &mut Block) {
        b.num_samples = 0;
        b.num_samples_scanned = 0;
        let w4 = usize::from(at(&NUM_4X4_BLOCKS_WIDE, b.mi_size));
        let h4 = usize::from(at(&NUM_4X4_BLOCKS_HIGH, b.mi_size));
        let wide = |size: u8| usize::from(at(&NUM_4X4_BLOCKS_WIDE, usize::from(size))).max(1);
        let high = |size: u8| usize::from(at(&NUM_4X4_BLOCKS_HIGH, usize::from(size))).max(1);
        let mut do_top_left = true;
        let mut do_top_right = true;
        if b.avail_u {
            let src_w = wide(self.blocks.mi(b.mi_row - 1, b.mi_col).mi_size);
            if w4 <= src_w {
                let col_offset = -((b.mi_col & (src_w - 1)) as isize);
                if col_offset < 0 {
                    do_top_left = false;
                }
                if col_offset + src_w as isize > w4 as isize {
                    do_top_right = false;
                }
                self.add_sample(b, -1, 0);
            } else {
                let mut i = 0;
                while i < w4.min(self.mi_cols.saturating_sub(b.mi_col)) {
                    let src_w = wide(self.blocks.mi(b.mi_row - 1, b.mi_col + i).mi_size);
                    self.add_sample(b, -1, i as isize);
                    i += w4.min(src_w);
                }
            }
        }
        if b.avail_l {
            let src_h = high(self.blocks.mi(b.mi_row, b.mi_col - 1).mi_size);
            if h4 <= src_h {
                let row_offset = -((b.mi_row & (src_h - 1)) as isize);
                if row_offset < 0 {
                    do_top_left = false;
                }
                self.add_sample(b, 0, -1);
            } else {
                let mut i = 0;
                while i < h4.min(self.mi_rows.saturating_sub(b.mi_row)) {
                    let src_h = high(self.blocks.mi(b.mi_row + i, b.mi_col - 1).mi_size);
                    self.add_sample(b, i as isize, -1);
                    i += h4.min(src_h);
                }
            }
        }
        if do_top_left {
            self.add_sample(b, -1, -1);
        }
        if do_top_right && w4.max(h4) <= 16 {
            self.add_sample(b, -1, w4 as isize);
        }
        if b.num_samples == 0 && b.num_samples_scanned > 0 {
            b.num_samples = 1;
        }
    }

    /// The add sample process (7.10.4.2).
    fn add_sample(&self, b: &mut Block, delta_row: isize, delta_col: isize) {
        if b.num_samples_scanned >= LEAST_SQUARES_SAMPLES_MAX {
            return;
        }
        let mv_row = b.mi_row as isize + delta_row;
        let mv_col = b.mi_col as isize + delta_col;
        let inside = |r: isize, c: isize| {
            usize::try_from(r)
                .ok()
                .zip(usize::try_from(c).ok())
                .filter(|&(r, c)| {
                    (self.mi_row_start..self.mi_row_end).contains(&r)
                        && (self.mi_col_start..self.mi_col_end).contains(&c)
                })
        };
        let Some((mv_row, mv_col)) = inside(mv_row, mv_col) else {
            return;
        };
        let mi = self.blocks.mi(mv_row, mv_col);
        if mi.ref_frame[0] == NONE || mi.ref_frame[0] != b.ref_frame[0] || mi.ref_frame[1] != NONE {
            return;
        }
        let cand_sz = usize::from(mi.mi_size);
        let cand_w4 = usize::from(at(&NUM_4X4_BLOCKS_WIDE, cand_sz)).max(1);
        let cand_h4 = usize::from(at(&NUM_4X4_BLOCKS_HIGH, cand_sz)).max(1);
        let cand_row = mv_row & !(cand_h4 - 1);
        let cand_col = mv_col & !(cand_w4 - 1);
        let mid_y = (cand_row * 4 + cand_h4 * 2) as i32 - 1;
        let mid_x = (cand_col * 4 + cand_w4 * 2) as i32 - 1;
        let threshold = (block_width(b.mi_size).max(block_height(b.mi_size)) as i32).clamp(16, 112);
        let cand_mv: Mv = self.blocks.mi(cand_row, cand_col).mv_at(0);
        let mv_diff_row = (cand_mv[0] - b.mv[0][0]).abs();
        let mv_diff_col = (cand_mv[1] - b.mv[0][1]).abs();
        let valid = mv_diff_row + mv_diff_col <= threshold;
        let cand = [
            mid_y * 8,
            mid_x * 8,
            mid_y * 8 + cand_mv[0],
            mid_x * 8 + cand_mv[1],
        ];
        b.num_samples_scanned += 1;
        if !valid && b.num_samples_scanned > 1 {
            return;
        }
        if let Some(slot) = b.cand_list.get_mut(b.num_samples) {
            *slot = cand;
        }
        if valid {
            b.num_samples += 1;
        }
    }
}
