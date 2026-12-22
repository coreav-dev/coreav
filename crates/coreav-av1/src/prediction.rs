//! The prediction of inter blocks: `compute_prediction( )` (5.11.33) and the
//! inter prediction process (7.11.3.1), with the motion vector scaling of
//! 7.11.3.3, around the block inter prediction kernel of
//! `coreav-kernels-av1`.

use coreav_kernels_av1::{
    BitDepth, InterBlock, InterpFilter, Pixel, block_inter_prediction, write_prediction,
};

use crate::error::{Error, Result};
use crate::parser::FrameSamples;
use crate::recon::{Planes, Samples, inter, motion_vector_scaling};
use crate::symbol::Symbols;
use crate::tables::{
    GLOBAL_GLOBALMV, GLOBALMV, INTRA_FRAME, MI_SIZE, NUM_4X4_BLOCKS_HIGH, NUM_4X4_BLOCKS_WIDE,
    SIMPLE, TRANSLATION,
};
use crate::tile::{Block, Tile, at, block_height, block_width};

/// The interpolation filter `InterpFilters` holds.
fn interp_filter(value: u8) -> InterpFilter {
    match value {
        0 => InterpFilter::EightTap,
        1 => InterpFilter::EightTapSmooth,
        2 => InterpFilter::EightTapSharp,
        _ => InterpFilter::Bilinear,
    }
}

impl<S: Symbols> Tile<'_, S> {
    /// `compute_prediction( )` (5.11.33): the inter prediction of each plane
    /// of an inter block, in pieces whose motion vectors are those of the
    /// luma blocks they cover where a chroma block covers several and none
    /// is intra.
    pub(crate) fn compute_prediction(&mut self, b: &Block) -> Result<()> {
        if !b.is_inter {
            return Ok(());
        }
        #[cfg(test)]
        if b.use_intrabc {
            crate::tile::tests::coverage::intrabc();
        }
        for plane in 0..if b.has_chroma { 3 } else { 1 } {
            let plane_sz = self.residual_size(b.mi_size, plane);
            let num4x4_w = usize::from(at(&NUM_4X4_BLOCKS_WIDE, plane_sz));
            let num4x4_h = usize::from(at(&NUM_4X4_BLOCKS_HIGH, plane_sz));
            let (sub_x, sub_y) = self.subsampling(plane);
            let base_x = (b.mi_col >> sub_x) * MI_SIZE;
            let base_y = (b.mi_row >> sub_y) * MI_SIZE;
            let mut cand_row = (b.mi_row >> sub_y) << sub_y;
            let mut cand_col = (b.mi_col >> sub_x) << sub_x;
            if b.ref_frame[1] == INTRA_FRAME as i8 {
                self.blocks.unpredicted = true;
            }
            let mut pred_w = block_width(b.mi_size) >> sub_x;
            let mut pred_h = block_height(b.mi_size) >> sub_y;
            let some_use_intra = (0..num4x4_h << sub_y).any(|r| {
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

    /// `predict_inter( plane, x, y, w, h, candRow, candCol )` (7.11.3.1) of
    /// a prediction from one reference without warp, OBMC or mask. A block
    /// that needs one of those, or whose reference's samples are not
    /// final, sets `unpredicted` instead.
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
        let ref_frame = mi.ref_frame[0];
        let global = (b.y_mode == GLOBALMV || b.y_mode == GLOBAL_GLOBALMV)
            && usize::try_from(ref_frame)
                .is_ok_and(|r| usize::from(at(&self.hdr.gm_type, r)) > TRANSLATION)
            && w >= 8
            && h >= 8
            && !self.hdr.force_integer_mv
            && !self.is_scaled(ref_frame);
        if is_compound || b.motion_mode != SIMPLE || b.interintra || global {
            self.blocks.unpredicted = true;
            return Ok(());
        }
        let mv = mi.mv_at(0);
        let (sub_x, sub_y) = self.subsampling(plane);
        let size = &self.hdr.size;
        let frame = (i64::from(size.frame_width), i64::from(size.frame_height));
        let filter = mi.interp_filter.map(interp_filter);
        let bit_depth = self.bit_depth()?;
        if b.use_intrabc {
            let (start_x, start_y, x_step, y_step) = motion_vector_scaling(
                frame,
                (i64::from(size.upscaled_width), i64::from(size.frame_height)),
                (sub_x, sub_y),
                (x, y),
                mv,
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
            };
            let done = match &mut *self.samples {
                Samples::Eight(planes) => inter(planes, plane, x, y, &block, bit_depth),
                Samples::High(planes) => inter(planes, plane, x, y, &block, bit_depth),
            };
            return done.ok_or(Error::Invalid(
                "an intra block copy reads or writes samples outside the frame",
            ));
        }
        let reference = self.refs.get(ref_frame).ok_or(Error::Invalid(
            "an inter block's reference frame is not a reference",
        ))?;
        if reference.stored.state != FrameSamples::Final {
            self.blocks.unpredicted = true;
            return Ok(());
        }
        #[cfg(test)]
        crate::tile::tests::coverage::inter_prediction(mi.interp_filter, self.is_scaled(ref_frame));
        let slot = &reference.slot;
        let (start_x, start_y, x_step, y_step) = motion_vector_scaling(
            frame,
            (i64::from(slot.upscaled_width), i64::from(slot.frame_height)),
            (sub_x, sub_y),
            (x, y),
            mv,
        );
        let block = InterBlock {
            x: start_x,
            y: start_y,
            x_step,
            y_step,
            w,
            h,
            last_x: ((slot.upscaled_width as usize + sub_x) >> sub_x).saturating_sub(1),
            last_y: ((slot.frame_height as usize + sub_y) >> sub_y).saturating_sub(1),
            filter,
        };
        let done = match (&mut *self.samples, &*reference.stored.samples) {
            (Samples::Eight(planes), Samples::Eight(from)) => {
                predict_from(planes, from, plane, (x, y), &block, bit_depth)
            }
            (Samples::High(planes), Samples::High(from)) => {
                predict_from(planes, from, plane, (x, y), &block, bit_depth)
            }
            _ => None,
        };
        done.ok_or(Error::Invalid(
            "an inter prediction reads or writes samples outside its frames",
        ))
    }
}

/// Predicts the block `block` describes from `plane` of `from` into the
/// same plane of `planes` at `(x, y)`, up to the plane's edges.
fn predict_from<P: Pixel>(
    planes: &mut Planes<P>,
    from: &Planes<P>,
    plane: usize,
    (x, y): (usize, usize),
    block: &InterBlock,
    bit_depth: BitDepth,
) -> Option<()> {
    let mut pred = vec![0; block.w * block.h];
    let (w, h) = from.size(plane)?;
    block_inter_prediction(&from.plane(plane, w, h)?, block, bit_depth, &mut pred)?;
    let (width, height) = planes.size(plane)?;
    let w = block.w.min(width.checked_sub(x)?);
    let h = block.h.min(height.checked_sub(y)?);
    write_prediction(
        &mut planes.plane_mut(plane)?,
        x,
        y,
        w,
        h,
        &pred,
        block.w,
        bit_depth,
    )
}
