//! The processes of the decode frame wrapup process (7.4) between
//! reconstruction and output that this decoder applies, the loop filter
//! (7.14) and CDEF (7.15), around the kernels of `coreav-kernels-av1`.

use coreav_kernels_av1::{
    BitDepth, CdefStrength, FilterSize, Pass, Pixel, PlaneMut, Strength, cdef_direction,
    cdef_filter, loop_filter_edge,
};

use crate::error::{Error, Result};
use crate::frame::{FrameHeader, RestorationType};
use crate::recon::{Planes, Samples};
use crate::sequence::SequenceHeader;
use crate::tables::{
    CDEF_UV_DIR, GLOBAL_GLOBALMV, GLOBALMV, INTRA_FRAME, MAX_LOOP_FILTER, MI_SIZE, NEARESTMV,
    NUM_4X4_BLOCKS_HIGH, NUM_4X4_BLOCKS_WIDE, SEG_LVL_ALT_LF_Y_V, SUBSAMPLED_SIZE, TX_HEIGHT,
    TX_WIDTH,
};
use crate::tile::{FrameBlocks, at};

/// Whether this decoder applies every process the decoding process runs on
/// a frame's reconstructed samples before output (7.4, 7.18): the loop
/// filter and CDEF, which it applies, and no loop restoration, superres
/// upscaling or film grain, which it does not apply yet.
pub(crate) fn applies_every_process(hdr: &FrameHeader) -> bool {
    let lr_off = hdr
        .loop_restoration
        .types
        .iter()
        .all(|&t| t == RestorationType::None);
    lr_off && !hdr.size.use_superres && !hdr.film_grain.apply_grain
}

/// The loop filter process (7.14), when a loop filter level of the frame
/// is not 0, then the CDEF process (7.15), on the reconstructed samples of
/// a frame whose blocks `blocks` holds. `samples` become `CdefFrame`.
pub(crate) fn loop_filter_and_cdef(
    seq: &SequenceHeader,
    hdr: &FrameHeader,
    blocks: &FrameBlocks,
    samples: &mut Samples,
) -> Result<()> {
    let c = &seq.color;
    let f = Frame {
        hdr,
        blocks,
        bit_depth: BitDepth::from_bits(c.bit_depth).ok_or(Error::Invalid("BitDepth"))?,
        sub_x: usize::from(c.subsampling_x),
        sub_y: usize::from(c.subsampling_y),
        num_planes: c.num_planes(),
    };
    match samples {
        Samples::Eight(planes) => f.filter(planes),
        Samples::High(planes) => f.filter(planes),
    }
}

/// What the filters read of a frame.
struct Frame<'a> {
    hdr: &'a FrameHeader,
    blocks: &'a FrameBlocks,
    bit_depth: BitDepth,
    sub_x: usize,
    sub_y: usize,
    num_planes: usize,
}

const FILTER_ERROR: Error = Error::Invalid("an in-loop filter reads samples outside the frame");

impl Frame<'_> {
    fn filter<P: Pixel>(&self, planes: &mut Planes<P>) -> Result<()> {
        let level = self.hdr.loop_filter.level;
        if level[0] != 0 || level[1] != 0 {
            for plane in 0..self.num_planes {
                if plane == 0 || at(&level, 1 + plane) != 0 {
                    let mut view = planes.plane_mut(plane).ok_or(FILTER_ERROR)?;
                    for pass in [Pass::Vertical, Pass::Horizontal] {
                        self.loop_filter_plane(&mut view, plane, pass)?;
                    }
                }
            }
        }
        self.cdef(planes)
    }

    fn subsampling(&self, plane: usize) -> (usize, usize) {
        if plane > 0 {
            (self.sub_x, self.sub_y)
        } else {
            (0, 0)
        }
    }

    /// One pass of the loop filter over `plane` (7.14.1).
    fn loop_filter_plane<P: Pixel>(
        &self,
        view: &mut PlaneMut<'_, P>,
        plane: usize,
        pass: Pass,
    ) -> Result<()> {
        let (sub_x, sub_y) = self.subsampling(plane);
        let (mi_rows, mi_cols) = self.blocks.mi_dims();
        for row in (0..mi_rows).step_by(1 << sub_y) {
            for col in (0..mi_cols).step_by(1 << sub_x) {
                self.edge(view, plane, pass, row, col)?;
            }
        }
        Ok(())
    }

    /// The edge loop filter process (7.14.2).
    fn edge<P: Pixel>(
        &self,
        view: &mut PlaneMut<'_, P>,
        plane: usize,
        pass: Pass,
        row: usize,
        col: usize,
    ) -> Result<()> {
        let (sub_x, sub_y) = self.subsampling(plane);
        let (x, y) = (col * MI_SIZE, row * MI_SIZE);
        let (row, col) = (row | sub_y, col | sub_x);
        let size = &self.hdr.size;
        let on_screen = x < size.frame_width as usize
            && y < size.frame_height as usize
            && match pass {
                Pass::Vertical => x != 0,
                Pass::Horizontal => y != 0,
            };
        if !on_screen {
            return Ok(());
        }
        let (x_p, y_p) = (x >> sub_x, y >> sub_y);
        let (prev_row, prev_col) = match pass {
            Pass::Vertical => (Some(row), col.checked_sub(1 << sub_x)),
            Pass::Horizontal => (row.checked_sub(1 << sub_y), Some(col)),
        };
        let (prev_row, prev_col) = (prev_row.ok_or(FILTER_ERROR)?, prev_col.ok_or(FILTER_ERROR)?);
        let mi = self.blocks.mi(row, col);
        let tx_sz = self.blocks.lf_tx_size(plane, row >> sub_y, col >> sub_x);
        let prev_tx_sz = self
            .blocks
            .lf_tx_size(plane, prev_row >> sub_y, prev_col >> sub_x);
        let plane_size = SUBSAMPLED_SIZE
            .get(usize::from(mi.mi_size))
            .and_then(|s| s.get(sub_x))
            .and_then(|s| s.get(sub_y))
            .map_or(usize::MAX, |&s| usize::from(s));
        let is_intra = mi.ref_frame[0] <= INTRA_FRAME as i8;
        let multiple = |v: usize, of: usize| of != 0 && v % of == 0;
        let tx_w = |t: usize| usize::from(at(&TX_WIDTH, t));
        let tx_h = |t: usize| usize::from(at(&TX_HEIGHT, t));
        let (is_block_edge, is_tx_edge, base_size) = match pass {
            Pass::Vertical => (
                multiple(x_p, usize::from(at(&NUM_4X4_BLOCKS_WIDE, plane_size)) * 4),
                multiple(x_p, tx_w(tx_sz)),
                tx_w(prev_tx_sz).min(tx_w(tx_sz)),
            ),
            Pass::Horizontal => (
                multiple(y_p, usize::from(at(&NUM_4X4_BLOCKS_HIGH, plane_size)) * 4),
                multiple(y_p, tx_h(tx_sz)),
                tx_h(prev_tx_sz).min(tx_h(tx_sz)),
            ),
        };
        let apply_filter = is_tx_edge && (is_block_edge || !mi.skip || is_intra);
        let filter_size = match base_size.min(if plane == 0 { 16 } else { 8 }) {
            16 => FilterSize::Sixteen,
            8 => FilterSize::Eight,
            _ => FilterSize::Four,
        };
        let mut strength = self.strength(row, col, plane, pass);
        if strength.0 == 0 {
            strength = self.strength(prev_row, prev_col, plane, pass);
        }
        let (lvl, strength) = strength;
        if apply_filter && lvl > 0 {
            loop_filter_edge(
                view,
                x_p,
                y_p,
                pass,
                filter_size,
                plane > 0,
                strength,
                self.bit_depth,
            )
            .ok_or(FILTER_ERROR)?;
        }
        Ok(())
    }

    /// The adaptive filter strength process (7.14.4): `lvl` with `limit`,
    /// `blimit` and `thresh`.
    fn strength(&self, row: usize, col: usize, plane: usize, pass: Pass) -> (i32, Strength) {
        let mi = self.blocks.mi(row, col);
        let mode = usize::from(mi.y_mode);
        let mode_type =
            usize::from(mode >= NEARESTMV && mode != GLOBALMV && mode != GLOBAL_GLOBALMV);
        let i = match (plane, pass) {
            (0, Pass::Vertical) => 0,
            (0, Pass::Horizontal) => 1,
            _ => plane + 1,
        };
        let delta_lf = self.blocks.delta_lf(row, col);
        let delta_lf = i32::from(at(&delta_lf, if self.hdr.delta_lf_multi { i } else { 0 }));
        let lvl = self.level(
            usize::from(mi.segment_id),
            mi.ref_frame[0],
            mode_type,
            delta_lf,
            i,
        );
        let sharpness = i32::from(self.hdr.loop_filter.sharpness);
        let shift = match sharpness {
            5.. => 2,
            1.. => 1,
            _ => 0,
        };
        let limit = if sharpness > 0 {
            (lvl >> shift).clamp(1, 9 - sharpness)
        } else {
            (lvl >> shift).max(1)
        };
        let strength = Strength {
            limit: limit as u8,
            blimit: (2 * (lvl + 2) + limit) as u8,
            thresh: (lvl >> 4) as u8,
        };
        (lvl, strength)
    }

    /// The adaptive filter strength selection process (7.14.5), with `i`
    /// derived from `plane` and `pass`.
    fn level(
        &self,
        segment: usize,
        ref_frame: i8,
        mode_type: usize,
        delta_lf: i32,
        i: usize,
    ) -> i32 {
        let max = MAX_LOOP_FILTER as i32;
        let lf = &self.hdr.loop_filter;
        let mut lvl_seg = (delta_lf + i32::from(at(&lf.level, i))).clamp(0, max);
        let seg = &self.hdr.segmentation;
        let feature = SEG_LVL_ALT_LF_Y_V + i;
        let active = seg.enabled
            && seg
                .feature_enabled
                .get(segment)
                .and_then(|f| f.get(feature))
                .copied()
                .unwrap_or(false);
        if active {
            let data = seg
                .feature_data
                .get(segment)
                .and_then(|f| f.get(feature))
                .copied()
                .unwrap_or(0);
            lvl_seg = (i32::from(data) + lvl_seg).clamp(0, max);
        }
        if lf.delta_enabled {
            let n_shift = lvl_seg >> 5;
            let ref_delta = |r: usize| i32::from(at(&lf.ref_deltas, r)) * (1 << n_shift);
            if ref_frame == INTRA_FRAME as i8 {
                lvl_seg += ref_delta(INTRA_FRAME);
            } else {
                lvl_seg += ref_delta(usize::try_from(ref_frame).unwrap_or(0))
                    + i32::from(at(&lf.mode_deltas, mode_type)) * (1 << n_shift);
            }
            lvl_seg = lvl_seg.clamp(0, max);
        }
        lvl_seg
    }

    /// The CDEF process (7.15): `CdefFrame` from `CurrFrame`, written over
    /// it.
    fn cdef<P: Pixel>(&self, planes: &mut Planes<P>) -> Result<()> {
        let (mi_rows, mi_cols) = self.blocks.mi_dims();
        let filtered = (0..mi_rows).step_by(16).any(|r| {
            (0..mi_cols)
                .step_by(16)
                .any(|c| self.blocks.cdef_idx(r, c) != -1)
        });
        if !filtered {
            return Ok(());
        }
        let curr = planes.try_clone()?;
        for r in (0..mi_rows).step_by(2) {
            for c in (0..mi_cols).step_by(2) {
                let idx = self.blocks.cdef_idx(r, c);
                if idx != -1 {
                    self.cdef_block(&curr, planes, r, c, usize::try_from(idx).unwrap_or(0))?;
                }
            }
        }
        Ok(())
    }

    /// The CDEF block process (7.15.1) for the 8x8 block at `(r, c)`, whose
    /// copy to `CdefFrame` `dst` already holds.
    fn cdef_block<P: Pixel>(
        &self,
        curr: &Planes<P>,
        dst: &mut Planes<P>,
        r: usize,
        c: usize,
        idx: usize,
    ) -> Result<()> {
        let skip = [(r, c), (r + 1, c), (r, c + 1), (r + 1, c + 1)]
            .iter()
            .all(|&(row, col)| self.blocks.mi(row, col).skip);
        if skip {
            return Ok(());
        }
        let (mi_rows, mi_cols) = self.blocks.mi_dims();
        let region = |plane: usize| {
            let (sub_x, sub_y) = self.subsampling(plane);
            curr.plane(
                plane,
                (mi_cols * MI_SIZE) >> sub_x,
                (mi_rows * MI_SIZE) >> sub_y,
            )
            .ok_or(FILTER_ERROR)
        };
        let coeff_shift = self.bit_depth.bits() - 8;
        let (y_dir, var) = cdef_direction(region(0)?, c * MI_SIZE, r * MI_SIZE, self.bit_depth)
            .ok_or(FILTER_ERROR)?;
        let cdef = &self.hdr.cdef;
        let pri_str = i64::from(at(&cdef.y_pri_strength, idx)) << coeff_shift;
        let sec_str = i64::from(at(&cdef.y_sec_strength, idx)) << coeff_shift;
        let dir = if pri_str == 0 { 0 } else { y_dir };
        let var_str = if var >> 6 != 0 {
            i64::from(63 - (var >> 6).leading_zeros()).min(12)
        } else {
            0
        };
        let pri_str = if var != 0 {
            (pri_str * (4 + var_str) + 8) >> 4
        } else {
            0
        };
        let damping = i64::from(cdef.damping) + i64::from(coeff_shift);
        self.cdef_filter(
            region(0)?,
            dst,
            0,
            r,
            c,
            CdefStrength {
                pri: pri_str,
                sec: sec_str,
                damping,
                dir,
            },
        )?;
        if self.num_planes == 1 {
            return Ok(());
        }
        let pri_str = i64::from(at(&cdef.uv_pri_strength, idx)) << coeff_shift;
        let sec_str = i64::from(at(&cdef.uv_sec_strength, idx)) << coeff_shift;
        let dir = if pri_str == 0 {
            0
        } else {
            CDEF_UV_DIR
                .get(self.sub_x)
                .and_then(|d| d.get(self.sub_y))
                .and_then(|d| d.get(y_dir))
                .map_or(0, |&d| usize::from(d))
        };
        let strength = CdefStrength {
            pri: pri_str,
            sec: sec_str,
            damping: damping - 1,
            dir,
        };
        for plane in 1..3 {
            self.cdef_filter(region(plane)?, dst, plane, r, c, strength)?;
        }
        Ok(())
    }

    /// The CDEF filter process (7.15.3) for `plane` of the 8x8 block at
    /// `(r, c)`.
    fn cdef_filter<P: Pixel>(
        &self,
        src: coreav_kernels_av1::Plane<'_, P>,
        dst: &mut Planes<P>,
        plane: usize,
        r: usize,
        c: usize,
        strength: CdefStrength,
    ) -> Result<()> {
        let (sub_x, sub_y) = self.subsampling(plane);
        let mut view = dst.plane_mut(plane).ok_or(FILTER_ERROR)?;
        cdef_filter(
            src,
            &mut view,
            (c * MI_SIZE) >> sub_x,
            (r * MI_SIZE) >> sub_y,
            8 >> sub_x,
            8 >> sub_y,
            strength,
            self.bit_depth,
        )
        .ok_or(FILTER_ERROR)
    }
}
