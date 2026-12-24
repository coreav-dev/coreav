//! The prediction of inter blocks: `compute_prediction( )` (5.11.33) and the
//! inter prediction process (7.11.3.1), with the motion vector scaling of
//! 7.11.3.3, the compound and inter-intra masks of 7.11.3.11 to 7.11.3.13,
//! the mask blend of 7.11.3.14 and the distance weights of 7.11.3.15,
//! around the kernels of `coreav-kernels-av1`.

use coreav_kernels_av1::{
    BitDepth, Blend, InterBlock, InterIntraMode, InterpFilter, Mask, Pixel, WarpBlock,
    block_inter_prediction, block_warp, difference_weight_mask, distance_weights, inter_intra_mask,
    obmc_mask, overlap_blend, setup_shear, warp_estimation, wedge_mask, write_compound,
    write_inter_intra, write_prediction,
};

use crate::blocks::ModeInfo;
use crate::error::{Error, Result};
use crate::frame::get_relative_dist;
use crate::mv::Mv;
use crate::recon::{Planes, Reconstruction, Samples, Scratch, inter, motion_vector_scaling, room};
use crate::stored::Area;
use crate::tables::{
    BLOCK_8X8, COMPOUND_DIFFWTD, COMPOUND_DISTANCE, COMPOUND_INTRA, COMPOUND_WEDGE,
    GLOBAL_GLOBALMV, GLOBALMV, II_DC_PRED, II_H_PRED, II_V_PRED, INTRA_FRAME, LOCALWARP,
    MI_HEIGHT_LOG2, MI_SIZE, MI_WIDTH_LOG2, NUM_4X4_BLOCKS_HIGH, NUM_4X4_BLOCKS_WIDE, OBMC,
    SCALE_SUBPEL_BITS, TRANSLATION, WARPEDMODEL_PREC_BITS,
};
use crate::tile::{Block, at, block_height, block_width, plane_residual_size};

/// The interpolation filter `InterpFilters` holds.
fn interp_filter(value: u8) -> InterpFilter {
    match value {
        0 => InterpFilter::EightTap,
        1 => InterpFilter::EightTapSmooth,
        2 => InterpFilter::EightTapSharp,
        _ => InterpFilter::Bilinear,
    }
}

/// The intra mode of an inter-intra block's mask, from `interintra_mode`.
fn inter_intra_mode(value: usize) -> InterIntraMode {
    match value {
        II_DC_PRED => InterIntraMode::Dc,
        II_V_PRED => InterIntraMode::V,
        II_H_PRED => InterIntraMode::H,
        _ => InterIntraMode::Smooth,
    }
}

/// The errors of predictions that the decoder's own bounds give: none of
/// them follows from a stream.
const MASK_ERROR: Error = Error::Invalid("a compound or inter-intra mask is outside its block");
const READ_ERROR: Error = Error::Invalid("an inter prediction reads samples outside its reference");
const WRITE_ERROR: Error = Error::Invalid("an inter prediction writes samples outside the frame");

impl Reconstruction<'_> {
    /// `compute_prediction( )` (5.11.33): the inter prediction of each plane
    /// of an inter block, in pieces whose motion vectors are those of the
    /// luma blocks they cover where a chroma block covers several and none
    /// is intra, after the intra prediction of an inter-intra block, with
    /// the warp estimation (7.11.3.8) of a `LOCALWARP` block.
    pub(crate) fn compute_prediction(&mut self, b: &Block) -> Result<()> {
        if !b.is_inter {
            return Ok(());
        }
        self.scratch.local_warp = if b.motion_mode == LOCALWARP {
            let samples = b.cand_list.get(..b.num_samples).unwrap_or_default();
            let size = (
                usize::from(at(&NUM_4X4_BLOCKS_WIDE, b.mi_size)),
                usize::from(at(&NUM_4X4_BLOCKS_HIGH, b.mi_size)),
            );
            warp_estimation(samples, (b.mi_row, b.mi_col), size, b.mv[0])
                .filter(|params| setup_shear(params).is_some())
        } else {
            None
        };
        #[cfg(test)]
        if b.motion_mode == LOCALWARP && self.scratch.local_warp.is_none() {
            crate::tile::tests::coverage::invalid_local_warp();
        }
        #[cfg(test)]
        if b.use_intrabc {
            crate::tile::tests::coverage::intrabc();
        }
        let inter_intra = b.ref_frame[1] == INTRA_FRAME as i8;
        for plane in 0..if b.has_chroma { 3 } else { 1 } {
            let plane_sz = plane_residual_size(self.subsampling(plane), b.mi_size);
            let num4x4_w = usize::from(at(&NUM_4X4_BLOCKS_WIDE, plane_sz));
            let num4x4_h = usize::from(at(&NUM_4X4_BLOCKS_HIGH, plane_sz));
            let (sub_x, sub_y) = self.subsampling(plane);
            let base_x = (b.mi_col >> sub_x) * MI_SIZE;
            let base_y = (b.mi_row >> sub_y) * MI_SIZE;
            let mut cand_row = (b.mi_row >> sub_y) << sub_y;
            let mut cand_col = (b.mi_col >> sub_x) << sub_x;
            if inter_intra {
                self.predict_inter_intra_intra(b, plane, (base_x, base_y), (num4x4_w, num4x4_h))?;
            }
            let mut pred_w = block_width(b.mi_size) >> sub_x;
            let mut pred_h = block_height(b.mi_size) >> sub_y;
            // Where the chroma block covers no luma block but its own,
            // `someUseIntra` changes nothing below.
            let covers_several = pred_w < num4x4_w * 4 || pred_h < num4x4_h * 4;
            let some_use_intra = covers_several
                && (0..num4x4_h << sub_y).any(|r| {
                    (0..num4x4_w << sub_x).any(|c| {
                        self.blocks.mi(cand_row + r, cand_col + c).ref_frame[0] == INTRA_FRAME as i8
                    })
                });
            if some_use_intra {
                pred_w = num4x4_w * 4;
                pred_h = num4x4_h * 4;
                cand_row = b.mi_row;
                cand_col = b.mi_col;
            }
            for (r, y) in (0..num4x4_h * 4).step_by(pred_h.max(1)).enumerate() {
                for (c, x) in (0..num4x4_w * 4).step_by(pred_w.max(1)).enumerate() {
                    let at = (base_x + x, base_y + y);
                    self.predict_inter(
                        b,
                        plane,
                        at,
                        (pred_w, pred_h),
                        (cand_row + r, cand_col + c),
                    )?;
                }
            }
        }
        Ok(())
    }

    /// `predict_inter( plane, x, y, w, h, candRow, candCol )` (7.11.3.1),
    /// with the overlapped motion compensation (7.11.3.9) of an OBMC block.
    fn predict_inter(
        &mut self,
        b: &Block,
        plane: usize,
        (x, y): (usize, usize),
        (w, h): (usize, usize),
        (cand_row, cand_col): (usize, usize),
    ) -> Result<()> {
        let mi = self.blocks.mi(cand_row, cand_col);
        let is_compound = mi.ref_frame[1] > INTRA_FRAME as i8;
        let inter_intra = b.ref_frame[1] == INTRA_FRAME as i8;
        let lists = if is_compound { 2 } else { 1 };
        let (sub_x, sub_y) = self.subsampling(plane);
        let filter = mi.interp_filter.map(interp_filter);
        let bit_depth = self.bit_depth()?;
        if b.use_intrabc {
            let size = &self.hdr.size;
            let (start_x, start_y, x_step, y_step) = motion_vector_scaling(
                (i64::from(size.frame_width), i64::from(size.frame_height)),
                (i64::from(size.upscaled_width), i64::from(size.frame_height)),
                (sub_x, sub_y),
                (x, y),
                mi.mv_at(0),
            );
            let block = InterBlock {
                x: start_x,
                y: start_y,
                x_step,
                y_step,
                w,
                h,
                last_x: ((self.mi_cols * MI_SIZE + sub_x) >> sub_x).saturating_sub(1),
                last_y: ((self.mi_rows * MI_SIZE + sub_y) >> sub_y).saturating_sub(1),
                filter,
                compound: false,
            };
            let pred = &mut self.scratch.preds[0];
            let done = match &mut *self.samples {
                Samples::Eight(planes) => inter(planes, plane, x, y, &block, bit_depth, pred),
                Samples::High(planes) => inter(planes, plane, x, y, &block, bit_depth, pred),
            };
            return done.ok_or(Error::Invalid(
                "an intra block copy reads or writes samples outside the frame",
            ));
        }
        // Put back once written; an error ends the tile.
        let mut preds = core::mem::take(&mut self.scratch.preds);
        for (list, pred) in preds.iter_mut().enumerate().take(lists) {
            let ref_frame = at(&mi.ref_frame, list);
            let warp = self.warp_params(b, ref_frame, (w, h));
            #[cfg(test)]
            crate::tile::tests::coverage::inter_prediction(
                mi.interp_filter,
                self.refs.is_scaled(self.hdr, ref_frame),
                warp.filter(|_| plane == 0)
                    .map(|_| b.motion_mode == LOCALWARP),
                plane > 0
                    && warp.is_none()
                    && self
                        .warp_params(
                            b,
                            ref_frame,
                            (block_width(b.mi_size), block_height(b.mi_size)),
                        )
                        .is_some(),
            );
            let at = ((x, y), (w, h));
            self.reference_prediction(
                plane,
                ref_frame,
                mi.mv_at(list),
                at,
                filter,
                is_compound,
                warp,
                pred,
            )?;
        }
        if !is_compound && !inter_intra {
            let done = match &mut *self.samples {
                Samples::Eight(planes) => {
                    write_single(planes, plane, (x, y), (w, h), &preds[0], bit_depth)
                }
                Samples::High(planes) => {
                    write_single(planes, plane, (x, y), (w, h), &preds[0], bit_depth)
                }
            };
            done.ok_or(WRITE_ERROR)?;
            self.scratch.preds = preds;
            if b.motion_mode == OBMC {
                self.overlapped_motion_compensation(b, plane, (w, h))?;
            }
            return Ok(());
        }
        #[cfg(test)]
        if plane == 0 {
            crate::tile::tests::coverage::blend(
                b.compound_type,
                inter_intra.then_some(b.interintra_mode),
                b.skip_mode,
            );
        }
        self.prepare_mask(b, plane, (w, h), &preds, bit_depth)?;
        let blend = match b.compound_type {
            COMPOUND_WEDGE | COMPOUND_DIFFWTD => None,
            COMPOUND_DISTANCE => {
                let dist = |list: usize| {
                    let ref_frame = usize::try_from(at(&mi.ref_frame, list)).unwrap_or(0);
                    let hint = at(&self.hdr.order_hints, ref_frame);
                    get_relative_dist(self.seq, hint, self.hdr.order_hint).unsigned_abs()
                };
                #[cfg(test)]
                crate::tile::tests::coverage::distance(dist(0), dist(1));
                let (fwd, bck) = distance_weights(dist(0), dist(1));
                Some(Blend::Distance { fwd, bck })
            }
            _ => Some(Blend::Average),
        };
        let mask = Mask {
            weights: &self.scratch.mask,
            stride: self.scratch.mask_stride,
            sub_x: sub_x == 1 && b.compound_type != COMPOUND_INTRA,
            sub_y: sub_y == 1 && b.compound_type != COMPOUND_INTRA,
        };
        #[cfg(test)]
        if blend.is_none() && !inter_intra && mask.sub_x && !mask.sub_y {
            crate::tile::tests::coverage::masked_422_chroma();
        }
        let blend = (!inter_intra).then(|| blend.unwrap_or(Blend::Mask(&mask)));
        let done = match &mut *self.samples {
            Samples::Eight(planes) => blend_into(
                planes,
                plane,
                (x, y),
                (w, h),
                &preds,
                blend,
                &mask,
                bit_depth,
            ),
            Samples::High(planes) => blend_into(
                planes,
                plane,
                (x, y),
                (w, h),
                &preds,
                blend,
                &mask,
                bit_depth,
            ),
        };
        self.scratch.preds = preds;
        done.ok_or(WRITE_ERROR)
    }

    /// The `warpParams` of the block warp process (7.11.3.5) for a `w` by
    /// `h` prediction of the block `b` from `ref_frame`: `LocalWarpParams`
    /// when `useWarp` (7.11.3.1) is 1, the reference's `gm_params` when it
    /// is 2, and `None` when it is 0.
    fn warp_params(&self, b: &Block, ref_frame: i8, (w, h): (usize, usize)) -> Option<[i64; 6]> {
        if w < 8 || h < 8 || self.hdr.force_integer_mv {
            return None;
        }
        if b.motion_mode == LOCALWARP && self.scratch.local_warp.is_some() {
            return self.scratch.local_warp;
        }
        let r = usize::try_from(ref_frame).ok()?;
        let global = (b.y_mode == GLOBALMV || b.y_mode == GLOBAL_GLOBALMV)
            && usize::from(*self.hdr.gm_type.get(r)?) > TRANSLATION;
        let params = self.hdr.gm_params.get(r)?.map(i64::from);
        (global && !self.refs.is_scaled(self.hdr, ref_frame) && setup_shear(&params).is_some())
            .then_some(params)
    }

    /// Sets `pred` to `preds[ refList ]` of the inter prediction process
    /// (7.11.3.1) for the `w` by `h` block at `(x, y)` of `plane` from
    /// `ref_frame`: the block warp process (7.11.3.5) with `warp`, or else
    /// the block inter prediction process (7.11.3.4) with the motion vector
    /// `mv` scaled (7.11.3.3) and the interpolation filter `filter`.
    #[allow(clippy::too_many_arguments)]
    fn reference_prediction(
        &mut self,
        plane: usize,
        ref_frame: i8,
        mv: Mv,
        ((x, y), (w, h)): ((usize, usize), (usize, usize)),
        filter: [InterpFilter; 2],
        compound: bool,
        warp: Option<[i64; 6]>,
        pred: &mut Vec<i32>,
    ) -> Result<()> {
        let reference = self.refs.get(ref_frame).ok_or(Error::Invalid(
            "an inter block's reference frame is not a reference",
        ))?;
        let (sub_x, sub_y) = self.subsampling(plane);
        let slot = &reference.slot;
        let last_x = ((slot.upscaled_width as usize + sub_x) >> sub_x).saturating_sub(1);
        let last_y = ((slot.frame_height as usize + sub_y) >> sub_y).saturating_sub(1);
        let bit_depth = self.bit_depth()?;
        let pred = room(pred, w * h);
        let Scratch { views, window, .. } = &mut *self.scratch;
        let view = usize::try_from(ref_frame)
            .ok()
            .and_then(|r| views.get_mut(r.checked_sub(1)?))
            .ok_or(READ_ERROR)?;
        let last = (last_x, last_y);
        let done = if let Some(params) = warp {
            let mut block = WarpBlock {
                params,
                x,
                y,
                w,
                h,
                sub_x: sub_x == 1,
                sub_y: sub_y == 1,
                last_x,
                last_y,
                compound,
            };
            let found = view.find(plane, sub_y, last, || warp_area(&block), window)?;
            block.params[0] -= (found.x as i64) << (WARPEDMODEL_PREC_BITS + sub_x);
            block.params[1] -= (found.y as i64) << (WARPEDMODEL_PREC_BITS + sub_y);
            (block.last_x, block.last_y) = (found.last_x, found.last_y);
            match (&*self.samples, found.samples) {
                (Samples::Eight(_), Samples::Eight(from)) => {
                    warped(from, plane, &block, bit_depth, pred)
                }
                (Samples::High(_), Samples::High(from)) => {
                    warped(from, plane, &block, bit_depth, pred)
                }
                _ => None,
            }
        } else {
            let size = &self.hdr.size;
            let (start_x, start_y, x_step, y_step) = motion_vector_scaling(
                (i64::from(size.frame_width), i64::from(size.frame_height)),
                (i64::from(slot.upscaled_width), i64::from(slot.frame_height)),
                (sub_x, sub_y),
                (x, y),
                mv,
            );
            let mut block = InterBlock {
                x: start_x,
                y: start_y,
                x_step,
                y_step,
                w,
                h,
                last_x,
                last_y,
                filter,
                compound,
            };
            let found = view.find(plane, sub_y, last, || Some(inter_area(&block)), window)?;
            block.x -= (found.x as i64) << SCALE_SUBPEL_BITS;
            block.y -= (found.y as i64) << SCALE_SUBPEL_BITS;
            (block.last_x, block.last_y) = (found.last_x, found.last_y);
            match (&*self.samples, found.samples) {
                (Samples::Eight(_), Samples::Eight(from)) => {
                    prediction(from, plane, &block, bit_depth, pred)
                }
                (Samples::High(_), Samples::High(from)) => {
                    prediction(from, plane, &block, bit_depth, pred)
                }
                _ => None,
            }
        };
        done.ok_or(READ_ERROR)
    }

    /// The overlapped motion compensation process (7.11.3.9) of the `w` by
    /// `h` prediction of `plane` of the block `b`: blends into it the
    /// predictions by the motion vectors of the inter blocks above it, then
    /// of those to its left.
    fn overlapped_motion_compensation(
        &mut self,
        b: &Block,
        plane: usize,
        (w, h): (usize, usize),
    ) -> Result<()> {
        let (sub_x, sub_y) = self.subsampling(plane);
        if b.avail_u && plane_residual_size(self.subsampling(plane), b.mi_size) >= BLOCK_8X8 {
            let w4 = usize::from(at(&NUM_4X4_BLOCKS_WIDE, b.mi_size));
            let limit = usize::from(at(&MI_WIDTH_LOG2, b.mi_size)).min(4);
            let (mut x4, mut count) = (b.mi_col, 0);
            while count < limit && x4 < self.mi_cols.min(b.mi_col + w4) {
                let cand = self.blocks.mi(b.mi_row - 1, x4 | 1);
                let step4 = usize::from(at(&NUM_4X4_BLOCKS_WIDE, usize::from(cand.mi_size)));
                let step4 = step4.clamp(2, 16);
                if cand.ref_frame[0] > INTRA_FRAME as i8 {
                    count += 1;
                    let pred_w = w.min((step4 * MI_SIZE) >> sub_x);
                    let pred_h = (h >> 1).min(32 >> sub_y);
                    let region = ((x4, b.mi_row), (pred_w, pred_h));
                    self.predict_overlap(plane, cand, region, obmc_mask(pred_h), false)?;
                }
                x4 += step4;
            }
        }
        if b.avail_l {
            let h4 = usize::from(at(&NUM_4X4_BLOCKS_HIGH, b.mi_size));
            let limit = usize::from(at(&MI_HEIGHT_LOG2, b.mi_size)).min(4);
            let (mut y4, mut count) = (b.mi_row, 0);
            while count < limit && y4 < self.mi_rows.min(b.mi_row + h4) {
                let cand = self.blocks.mi(y4 | 1, b.mi_col - 1);
                let step4 = usize::from(at(&NUM_4X4_BLOCKS_HIGH, usize::from(cand.mi_size)));
                let step4 = step4.clamp(2, 16);
                if cand.ref_frame[0] > INTRA_FRAME as i8 {
                    count += 1;
                    let pred_w = (w >> 1).min(32 >> sub_x);
                    let pred_h = h.min((step4 * MI_SIZE) >> sub_y);
                    let region = ((b.mi_col, y4), (pred_w, pred_h));
                    self.predict_overlap(plane, cand, region, obmc_mask(pred_w), true)?;
                }
                y4 += step4;
            }
        }
        Ok(())
    }

    /// `predict_overlap( )` (7.11.3.9): the `w` by `h` prediction of
    /// `plane` at the 4x4 position `(x4, y4)` by the first motion vector of
    /// the block `cand`, blended into the frame (7.11.3.10) from above or
    /// `from_left`.
    fn predict_overlap(
        &mut self,
        plane: usize,
        cand: &ModeInfo,
        ((x4, y4), (w, h)): ((usize, usize), (usize, usize)),
        mask: &[u8],
        from_left: bool,
    ) -> Result<()> {
        let (sub_x, sub_y) = self.subsampling(plane);
        let (x, y) = ((x4 * 4) >> sub_x, (y4 * 4) >> sub_y);
        let filter = cand.interp_filter.map(interp_filter);
        let mut preds = core::mem::take(&mut self.scratch.preds);
        let pred = &mut preds[0];
        let region = ((x, y), (w, h));
        let (ref_frame, mv) = (cand.ref_frame[0], cand.mv_at(0));
        self.reference_prediction(plane, ref_frame, mv, region, filter, false, None, pred)?;
        #[cfg(test)]
        crate::tile::tests::coverage::obmc(plane, from_left);
        let bit_depth = self.bit_depth()?;
        let done = match &mut *self.samples {
            Samples::Eight(planes) => {
                overlap_into(planes, plane, region, pred, mask, from_left, bit_depth)
            }
            Samples::High(planes) => {
                overlap_into(planes, plane, region, pred, mask, from_left, bit_depth)
            }
        };
        self.scratch.preds = preds;
        done.ok_or(WRITE_ERROR)
    }

    /// `Mask` for `plane` of the block `b`: the geometric mask (7.11.3.11) and
    /// the difference weight mask (7.11.3.12) at the luma plane, which the
    /// chroma planes read, and the intra mode variant mask (7.11.3.13) of
    /// each plane.
    fn prepare_mask(
        &mut self,
        b: &Block,
        plane: usize,
        (w, h): (usize, usize),
        preds: &[Vec<i32>; 2],
        bit_depth: BitDepth,
    ) -> Result<()> {
        let done = match b.compound_type {
            COMPOUND_WEDGE if plane == 0 => {
                self.scratch.mask_stride = block_width(b.mi_size);
                wedge_mask(
                    block_width(b.mi_size),
                    block_height(b.mi_size),
                    b.wedge_index,
                    b.wedge_sign,
                    &mut self.scratch.mask,
                )
            }
            COMPOUND_INTRA => {
                self.scratch.mask_stride = w;
                inter_intra_mask(
                    inter_intra_mode(b.interintra_mode),
                    w,
                    h,
                    &mut self.scratch.mask,
                )
            }
            COMPOUND_DIFFWTD if plane == 0 => {
                self.scratch.mask_stride = w;
                difference_weight_mask(
                    [&preds[0], &preds[1]],
                    w,
                    h,
                    w,
                    b.mask_type == 1,
                    bit_depth,
                    &mut self.scratch.mask,
                )
            }
            _ => Some(()),
        };
        done.ok_or(MASK_ERROR)
    }
}

/// The samples from `first` to `last` of a prediction, which repeats those at
/// 0 and `end` past them.
fn clamped(first: i64, last: i64, end: usize) -> (usize, usize) {
    let clamp = |v: i64| v.clamp(0, end as i64) as usize;
    (clamp(first), clamp(last))
}

/// The samples of the reference the block inter prediction process
/// (7.11.3.4) of `block` reads.
fn inter_area(block: &InterBlock) -> Area {
    let whole = |v: i64| v >> SCALE_SUBPEL_BITS;
    let last_col = block.x + block.x_step * (block.w as i64 - 1);
    let last_row = (block.y & ((1 << SCALE_SUBPEL_BITS) - 1)) + block.y_step * (block.h as i64 - 1);
    let (x0, x1) = clamped(whole(block.x) - 3, whole(last_col) + 4, block.last_x);
    let (y0, y1) = clamped(
        whole(block.y) - 3,
        whole(block.y) + whole(last_row) + 4,
        block.last_y,
    );
    Area { x0, x1, y0, y1 }
}

/// The samples of the reference the block warp process (7.11.3.5) of
/// `block` reads. The position of an 8x8 section is linear in its place in
/// the block, so its extremes are at the corners.
fn warp_area(block: &WarpBlock) -> Option<Area> {
    let p = &block.params;
    let (sub_x, sub_y) = (u32::from(block.sub_x), u32::from(block.sub_y));
    let ends = |start: usize, len: usize| [start + 4, start + ((len - 1) & !7) + 4];
    let center = |x: usize, y: usize| {
        let (x, y) = ((x as i64) << sub_x, (y as i64) << sub_y);
        let col = (p[2] * x + p[3] * y + p[0]) >> sub_x;
        let row = (p[4] * x + p[5] * y + p[1]) >> sub_y;
        (col >> WARPEDMODEL_PREC_BITS, row >> WARPEDMODEL_PREC_BITS)
    };
    let corners = ends(block.y, block.h)
        .into_iter()
        .flat_map(|y| ends(block.x, block.w).map(|x| center(x, y)));
    let (min_x, max_x, min_y, max_y) = corners.fold(None, |found, (x, y)| {
        let (x0, x1, y0, y1) = found.unwrap_or((x, x, y, y));
        Some((x0.min(x), x1.max(x), y0.min(y), y1.max(y)))
    })?;
    let (x0, x1) = clamped(min_x - 7, max_x + 7, block.last_x);
    let (y0, y1) = clamped(min_y - 7, max_y + 7, block.last_y);
    Some(Area { x0, x1, y0, y1 })
}

/// Sets `pred` to the block inter prediction (7.11.3.4) of `block` from
/// `plane` of `from`.
fn prediction<P: Pixel>(
    from: &Planes<P>,
    plane: usize,
    block: &InterBlock,
    bit_depth: BitDepth,
    pred: &mut [i32],
) -> Option<()> {
    let (w, h) = from.size(plane)?;
    block_inter_prediction(&from.plane(plane, w, h)?, block, bit_depth, pred)
}

/// The part of a `w` by `h` block at `(x, y)` inside `plane` of `planes`.
fn visible<P: Pixel>(
    planes: &Planes<P>,
    plane: usize,
    (x, y): (usize, usize),
    (w, h): (usize, usize),
) -> Option<(usize, usize)> {
    let (width, height) = planes.size(plane)?;
    Some((w.min(width.checked_sub(x)?), h.min(height.checked_sub(y)?)))
}

/// Writes `Clip1( pred )` of a prediction that is neither compound nor
/// inter-intra into `plane` of `planes` at `(x, y)`, up to the plane's
/// edges.
fn write_single<P: Pixel>(
    planes: &mut Planes<P>,
    plane: usize,
    (x, y): (usize, usize),
    (w, h): (usize, usize),
    pred: &[i32],
    bit_depth: BitDepth,
) -> Option<()> {
    let (vw, vh) = visible(planes, plane, (x, y), (w, h))?;
    write_prediction(
        &mut planes.plane_mut(plane)?,
        x,
        y,
        vw,
        vh,
        pred,
        w,
        bit_depth,
    )
}

/// Writes a compound prediction blended by `blend`, or with `blend` None an
/// inter-intra one blended by `mask`, into `plane` of `planes` at `(x, y)`,
/// up to the plane's edges.
#[allow(clippy::too_many_arguments)]
fn blend_into<P: Pixel>(
    planes: &mut Planes<P>,
    plane: usize,
    (x, y): (usize, usize),
    (w, h): (usize, usize),
    preds: &[Vec<i32>; 2],
    blend: Option<Blend<'_>>,
    mask: &Mask<'_>,
    bit_depth: BitDepth,
) -> Option<()> {
    let (vw, vh) = visible(planes, plane, (x, y), (w, h))?;
    let mut samples = planes.plane_mut(plane)?;
    match blend {
        Some(blend) => write_compound(
            &mut samples,
            x,
            y,
            vw,
            vh,
            [&preds[0], &preds[1]],
            w,
            blend,
            bit_depth,
        ),
        None => write_inter_intra(&mut samples, x, y, vw, vh, &preds[0], w, mask, bit_depth),
    }
}

/// Sets `pred` to the block warp (7.11.3.5) of `block` from `plane` of
/// `from`.
fn warped<P: Pixel>(
    from: &Planes<P>,
    plane: usize,
    block: &WarpBlock,
    bit_depth: BitDepth,
    pred: &mut [i32],
) -> Option<()> {
    let (w, h) = from.size(plane)?;
    block_warp(&from.plane(plane, w, h)?, block, bit_depth, pred)
}

/// Blends an overlapped prediction (7.11.3.10) into `plane` of `planes`,
/// up to the plane's edges.
fn overlap_into<P: Pixel>(
    planes: &mut Planes<P>,
    plane: usize,
    ((x, y), (w, h)): ((usize, usize), (usize, usize)),
    pred: &[i32],
    mask: &[u8],
    from_left: bool,
    bit_depth: BitDepth,
) -> Option<()> {
    let (vw, vh) = visible(planes, plane, (x, y), (w, h))?;
    let mut samples = planes.plane_mut(plane)?;
    overlap_blend(
        &mut samples,
        (x, y),
        (vw, vh),
        pred,
        w,
        mask,
        from_left,
        bit_depth,
    )
}
