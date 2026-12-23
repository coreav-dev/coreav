//! The processes between reconstruction and output: those of the decode
//! frame wrapup process (7.4), the loop filter (7.14), CDEF (7.15),
//! superres upscaling (7.16) and loop restoration (7.17), and the film
//! grain synthesis of the output process (7.18.3), around the kernels of
//! `coreav-kernels-av1`.

use coreav_kernels_av1::{
    BitDepth, CdefStrength, FilterSize, GrainFrame, Pass, Pixel, PlaneMut, RestorationBlock,
    Source, Strength, Upscale, cdef_direction, cdef_filter, film_grain, loop_filter_edge,
    self_guided_filter, superres_upscale, wiener_filter,
};

use crate::blocks::{FrameBlocks, TileBlocks};
use crate::error::{Error, Result};
use crate::frame::{FrameHeader, RestorationType};
use crate::recon::{Planes, Samples};
use crate::sequence::SequenceHeader;
use crate::tables::{
    CDEF_UV_DIR, GLOBAL_GLOBALMV, GLOBALMV, INTRA_FRAME, MAX_LOOP_FILTER, MI_SIZE, NEARESTMV,
    NUM_4X4_BLOCKS_HIGH, NUM_4X4_BLOCKS_WIDE, RESTORE_SGRPROJ, RESTORE_WIENER, SEG_LVL_ALT_LF_Y_V,
    SGR_PARAMS, SUBSAMPLED_SIZE, TX_HEIGHT, TX_WIDTH,
};
use crate::tile::at;

/// The film grain synthesis process (7.18.3) on `LrFrame`, which the
/// output process (7.18) gives out, when the frame's header applies film
/// grain. The frame is changed in place, so it is no longer the one a
/// later frame would reference.
pub(crate) fn add_film_grain(
    seq: &SequenceHeader,
    hdr: &FrameHeader,
    samples: &mut Samples,
) -> Result<()> {
    if !seq.film_grain_params_present || !hdr.film_grain.apply_grain {
        return Ok(());
    }
    let c = &seq.color;
    let bit_depth = BitDepth::from_bits(c.bit_depth).ok_or(Error::Invalid("BitDepth"))?;
    let frame = GrainFrame {
        w: hdr.size.upscaled_width as usize,
        h: hdr.size.frame_height as usize,
        sub_x: c.subsampling_x,
        sub_y: c.subsampling_y,
        mono_chrome: c.mono_chrome,
        // MC_IDENTITY.
        mc_identity: c.matrix_coefficients == 0,
    };
    let g = &hdr.film_grain;
    match samples {
        Samples::Eight(planes) => film_grain(
            g,
            &mut planes.planes_mut().ok_or(GRAIN_ERROR)?,
            frame,
            bit_depth,
        ),
        Samples::High(planes) => film_grain(
            g,
            &mut planes.planes_mut().ok_or(GRAIN_ERROR)?,
            frame,
            bit_depth,
        ),
    }
    .ok_or(GRAIN_ERROR)
}

/// `Round2( x, n )` of a size.
fn round2(x: u32, n: usize) -> usize {
    ((x as usize) + ((1 << n) >> 1)) >> n
}

/// `unitRows` and `unitCols` of `plane`, whose subsampling is `sub`:
/// `count_units_in_frame` (5.11.57) of its `LoopRestorationSize`.
pub(crate) fn restoration_units(
    hdr: &FrameHeader,
    plane: usize,
    sub: (usize, usize),
) -> (usize, usize) {
    let unit_size = usize::from(at(&hdr.loop_restoration.sizes, plane)).max(1);
    let count = |frame_size: usize| ((frame_size + (unit_size >> 1)) / unit_size).max(1);
    (
        count(round2(hdr.size.frame_height, sub.1)),
        count(round2(hdr.size.upscaled_width, sub.0)),
    )
}

/// The loop filter process (7.14), when a loop filter level of the frame
/// is not 0, the CDEF process (7.15), the upscaling process (7.16) and the
/// loop restoration process (7.17), on the reconstructed samples of a frame
/// whose blocks `blocks` holds: `LrFrame`.
pub(crate) fn postfilter(
    seq: &SequenceHeader,
    hdr: &FrameHeader,
    blocks: &FrameBlocks,
    samples: Samples,
) -> Result<Samples> {
    let c = &seq.color;
    let f = Frame {
        hdr,
        blocks,
        bit_depth: BitDepth::from_bits(c.bit_depth).ok_or(Error::Invalid("BitDepth"))?,
        sub_x: usize::from(c.subsampling_x),
        sub_y: usize::from(c.subsampling_y),
        num_planes: c.num_planes(),
    };
    Ok(match samples {
        Samples::Eight(planes) => Samples::Eight(f.filter(planes)?),
        Samples::High(planes) => Samples::High(f.filter(planes)?),
    })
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

const GRAIN_ERROR: Error = Error::Invalid("film grain synthesis reads samples outside the frame");

const FILTER_ERROR: Error = Error::Invalid("an in-loop filter reads samples outside the frame");

/// The luma rows of a loop restoration stripe, and how far each lies above
/// a multiple of them (7.17.1).
const STRIPE_HEIGHT: usize = 64;
const STRIPE_OFFSET: usize = 8;

impl Frame<'_> {
    fn filter<P: Pixel>(&self, mut curr: Planes<P>) -> Result<Planes<P>> {
        let level = self.hdr.loop_filter.level;
        if level[0] != 0 || level[1] != 0 {
            for plane in 0..self.num_planes {
                if plane == 0 || at(&level, 1 + plane) != 0 {
                    let mut view = curr.plane_mut(plane).ok_or(FILTER_ERROR)?;
                    for pass in [Pass::Vertical, Pass::Horizontal] {
                        self.loop_filter_plane(&mut view, plane, pass)?;
                    }
                }
            }
        }
        let mut cdef = self.cdef(&curr)?;
        if self.hdr.size.use_superres {
            curr = self.upscale(&curr)?;
            cdef = cdef.map(|c| self.upscale(&c)).transpose()?;
        }
        let uses_lr = self
            .hdr
            .loop_restoration
            .types
            .iter()
            .any(|&t| t != RestorationType::None);
        if !uses_lr {
            return Ok(cdef.unwrap_or(curr));
        }
        let cdef_frame = cdef.as_ref().unwrap_or(&curr);
        let mut lr = cdef_frame.try_clone()?;
        for plane in 0..self.num_planes {
            if at(&self.hdr.loop_restoration.types, plane) != RestorationType::None {
                self.restore_plane(&curr, cdef_frame, &mut lr, plane)?;
            }
        }
        Ok(lr)
    }

    /// The upscaling process (7.16): the frame `UpscaledWidth` wide.
    fn upscale<P: Pixel>(&self, frame: &Planes<P>) -> Result<Planes<P>> {
        let size = &self.hdr.size;
        let aligned = (size.upscaled_width as usize).next_multiple_of(64);
        let rows = frame.sizes().map(|s| s.1);
        let mut sizes = [(aligned, at(&rows, 0)), (0, 0), (0, 0)];
        for plane in 1..self.num_planes {
            if let Some(s) = sizes.get_mut(plane) {
                *s = (aligned >> self.sub_x, at(&rows, plane));
            }
        }
        let mut out = Planes::new(sizes)?;
        let (_, mi_cols) = self.blocks.mi_dims();
        for plane in 0..self.num_planes {
            let (sub_x, sub_y) = self.subsampling(plane);
            let up = Upscale {
                downscaled_w: round2(size.frame_width, sub_x),
                upscaled_w: round2(size.upscaled_width, sub_x),
                h: round2(size.frame_height, sub_y),
                src_w: (mi_cols >> sub_x) * MI_SIZE,
            };
            let src = frame.plane(plane, up.src_w, up.h).ok_or(FILTER_ERROR)?;
            let mut dst = out.plane_mut(plane).ok_or(FILTER_ERROR)?;
            superres_upscale(src, &mut dst, up, self.bit_depth).ok_or(FILTER_ERROR)?;
        }
        Ok(out)
    }

    /// The loop restoration process (7.17) of `plane`, from `curr`
    /// (`UpscaledCurrFrame`) and `cdef` (`UpscaledCdefFrame`) to `lr`
    /// (`LrFrame`): the loop restore block process (7.17.1) of every 4x4
    /// block, run at once on the blocks of a stripe (`StripeNum`) that share
    /// a unit.
    fn restore_plane<P: Pixel>(
        &self,
        curr: &Planes<P>,
        cdef: &Planes<P>,
        lr: &mut Planes<P>,
        plane: usize,
    ) -> Result<()> {
        let size = &self.hdr.size;
        let (sub_x, sub_y) = self.subsampling(plane);
        let unit_size = usize::from(at(&self.hdr.loop_restoration.sizes, plane)).max(1);
        let (unit_rows, unit_cols) = restoration_units(self.hdr, plane, (sub_x, sub_y));
        let units = self.blocks.lr_units(plane, unit_rows, unit_cols)?;
        let plane_end_x = round2(size.upscaled_width, sub_x).saturating_sub(1);
        let plane_end_y = round2(size.frame_height, sub_y).saturating_sub(1);
        let (w, h) = (plane_end_x + 1, plane_end_y + 1);
        let curr_view = curr.plane(plane, w, h).ok_or(FILTER_ERROR)?;
        let cdef_view = cdef.plane(plane, w, h).ok_or(FILTER_ERROR)?;
        let mut dst = lr.plane_mut(plane).ok_or(FILTER_ERROR)?;
        let stripes = (size.frame_height as usize + STRIPE_OFFSET).div_ceil(STRIPE_HEIGHT);
        for stripe_num in 0..stripes {
            let stripe_start_y =
                (stripe_num as isize * STRIPE_HEIGHT as isize - STRIPE_OFFSET as isize) >> sub_y;
            let stripe_end_y = stripe_start_y + (STRIPE_HEIGHT >> sub_y) as isize - 1;
            let y = stripe_start_y.max(0) as usize;
            if y > plane_end_y {
                break;
            }
            let source = Source {
                curr: curr_view,
                cdef: cdef_view,
                plane_end_x,
                plane_end_y,
                stripe_start_y,
                stripe_end_y,
            };
            let unit_row = (unit_rows - 1).min(((stripe_num * STRIPE_HEIGHT) >> sub_y) / unit_size);
            let h = plane_end_y.min(stripe_end_y as usize) + 1 - y;
            for unit_col in 0..unit_cols {
                let start = unit_col * unit_size;
                let end = if unit_col + 1 == unit_cols {
                    plane_end_x + 1
                } else {
                    (start + unit_size).min(plane_end_x + 1)
                };
                let unit = at(&units, unit_row * unit_cols + unit_col);
                let mut x = start;
                while x < end {
                    let block = RestorationBlock {
                        x,
                        y,
                        w: (end - x).min(64),
                        h,
                    };
                    let done = match usize::from(unit.lr_type) {
                        RESTORE_WIENER => wiener_filter(
                            &source,
                            &mut dst,
                            block,
                            unit.wiener.map(|p| p.map(i32::from)),
                            self.bit_depth,
                        ),
                        RESTORE_SGRPROJ => self_guided_filter(
                            &source,
                            &mut dst,
                            block,
                            SGR_PARAMS
                                .get(usize::from(unit.sgr_set))
                                .copied()
                                .unwrap_or_default(),
                            unit.sgr_xqd.map(i32::from),
                            self.bit_depth,
                        ),
                        _ => Some(()),
                    };
                    done.ok_or(FILTER_ERROR)?;
                    x += block.w;
                }
            }
        }
        Ok(())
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
        let blocks = self.blocks.tile_at(row, col).ok_or(FILTER_ERROR)?;
        let tx_sz = blocks.lf_tx_size(plane, row, col);
        let (at_edge, tx_side) = match pass {
            Pass::Vertical => (x_p, &TX_WIDTH),
            Pass::Horizontal => (y_p, &TX_HEIGHT),
        };
        let tx_side = |t: usize| usize::from(at(tx_side, t));
        let multiple = |v: usize, of: usize| of != 0 && v % of == 0;
        let is_tx_edge = multiple(at_edge, tx_side(tx_sz));
        if !is_tx_edge {
            return Ok(());
        }
        let mi = blocks.mi(row, col);
        let plane_size = SUBSAMPLED_SIZE
            .get(usize::from(mi.mi_size))
            .and_then(|s| s.get(sub_x))
            .and_then(|s| s.get(sub_y))
            .map_or(usize::MAX, |&s| usize::from(s));
        let is_intra = mi.ref_frame[0] <= INTRA_FRAME as i8;
        let block_side = match pass {
            Pass::Vertical => &NUM_4X4_BLOCKS_WIDE,
            Pass::Horizontal => &NUM_4X4_BLOCKS_HIGH,
        };
        let is_block_edge = multiple(at_edge, usize::from(at(block_side, plane_size)) * 4);
        if !is_block_edge && mi.skip && !is_intra {
            return Ok(());
        }
        let prev = self
            .blocks
            .tile_at(prev_row, prev_col)
            .ok_or(FILTER_ERROR)?;
        let prev_tx_sz = prev.lf_tx_size(plane, prev_row, prev_col);
        let base_size = tx_side(prev_tx_sz).min(tx_side(tx_sz));
        let filter_size = match base_size.min(if plane == 0 { 16 } else { 8 }) {
            16 => FilterSize::Sixteen,
            8 => FilterSize::Eight,
            _ => FilterSize::Four,
        };
        let mut strength = self.strength(blocks, (row, col), plane, pass);
        if strength.0 == 0 {
            strength = self.strength(prev, (prev_row, prev_col), plane, pass);
        }
        let (lvl, strength) = strength;
        if lvl > 0 {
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
    /// `blimit` and `thresh`, at a position `blocks` holds.
    fn strength(
        &self,
        blocks: &TileBlocks,
        (row, col): (usize, usize),
        plane: usize,
        pass: Pass,
    ) -> (i32, Strength) {
        let mi = blocks.mi(row, col);
        let mode = usize::from(mi.y_mode);
        let mode_type =
            usize::from(mode >= NEARESTMV && mode != GLOBALMV && mode != GLOBAL_GLOBALMV);
        let i = match (plane, pass) {
            (0, Pass::Vertical) => 0,
            (0, Pass::Horizontal) => 1,
            _ => plane + 1,
        };
        let delta_lf = blocks.delta_lf(row, col);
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

    /// The CDEF process (7.15): `CdefFrame` from `curr` (`CurrFrame`), or
    /// `None` when it filters no block, which leaves `CdefFrame` equal to
    /// `CurrFrame`.
    fn cdef<P: Pixel>(&self, curr: &Planes<P>) -> Result<Option<Planes<P>>> {
        let (mi_rows, mi_cols) = self.blocks.mi_dims();
        let filtered = (0..mi_rows).step_by(16).any(|r| {
            (0..mi_cols)
                .step_by(16)
                .any(|c| self.blocks.cdef_idx(r, c) != -1)
        });
        if !filtered {
            return Ok(None);
        }
        let mut cdef = curr.try_clone()?;
        for r64 in (0..mi_rows).step_by(16) {
            for c64 in (0..mi_cols).step_by(16) {
                let blocks = self.blocks.tile_at(r64, c64).ok_or(FILTER_ERROR)?;
                let Ok(idx) = usize::try_from(blocks.cdef_idx(r64, c64)) else {
                    continue;
                };
                for r in (r64..mi_rows.min(r64 + 16)).step_by(2) {
                    for c in (c64..mi_cols.min(c64 + 16)).step_by(2) {
                        self.cdef_block(curr, &mut cdef, blocks, r, c, idx)?;
                    }
                }
            }
        }
        Ok(Some(cdef))
    }

    /// The CDEF block process (7.15.1) for the 8x8 block at `(r, c)`, whose
    /// copy to `CdefFrame` `dst` already holds.
    fn cdef_block<P: Pixel>(
        &self,
        curr: &Planes<P>,
        dst: &mut Planes<P>,
        blocks: &TileBlocks,
        r: usize,
        c: usize,
        idx: usize,
    ) -> Result<()> {
        let skip = [(r, c), (r + 1, c), (r, c + 1), (r + 1, c + 1)]
            .iter()
            .all(|&(row, col)| blocks.mi(row, col).skip);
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
