//! The processes between reconstruction and output: those of the decode
//! frame wrapup process (7.4), the loop filter (7.14), CDEF (7.15),
//! superres upscaling (7.16) and loop restoration (7.17), and the film
//! grain synthesis of the output process (7.18.3), around the kernels of
//! `coreav-kernels-av1`.

use std::ops::Range;

use coreav_kernels_av1::{
    BitDepth, CdefStrength, FilterSize, GrainFrame, Pass, Pixel, Plane, PlaneMut, RestorationBlock,
    Source, Strength, Upscale, cdef_direction, cdef_filter, film_grain, film_grain_bytes,
    loop_filter_edge, self_guided_filter, superres_upscale, wiener_filter,
};

use crate::blocks::{FrameBlocks, LrUnit, TileBlocks};
use crate::error::{Error, LimitKind, Result};
use crate::frame::{FrameHeader, RestorationType};
use crate::recon::{Planes, Samples, SharedFrame};
use crate::sequence::SequenceHeader;
use crate::tables::{
    CDEF_UV_DIR, GLOBAL_GLOBALMV, GLOBALMV, INTRA_FRAME, MAX_LOOP_FILTER, MI_SIZE, NEARESTMV,
    NUM_4X4_BLOCKS_HIGH, NUM_4X4_BLOCKS_WIDE, RESTORE_SGRPROJ, RESTORE_WIENER, SEG_LVL_ALT_LF_Y_V,
    SGR_PARAMS, SUBSAMPLED_SIZE, TX_HEIGHT, TX_SIZES_ALL, TX_WIDTH,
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
    let bit_depth = BitDepth::from_bits(seq.color.bit_depth).ok_or(Error::Invalid("BitDepth"))?;
    let frame = grain_frame(seq, hdr);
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

fn grain_frame(seq: &SequenceHeader, hdr: &FrameHeader) -> GrainFrame {
    let c = &seq.color;
    GrainFrame {
        w: hdr.size.upscaled_width as usize,
        h: hdr.size.frame_height as usize,
        sub_x: c.subsampling_x,
        sub_y: c.subsampling_y,
        mono_chrome: c.mono_chrome,
        // MC_IDENTITY.
        mc_identity: c.matrix_coefficients == 0,
    }
}

/// The bytes of the copy of a frame with film grain, and of what adding the
/// grain allocates.
pub(crate) fn grain_bytes(seq: &SequenceHeader, hdr: &FrameHeader) -> u64 {
    Samples::bytes_for(seq, hdr).saturating_add(film_grain_bytes(grain_frame(seq, hdr)) as u64)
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
    let f = Frame::new(seq, hdr, blocks)?;
    Ok(match samples {
        Samples::Eight(planes) => Samples::Eight(f.filter(planes)?),
        Samples::High(planes) => Samples::High(f.filter(planes)?),
    })
}

/// What the filters read of a frame.
#[derive(Clone, Copy)]
struct Frame<'a> {
    hdr: &'a FrameHeader,
    blocks: &'a FrameBlocks,
    bit_depth: BitDepth,
    sub_x: usize,
    sub_y: usize,
    num_planes: usize,
    buffers: BufferRows,
}

/// The sides of `of` in 4x4 blocks.
#[expect(clippy::indexing_slicing, reason = "evaluated when compiling")]
const fn in_blocks(of: &[u8; TX_SIZES_ALL]) -> [u8; 32] {
    let mut sides = [1; 32];
    let mut i = 0;
    while i < TX_SIZES_ALL {
        sides[i] = of[i] / MI_SIZE as u8;
        i += 1;
    }
    sides
}

const TX_WIDTH_IN_BLOCKS: [u8; 32] = in_blocks(&TX_WIDTH);
const TX_HEIGHT_IN_BLOCKS: [u8; 32] = in_blocks(&TX_HEIGHT);

/// The strengths a plane and pass have used so far, by `segment_id`,
/// `RefFrame[ 0 ]` and mode type, all they depend on without `DeltaLFs`.
struct Strengths([Option<(i32, Strength)>; 8 * 8 * 2]);

/// `modeType` (7.14.4).
fn mode_type(y_mode: u8) -> usize {
    let mode = usize::from(y_mode);
    usize::from(mode >= NEARESTMV && mode != GLOBALMV && mode != GLOBAL_GLOBALMV)
}

const GRAIN_ERROR: Error = Error::Invalid("film grain synthesis reads samples outside the frame");

const FILTER_ERROR: Error = Error::Invalid("an in-loop filter reads samples outside the frame");

/// The luma rows of a loop restoration stripe, and how far each lies above
/// a multiple of them (7.17.1).
const STRIPE_HEIGHT: usize = 64;
const STRIPE_OFFSET: usize = 8;

impl<'a> Frame<'a> {
    fn new(seq: &SequenceHeader, hdr: &'a FrameHeader, blocks: &'a FrameBlocks) -> Result<Self> {
        let c = &seq.color;
        Ok(Frame {
            hdr,
            blocks,
            bit_depth: BitDepth::from_bits(c.bit_depth).ok_or(Error::Invalid("BitDepth"))?,
            sub_x: usize::from(c.subsampling_x),
            sub_y: usize::from(c.subsampling_y),
            num_planes: c.num_planes(),
            buffers: BufferRows::new(seq, hdr),
        })
    }

    fn filter<P: Pixel>(&self, curr: Planes<P>) -> Result<Planes<P>> {
        #[cfg(test)]
        let at_once = self.whole(curr.clone())?;
        let mut curr = curr;
        let mut rows = FilterRows::new(*self, &curr)?;
        let (mi_rows, _) = self.blocks.mi_dims();
        for end in (0..mi_rows).step_by(16).skip(1) {
            rows.advance(&mut curr, end)?;
        }
        let filtered = rows.finish(curr)?;
        #[cfg(test)]
        assert!(filtered == at_once, "filtering by rows changes the frame");
        Ok(filtered)
    }

    fn subsampling(&self, plane: usize) -> (usize, usize) {
        if plane > 0 {
            (self.sub_x, self.sub_y)
        } else {
            (0, 0)
        }
    }

    /// Whether the loop filter process (7.14) runs.
    fn deblocks(&self) -> bool {
        let level = self.hdr.loop_filter.level;
        level[0] != 0 || level[1] != 0
    }

    /// The upscaling process (7.16) of the rows `rows` of `plane` of `frame`
    /// into the first rows of `dst`.
    fn upscale<P: Pixel>(
        &self,
        frame: &Planes<P>,
        plane: usize,
        rows: Range<usize>,
        dst: &mut PlaneMut<'_, P>,
    ) -> Result<()> {
        let size = &self.hdr.size;
        let (sub_x, _) = self.subsampling(plane);
        let (_, mi_cols) = self.blocks.mi_dims();
        let up = Upscale {
            downscaled_w: round2(size.frame_width, sub_x),
            upscaled_w: round2(size.upscaled_width, sub_x),
            h: rows.len(),
            src_w: (mi_cols >> sub_x) * MI_SIZE,
        };
        let src = frame.band(plane, rows, up.src_w).ok_or(FILTER_ERROR)?;
        superres_upscale(src, dst, up, self.bit_depth).ok_or(FILTER_ERROR)
    }

    /// The samples of the band that CDEF may read of `plane`: those inside
    /// the frame's 4x4 columns.
    fn cdef_source<'b, P: Pixel>(&self, band: &'b Band<P>, plane: usize) -> Result<Plane<'b, P>> {
        let (_, mi_cols) = self.blocks.mi_dims();
        let (sub_x, _) = self.subsampling(plane);
        band.view(plane, (mi_cols * MI_SIZE) >> sub_x)
            .ok_or(FILTER_ERROR)
    }

    /// One pass of the loop filter over the 4x4 rows `rows` of `plane`
    /// (7.14.1), in the part of the frame it filters (`onScreen`), whose row
    /// `first` is the first of `view`. It goes
    /// along the edges: a filter reads what the one before it on the same
    /// lines wrote, and no other lines.
    fn loop_filter_plane<P: Pixel>(
        &self,
        view: (&mut PlaneMut<'_, P>, usize),
        plane: usize,
        pass: Pass,
        rows: Range<usize>,
    ) -> Result<()> {
        let (sub_x, sub_y) = self.subsampling(plane);
        let (_, mi_cols) = self.blocks.mi_dims();
        let size = &self.hdr.size;
        let rows_on_screen = (size.frame_height as usize).div_ceil(MI_SIZE);
        let cols = mi_cols.min((size.frame_width as usize).div_ceil(MI_SIZE));
        let rows = rows.start..rows.end.min(rows_on_screen);
        let mut known = Strengths([None; 128]);
        let (view, first) = view;
        match pass {
            Pass::Vertical => {
                for col in (0..cols).step_by(1 << sub_x) {
                    let mut row = rows.start;
                    while row < rows.end {
                        let left = (rows.end - row).div_ceil(1 << sub_y);
                        row +=
                            self.edge((view, first), plane, pass, (row, col), left, &mut known)?
                                << sub_y;
                    }
                }
            }
            Pass::Horizontal => {
                for row in rows.step_by(1 << sub_y) {
                    let mut col = 0;
                    while col < cols {
                        let left = (cols - col).div_ceil(1 << sub_x);
                        col +=
                            self.edge((view, first), plane, pass, (row, col), left, &mut known)?
                                << sub_x;
                    }
                }
            }
        }
        Ok(())
    }

    /// The edge loop filter process (7.14.2) at a position and, up to
    /// `left` 4x4 blocks of the plane, at those after it along the edge that
    /// need no other decision: how many it was done for. A transform block
    /// holds one transform size and lies in one block, so the 4x4 blocks along
    /// each of its sides share the answer to whether the edge there is
    /// filtered.
    fn edge<P: Pixel>(
        &self,
        view: (&mut PlaneMut<'_, P>, usize),
        plane: usize,
        pass: Pass,
        (row, col): (usize, usize),
        left: usize,
        known: &mut Strengths,
    ) -> Result<usize> {
        let (sub_x, sub_y) = self.subsampling(plane);
        let (x4, y4) = (col >> sub_x, row >> sub_y);
        let (row, col) = (row | sub_y, col | sub_x);
        // Every transform and block side is a power of two.
        let past = |v: usize, side: usize| v & side.wrapping_sub(1);
        let tx_side = |sides: &[u8; 32], t: usize| usize::from(at(sides, t % 32));
        let (at_edge, tx_sides, block_sides) = match pass {
            Pass::Vertical => (x4, &TX_WIDTH_IN_BLOCKS, &NUM_4X4_BLOCKS_WIDE),
            Pass::Horizontal => (y4, &TX_HEIGHT_IN_BLOCKS, &NUM_4X4_BLOCKS_HIGH),
        };
        let (along, tx_lengths) = match pass {
            Pass::Vertical => (y4, &TX_HEIGHT_IN_BLOCKS),
            Pass::Horizontal => (x4, &TX_WIDTH_IN_BLOCKS),
        };
        let to_the_end = |t: usize| {
            let length = tx_side(tx_lengths, t);
            length - past(along, length)
        };
        let blocks = self.blocks.tile_of(row, col).ok_or(FILTER_ERROR)?;
        let tx_sz = blocks.lf_tx_size(plane, row, col);
        let same = to_the_end(tx_sz);
        let is_tx_edge = past(at_edge, tx_side(tx_sides, tx_sz)) == 0;
        if !is_tx_edge || at_edge == 0 {
            return Ok(same);
        }
        let mi = blocks.mi(row, col);
        let is_intra = mi.ref_frame[0] <= INTRA_FRAME as i8;
        if mi.skip && !is_intra {
            let plane_size = SUBSAMPLED_SIZE
                .get(usize::from(mi.mi_size))
                .and_then(|s| s.get(sub_x))
                .and_then(|s| s.get(sub_y))
                .map_or(usize::MAX, |&s| usize::from(s));
            let block_side = usize::from(at(block_sides, plane_size));
            if block_side == 0 || past(at_edge, block_side) != 0 {
                return Ok(same);
            }
        }
        let (prev_row, prev_col) = match pass {
            Pass::Vertical => (Some(row), col.checked_sub(1 << sub_x)),
            Pass::Horizontal => (row.checked_sub(1 << sub_y), Some(col)),
        };
        let (prev_row, prev_col) = (prev_row.ok_or(FILTER_ERROR)?, prev_col.ok_or(FILTER_ERROR)?);
        let prev = self
            .blocks
            .tile_of(prev_row, prev_col)
            .ok_or(FILTER_ERROR)?;
        let prev_tx_sz = prev.lf_tx_size(plane, prev_row, prev_col);
        let base_size = tx_side(tx_sides, prev_tx_sz).min(tx_side(tx_sides, tx_sz));
        let filter_size = match base_size.min(if plane == 0 { 4 } else { 2 }) {
            4 => FilterSize::Sixteen,
            2 => FilterSize::Eight,
            _ => FilterSize::Four,
        };
        let same = same.min(to_the_end(prev_tx_sz)).min(left);
        let mut strength = self.known_strength(blocks, (row, col), plane, pass, known);
        if strength.0 == 0 {
            strength = self.known_strength(prev, (prev_row, prev_col), plane, pass, known);
        }
        let (lvl, strength) = strength;
        if lvl > 0 {
            let (view, first) = view;
            loop_filter_edge(
                view,
                x4 * MI_SIZE,
                (y4 * MI_SIZE).checked_sub(first).ok_or(FILTER_ERROR)?,
                pass,
                same * MI_SIZE,
                filter_size,
                plane > 0,
                strength,
                self.bit_depth,
            )
            .ok_or(FILTER_ERROR)?;
        }
        Ok(same)
    }

    /// [`Frame::strength`], from `known` where it depends on nothing else.
    fn known_strength(
        &self,
        blocks: &TileBlocks,
        (row, col): (usize, usize),
        plane: usize,
        pass: Pass,
        known: &mut Strengths,
    ) -> (i32, Strength) {
        let find = || self.strength(blocks, (row, col), plane, pass);
        let mi = blocks.mi(row, col);
        let ref_frame = usize::try_from(mi.ref_frame[0]).ok();
        let slot = ref_frame
            .filter(|&r| r < 8 && !self.hdr.delta_lf_present)
            .and_then(|r| {
                let i = 16 * usize::from(mi.segment_id) + 2 * r + mode_type(mi.y_mode);
                known.0.get_mut(i)
            });
        match slot {
            Some(slot) => *slot.get_or_insert_with(find),
            None => find(),
        }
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
            mode_type(mi.y_mode),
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

    /// The index of the CDEF strengths `cdef_idx` names, or `None` when they
    /// change no sample: -1 stands for no filtering, and strengths of 0 give
    /// every sample back as it is.
    fn cdef_strengths(&self, cdef_idx: i8) -> Option<usize> {
        let idx = usize::try_from(cdef_idx).ok()?;
        let cdef = &self.hdr.cdef;
        let strengths = [
            &cdef.y_pri_strength,
            &cdef.y_sec_strength,
            &cdef.uv_pri_strength,
            &cdef.uv_sec_strength,
        ];
        strengths.iter().any(|&s| at(s, idx) != 0).then_some(idx)
    }

    /// The CDEF block process (7.15.1) for the 8x8 block at `(r, c)`, from
    /// `src`, rows of `CurrFrame`, to `dst`, which holds the same
    /// samples there.
    fn cdef_block<P: Pixel>(
        &self,
        src: &Band<P>,
        dst: &mut Planes<P>,
        blocks: &TileBlocks,
        r: usize,
        c: usize,
        idx: usize,
    ) -> Result<()> {
        let cdef = &self.hdr.cdef;
        let [y_pri, uv_pri] = [&cdef.y_pri_strength, &cdef.uv_pri_strength].map(|s| at(s, idx));
        let skip = [(r, c), (r + 1, c), (r, c + 1), (r + 1, c + 1)]
            .iter()
            .all(|&(row, col)| blocks.mi(row, col).skip);
        if skip {
            return Ok(());
        }
        let coeff_shift = self.bit_depth.bits() - 8;
        // Only the primary filters have a direction.
        let (y_dir, var) = if y_pri == 0 && uv_pri == 0 {
            (0, 0)
        } else {
            cdef_direction(
                self.cdef_source(src, 0)?,
                c * MI_SIZE,
                r * MI_SIZE - src.first_row(0),
                self.bit_depth,
            )
            .ok_or(FILTER_ERROR)?
        };
        let pri_str = i64::from(y_pri) << coeff_shift;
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
            src,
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
        let pri_str = i64::from(uv_pri) << coeff_shift;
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
            self.cdef_filter(src, dst, plane, r, c, strength)?;
        }
        Ok(())
    }

    /// The CDEF filter process (7.15.3) for `plane` of the 8x8 block at
    /// `(r, c)`.
    fn cdef_filter<P: Pixel>(
        &self,
        src: &Band<P>,
        dst: &mut Planes<P>,
        plane: usize,
        r: usize,
        c: usize,
        strength: CdefStrength,
    ) -> Result<()> {
        // The filter process then gives every sample back as it is.
        if strength.pri == 0 && strength.sec == 0 {
            return Ok(());
        }
        let (sub_x, sub_y) = self.subsampling(plane);
        let first = src.first_row(plane);
        let y = (r * MI_SIZE) >> sub_y;
        let rows = y..y + (8 >> sub_y);
        let mut view = dst.band_mut(plane, rows).ok_or(FILTER_ERROR)?;
        cdef_filter(
            self.cdef_source(src, plane)?,
            &mut view,
            (c * MI_SIZE) >> sub_x,
            y - first,
            0,
            8 >> sub_x,
            8 >> sub_y,
            strength,
            self.bit_depth,
        )
        .ok_or(FILTER_ERROR)
    }
}

/// Consecutive rows of each plane of a frame, copied from it.
struct Band<P> {
    data: [Vec<P>; 3],
    first: [usize; 3],
    stride: [usize; 3],
}

impl<P: Pixel> Band<P> {
    /// An empty band, with room for `rows` rows of each plane of `frame`, or
    /// `Error::Limit(LimitKind::Memory)` when they cannot be allocated.
    fn new(frame: &Planes<P>, rows: usize) -> Result<Band<P>> {
        let stride = frame.sizes().map(|s| s.0);
        let mut data: [Vec<P>; 3] = Default::default();
        for (plane, stride) in data.iter_mut().zip(stride) {
            plane
                .try_reserve_exact(stride.saturating_mul(rows))
                .map_err(|_| Error::Limit(LimitKind::Memory))?;
        }
        Ok(Band {
            data,
            first: [0; 3],
            stride,
        })
    }

    fn first_row(&self, plane: usize) -> usize {
        at(&self.first, plane)
    }

    /// The row after the last one.
    fn end(&self, plane: usize) -> usize {
        let samples = self.data.get(plane).map_or(0, Vec::len);
        self.first_row(plane) + samples / at(&self.stride, plane).max(1)
    }

    /// The first `width` samples of each row.
    fn view(&self, plane: usize, width: usize) -> Option<Plane<'_, P>> {
        let rows = self.end(plane) - self.first_row(plane);
        Plane::new(self.data.get(plane)?, *self.stride.get(plane)?, width, rows)
    }

    /// The rows `rows` of `plane`.
    fn rows(&self, plane: usize, rows: Range<usize>) -> Option<&[P]> {
        let stride = *self.stride.get(plane)?;
        let first = self.first_row(plane);
        let start = rows.start.checked_sub(first)? * stride;
        let end = rows.end.checked_sub(first)? * stride;
        self.data.get(plane)?.get(start..end)
    }

    /// Drops the rows of `plane` above row `first`, where the band starts
    /// from now on.
    fn start(&mut self, plane: usize, first: usize) {
        let dropped = first.saturating_sub(self.first_row(plane)) * at(&self.stride, plane);
        if let (Some(data), Some(row)) = (self.data.get_mut(plane), self.first.get_mut(plane)) {
            data.drain(..dropped.min(data.len()));
            *row = first;
        }
    }

    /// Drops every row of `plane`: the band starts at row 0.
    fn clear(&mut self, plane: usize) {
        if let (Some(data), Some(row)) = (self.data.get_mut(plane), self.first.get_mut(plane)) {
            data.clear();
            *row = 0;
        }
    }

    /// Appends the samples of whole rows to `plane`.
    fn push(&mut self, plane: usize, rows: Option<&[P]>) -> Result<()> {
        let rows = rows.ok_or(FILTER_ERROR)?;
        let data = self.data.get_mut(plane).ok_or(FILTER_ERROR)?;
        data.try_reserve(rows.len())
            .map_err(|_| Error::Limit(LimitKind::Memory))?;
        data.extend_from_slice(rows);
        Ok(())
    }

    /// Appends `rows` rows of zeros to `plane`, and gives them to write.
    fn push_zeros(&mut self, plane: usize, rows: usize) -> Result<PlaneMut<'_, P>> {
        let stride = at(&self.stride, plane);
        let data = self.data.get_mut(plane).ok_or(FILTER_ERROR)?;
        let (start, len) = (data.len(), rows * stride);
        data.try_reserve(len)
            .map_err(|_| Error::Limit(LimitKind::Memory))?;
        data.resize(start + len, P::default());
        data.get_mut(start..)
            .and_then(|d| PlaneMut::new(d, stride, stride, rows))
            .ok_or(FILTER_ERROR)
    }
}

/// The loop restoration units of a plane.
struct Units {
    units: Vec<LrUnit>,
    rows: usize,
    cols: usize,
}

/// The in-loop filters of a frame, run in place on the rows reconstructed
/// so far. Every filter stops 8 luma rows (`STRIPE_OFFSET`) above the last
/// one: deblocking the next superblock row changes at most the 6 luma or 2
/// chroma rows above it, and CDEF reads 2 rows below those it filters. A
/// stripe of loop restoration ends there, and reads 2 rows below as well.
/// `curr` of its methods is `CurrFrame`, whose first rows are already
/// `CdefFrame`, and without superres `LrFrame`.
struct FilterRows<'a, P> {
    f: Frame<'a>,
    /// `UpscaledCdefFrame`, whose first stripes are already `LrFrame`, with
    /// superres.
    upscaled: Option<Planes<P>>,
    /// The units of each plane that uses loop restoration.
    units: [Option<Units>; 3],
    /// The 4x4 rows deblocked.
    deblocked: usize,
    /// The 4x4 rows CDEF, and upscaling, are done with.
    cdef: usize,
    /// The stripes restored.
    stripes: usize,
    /// `CurrFrame` in the rows CDEF reads.
    band: Band<P>,
    /// `UpscaledCurrFrame` in two rows on each side of the start of each
    /// stripe after the first.
    edges: Band<P>,
    /// How many stripes `edges` has.
    stripe_edges: usize,
    /// What loop restoration reads for a stripe.
    stripe: Band<P>,
}

/// The rows of `edges` for one stripe.
const EDGE_ROWS: usize = 4;

/// The most rows `band` and `stripe` hold: a superblock row of 64 luma rows,
/// the 8 the one before it kept back, and 2 on each side.
const BAND_ROWS: usize = 76;

/// How many rows of each plane `band`, `edges` and `stripe` have room for.
#[derive(Clone, Copy)]
struct BufferRows {
    band: usize,
    edges: usize,
    stripe: usize,
}

impl BufferRows {
    /// Room only for what the filters of the frame use. CDEF filters no
    /// block when `read_cdef` reads none (5.11.56).
    fn new(seq: &SequenceHeader, hdr: &FrameHeader) -> BufferRows {
        let cdef = seq.enable_cdef && !hdr.coded_lossless && !hdr.allow_intrabc;
        let restored = hdr
            .loop_restoration
            .types
            .iter()
            .any(|&t| t != RestorationType::None);
        let stripes = (hdr.size.mi_rows as usize * MI_SIZE).div_ceil(STRIPE_HEIGHT);
        BufferRows {
            band: if cdef { BAND_ROWS } else { 0 },
            edges: if restored { stripes * EDGE_ROWS } else { 0 },
            stripe: if restored { BAND_ROWS } else { 0 },
        }
    }
}

/// The loop restoration units of a frame.
pub(crate) fn lr_units(seq: &SequenceHeader, hdr: &FrameHeader) -> u64 {
    let sub = (
        usize::from(seq.color.subsampling_x),
        usize::from(seq.color.subsampling_y),
    );
    (0..seq.color.num_planes())
        .filter(|&plane| at(&hdr.loop_restoration.types, plane) != RestorationType::None)
        .map(|plane| restoration_units(hdr, plane, if plane == 0 { (0, 0) } else { sub }))
        .map(|(rows, cols)| rows as u64 * cols as u64)
        .sum()
}

/// The bytes the in-loop filters of a frame allocate: the rows they buffer,
/// the restoration units and the upscaled frame.
pub(crate) fn filter_bytes(seq: &SequenceHeader, hdr: &FrameHeader) -> u64 {
    let rows = BufferRows::new(seq, hdr);
    let upscaled = if hdr.size.use_superres {
        Samples::bytes_for(seq, hdr)
    } else {
        0
    };
    Samples::row_bytes(seq, hdr)
        .saturating_mul((rows.band + rows.edges + rows.stripe) as u64)
        .saturating_add(lr_units(seq, hdr) * size_of::<LrUnit>() as u64)
        .saturating_add(upscaled)
}

impl<'a, P: Pixel> FilterRows<'a, P> {
    fn new(f: Frame<'a>, curr: &Planes<P>) -> Result<Self> {
        let size = &f.hdr.size;
        let upscaled = if size.use_superres {
            let aligned = (size.upscaled_width as usize).next_multiple_of(64);
            let mut sizes = curr.sizes();
            for (plane, s) in sizes.iter_mut().enumerate().take(f.num_planes) {
                s.0 = aligned >> f.subsampling(plane).0;
            }
            Some(Planes::new(sizes)?)
        } else {
            None
        };
        let mut units = [None, None, None];
        for (plane, units) in units.iter_mut().enumerate().take(f.num_planes) {
            if at(&f.hdr.loop_restoration.types, plane) != RestorationType::None {
                let (rows, cols) = restoration_units(f.hdr, plane, f.subsampling(plane));
                *units = Some(Units {
                    units: f.blocks.lr_units(plane, rows, cols)?,
                    rows,
                    cols,
                });
            }
        }
        let filtered = upscaled.as_ref().unwrap_or(curr);
        Ok(FilterRows {
            f,
            band: Band::new(curr, f.buffers.band)?,
            edges: Band::new(filtered, f.buffers.edges)?,
            stripe: Band::new(filtered, f.buffers.stripe)?,
            upscaled,
            units,
            deblocked: 0,
            cdef: 0,
            stripes: 0,
            stripe_edges: 0,
        })
    }

    /// Filters what the first `end` 4x4 rows allow, a multiple of 16 unless
    /// they are all of the frame's.
    fn advance(&mut self, curr: &mut Planes<P>, end: usize) -> Result<()> {
        let (mi_rows, _) = self.f.blocks.mi_dims();
        self.deblock(curr, end)?;
        while (self.stripe_edges + 1) * STRIPE_HEIGHT <= end * MI_SIZE {
            self.save_edges(curr)?;
        }
        let start = self.cdef;
        let cdef_end = if end == mi_rows {
            end
        } else {
            end - STRIPE_OFFSET / MI_SIZE
        };
        self.cdef_rows(curr, cdef_end)?;
        self.upscale(curr, start)?;
        let stripes = (self.cdef * MI_SIZE + STRIPE_OFFSET).div_ceil(STRIPE_HEIGHT);
        while self.stripes < stripes {
            for plane in 0..self.f.num_planes {
                self.restore(curr, plane)?;
            }
            self.stripes += 1;
        }
        Ok(())
    }

    /// `LrFrame`, once every row is filtered.
    fn finish(mut self, mut curr: Planes<P>) -> Result<Planes<P>> {
        let (mi_rows, _) = self.f.blocks.mi_dims();
        self.advance(&mut curr, mi_rows)?;
        Ok(self.upscaled.unwrap_or(curr))
    }

    /// The loop filter process (7.14) up to the 4x4 row `end`. An edge
    /// between two rows changes only samples of the two transform blocks it
    /// divides, so the rows below need not be there.
    fn deblock(&mut self, curr: &mut Planes<P>, end: usize) -> Result<()> {
        let rows = self.deblocked..end;
        self.deblocked = end;
        if !self.f.deblocks() {
            return Ok(());
        }
        let level = self.f.hdr.loop_filter.level;
        for plane in 0..self.f.num_planes {
            if plane == 0 || at(&level, 1 + plane) != 0 {
                let (mut view, first) = curr.open(plane).ok_or(FILTER_ERROR)?;
                for pass in [Pass::Vertical, Pass::Horizontal] {
                    self.f
                        .loop_filter_plane((&mut view, first), plane, pass, rows.clone())?;
                }
            }
        }
        Ok(())
    }

    /// Keeps the deblocked rows around the start of the next stripe that has
    /// none kept, before CDEF changes them.
    fn save_edges(&mut self, curr: &Planes<P>) -> Result<()> {
        self.stripe_edges += 1;
        let start = self.stripe_edges * STRIPE_HEIGHT - STRIPE_OFFSET;
        for plane in 0..self.f.num_planes {
            if self.units.get(plane).is_none_or(Option::is_none) {
                continue;
            }
            let first = (start >> self.f.subsampling(plane).1) - EDGE_ROWS / 2;
            let rows = first..first + EDGE_ROWS;
            if self.f.hdr.size.use_superres {
                let mut dst = self.edges.push_zeros(plane, EDGE_ROWS)?;
                self.f.upscale(curr, plane, rows, &mut dst)?;
            } else {
                self.edges.push(plane, curr.rows(plane, rows))?;
            }
        }
        Ok(())
    }

    /// The CDEF process (7.15) up to the 4x4 row `end`.
    fn cdef_rows(&mut self, curr: &mut Planes<P>, end: usize) -> Result<()> {
        let (mi_rows, mi_cols) = self.f.blocks.mi_dims();
        let rows = self.cdef..end.max(self.cdef);
        self.cdef = rows.end;
        let filtered = rows.clone().step_by(2).any(|r| {
            (0..mi_cols).step_by(16).any(|c| {
                self.f
                    .cdef_strengths(self.f.blocks.cdef_idx(r, c))
                    .is_some()
            })
        });
        if !filtered {
            return Ok(());
        }
        for plane in 0..self.f.num_planes {
            let sub_y = self.f.subsampling(plane).1;
            let row = |mi_row: usize| (mi_row * MI_SIZE) >> sub_y;
            self.band.start(plane, row(rows.start).saturating_sub(2));
            let new = self.band.end(plane)..(row(rows.end) + 2).min(row(mi_rows));
            self.band.push(plane, curr.rows(plane, new))?;
        }
        for r in rows.step_by(2) {
            for c64 in (0..mi_cols).step_by(16) {
                let blocks = self.f.blocks.tile_at(r, c64).ok_or(FILTER_ERROR)?;
                let Some(idx) = self.f.cdef_strengths(blocks.cdef_idx(r, c64)) else {
                    continue;
                };
                for c in (c64..mi_cols.min(c64 + 16)).step_by(2) {
                    self.f.cdef_block(&self.band, curr, blocks, r, c, idx)?;
                }
            }
        }
        Ok(())
    }

    /// The upscaling process (7.16) of the rows CDEF is done with, from the
    /// 4x4 row `start`.
    fn upscale(&mut self, curr: &Planes<P>, start: usize) -> Result<()> {
        let Some(upscaled) = &mut self.upscaled else {
            return Ok(());
        };
        for plane in 0..self.f.num_planes {
            let sub_y = self.f.subsampling(plane).1;
            let height = round2(self.f.hdr.size.frame_height, sub_y);
            let row = |mi_row: usize| ((mi_row * MI_SIZE) >> sub_y).min(height);
            let rows = row(start)..row(self.cdef);
            let mut dst = upscaled.band_mut(plane, rows.clone()).ok_or(FILTER_ERROR)?;
            self.f.upscale(curr, plane, rows, &mut dst)?;
        }
        Ok(())
    }

    /// The loop restoration process (7.17) of the next stripe of `plane`:
    /// the loop restore block process (7.17.1) of every 4x4 block, run at
    /// once on those that share a unit.
    fn restore(&mut self, curr: &mut Planes<P>, plane: usize) -> Result<()> {
        let Some(Some(units)) = self.units.get(plane) else {
            return Ok(());
        };
        let size = &self.f.hdr.size;
        let (sub_x, sub_y) = self.f.subsampling(plane);
        let unit_size = usize::from(at(&self.f.hdr.loop_restoration.sizes, plane)).max(1);
        let (w, height) = (
            round2(size.upscaled_width, sub_x),
            round2(size.frame_height, sub_y),
        );
        let row = |stripe: usize| {
            ((stripe * STRIPE_HEIGHT).saturating_sub(STRIPE_OFFSET) >> sub_y).min(height)
        };
        let rows = row(self.stripes)..row(self.stripes + 1);
        let unit_row = (units.rows - 1).min(((self.stripes * STRIPE_HEIGHT) >> sub_y) / unit_size);
        let units_of_row = units
            .units
            .get(unit_row * units.cols..(unit_row + 1) * units.cols)
            .ok_or(FILTER_ERROR)?;
        let restores =
            |u: &LrUnit| [RESTORE_WIENER, RESTORE_SGRPROJ].contains(&usize::from(u.lr_type));
        if rows.is_empty() || !units_of_row.iter().any(restores) {
            return Ok(());
        }
        let frame = self.upscaled.as_mut().unwrap_or(curr);
        let above = if self.stripes == 0 { 0 } else { EDGE_ROWS / 2 };
        let below = (height - rows.end).min(EDGE_ROWS / 2);
        let edge = |stripe: usize| (stripe - 1) * EDGE_ROWS;
        self.stripe.clear(plane);
        if above > 0 {
            let first = edge(self.stripes);
            let kept = self.edges.rows(plane, first..first + above);
            self.stripe.push(plane, kept)?;
        }
        self.stripe.push(plane, frame.rows(plane, rows.clone()))?;
        if below > 0 {
            let first = edge(self.stripes + 1) + EDGE_ROWS / 2;
            let kept = self.edges.rows(plane, first..first + below);
            self.stripe.push(plane, kept)?;
        }
        let view = self.stripe.view(plane, w).ok_or(FILTER_ERROR)?;
        let source = Source {
            curr: view,
            cdef: view,
            plane_end_x: w - 1,
            plane_end_y: above + rows.len() + below - 1,
            stripe_start_y: above as isize,
            stripe_end_y: (above + rows.len() - 1) as isize,
        };
        let mut dst = frame.band_mut(plane, rows.clone()).ok_or(FILTER_ERROR)?;
        for (unit_col, unit) in units_of_row.iter().enumerate() {
            let start = unit_col * unit_size;
            let end = if unit_col + 1 == units.cols {
                w
            } else {
                (start + unit_size).min(w)
            };
            for x in (start..end).step_by(64) {
                let block = RestorationBlock {
                    x,
                    y: above,
                    w: (end - x).min(64),
                    h: rows.len(),
                    to_y: 0,
                };
                let done = match usize::from(unit.lr_type) {
                    RESTORE_WIENER => wiener_filter(
                        &source,
                        &mut dst,
                        block,
                        unit.wiener.map(|p| p.map(i32::from)),
                        self.f.bit_depth,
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
                        self.f.bit_depth,
                    ),
                    _ => Some(()),
                };
                done.ok_or(FILTER_ERROR)?;
            }
        }
        Ok(())
    }
}

/// The in-loop filters of a frame run behind its reconstruction, superblock
/// row by superblock row.
pub(crate) enum RowFilter<'a> {
    Eight(Behind<'a, u8>),
    High(Behind<'a, u16>),
}

impl<'a> RowFilter<'a> {
    pub(crate) fn new(
        seq: &SequenceHeader,
        hdr: &'a FrameHeader,
        blocks: &'a FrameBlocks,
        samples: &Samples,
    ) -> Result<Self> {
        let f = Frame::new(seq, hdr, blocks)?;
        Ok(match samples {
            Samples::Eight(planes) => RowFilter::Eight(Behind::new(f, planes)?),
            Samples::High(planes) => RowFilter::High(Behind::new(f, planes)?),
        })
    }

    /// Filters what the first `end` 4x4 rows of `samples`, the ones
    /// reconstructed, allow, and returns how many luma rows are final. The
    /// last row keeps the samples the next superblock row predicts from.
    pub(crate) fn advance(&mut self, samples: &mut Samples, end: usize) -> Result<usize> {
        match (self, samples) {
            (RowFilter::Eight(f), Samples::Eight(planes)) => f.advance(planes, end),
            (RowFilter::High(f), Samples::High(planes)) => f.advance(planes, end),
            _ => Err(FILTER_ERROR),
        }
    }

    /// `LrFrame`, whose rows [`RowFilter::finish_rows`] makes final, for later
    /// frames to read.
    pub(crate) fn shared(&self, samples: &Samples) -> SharedFrame {
        let upscaled = match self {
            RowFilter::Eight(f) => f
                .rows
                .upscaled
                .as_ref()
                .map(|p| SharedFrame::Eight(p.shared())),
            RowFilter::High(f) => f
                .rows
                .upscaled
                .as_ref()
                .map(|p| SharedFrame::High(p.shared())),
        };
        upscaled.unwrap_or_else(|| samples.shared())
    }

    /// Makes the first `rows` luma rows of `LrFrame`, and the chroma rows
    /// beside them, final.
    pub(crate) fn finish_rows(&mut self, samples: &mut Samples, rows: usize) -> Result<()> {
        match (self, samples) {
            (RowFilter::Eight(f), Samples::Eight(planes)) => f.finish_rows(planes, rows),
            (RowFilter::High(f), Samples::High(planes)) => f.finish_rows(planes, rows),
            _ => return Err(FILTER_ERROR),
        }
        Ok(())
    }

    /// `LrFrame`, once every row is reconstructed.
    pub(crate) fn finish(self, samples: Samples) -> Result<Samples> {
        match (self, samples) {
            (RowFilter::Eight(f), Samples::Eight(planes)) => Ok(Samples::Eight(f.finish(planes)?)),
            (RowFilter::High(f), Samples::High(planes)) => Ok(Samples::High(f.finish(planes)?)),
            _ => Err(FILTER_ERROR),
        }
    }
}

/// [`FilterRows`] behind reconstruction. Intra prediction (7.11.2) reads the
/// last row of the superblock row above from before the loop filter, which
/// changes that row, so between two calls the frame holds the row as it was
/// reconstructed and `kept` the deblocked one.
pub(crate) struct Behind<'a, P> {
    rows: FilterRows<'a, P>,
    /// The 4x4 rows filtered.
    end: usize,
    /// One row of each plane, or nothing while no row is kept.
    kept: [Vec<P>; 3],
}

impl<'a, P: Pixel> Behind<'a, P> {
    fn new(f: Frame<'a>, curr: &Planes<P>) -> Result<Self> {
        Ok(Behind {
            rows: FilterRows::new(f, curr)?,
            end: 0,
            kept: Default::default(),
        })
    }

    /// Exchanges `kept` with the rows it was taken from, when it holds any.
    fn swap_kept(&mut self, curr: &mut Planes<P>) -> Result<()> {
        for (plane, kept) in self.kept.iter_mut().enumerate() {
            if kept.is_empty() {
                continue;
            }
            let sub_y = self.rows.f.subsampling(plane).1;
            let y = ((self.end * MI_SIZE) >> sub_y) - 1;
            let row = curr.row_mut(plane, y).ok_or(FILTER_ERROR)?;
            if row.len() != kept.len() {
                return Err(FILTER_ERROR);
            }
            row.swap_with_slice(kept);
        }
        Ok(())
    }

    fn advance(&mut self, curr: &mut Planes<P>, end: usize) -> Result<usize> {
        self.swap_kept(curr)?;
        let start = core::mem::replace(&mut self.end, end);
        let (mi_rows, _) = self.rows.f.blocks.mi_dims();
        let keep = end < mi_rows && self.rows.f.deblocks();
        for (plane, kept) in self.kept.iter_mut().enumerate() {
            kept.clear();
            if keep && plane < self.rows.f.num_planes {
                let y = ((end * MI_SIZE) >> self.rows.f.subsampling(plane).1) - 1;
                let row = curr.rows(plane, y..y + 1).ok_or(FILTER_ERROR)?;
                kept.try_reserve_exact(row.len())
                    .map_err(|_| Error::Limit(LimitKind::Memory))?;
                kept.extend_from_slice(row);
            }
        }
        for step in (start..end).step_by(16).skip(1).chain([end]) {
            self.rows.advance(curr, step)?;
        }
        self.swap_kept(curr)?;
        Ok(self.rows.cdef * MI_SIZE)
    }

    fn finish_rows(&mut self, curr: &mut Planes<P>, rows: usize) {
        let planes = std::array::from_fn(|plane| rows >> self.rows.f.subsampling(plane).1);
        self.rows
            .upscaled
            .as_mut()
            .unwrap_or(curr)
            .finish_rows(planes);
    }

    fn finish(mut self, mut curr: Planes<P>) -> Result<Planes<P>> {
        let (mi_rows, _) = self.rows.f.blocks.mi_dims();
        if self.end < mi_rows {
            self.advance(&mut curr, mi_rows)?;
        }
        Ok(self.rows.upscaled.unwrap_or(curr))
    }
}

#[cfg(test)]
mod whole;

#[cfg(test)]
mod tests {
    use std::collections::HashSet;

    use super::*;
    use crate::blocks::ModeInfo;
    use crate::cdf::Cdfs;
    use crate::parser::{OWN_BYTES, frame_bytes, one_thread_bytes};
    use crate::recon::Scratch;
    use crate::threads::Threads;
    use crate::tile::tests::random_streams::frames;
    use crate::tile::{ParsedFrame, allocated_contexts, context_bytes, superblock_bytes};
    use coreav_kernels_av1::WORKING_BYTES;

    fn allocated<P: Pixel>(f: &Frame<'_>, planes: Planes<P>) -> u64 {
        let rows = FilterRows::new(*f, &planes).unwrap();
        let buffered: usize = [&rows.band, &rows.edges, &rows.stripe]
            .iter()
            .flat_map(|b| &b.data)
            .map(|d| d.capacity() * size_of::<P>())
            .sum();
        let units = rows.units.iter().flatten();
        let units: usize = units.map(|u| u.units.capacity()).sum();
        (buffered + units * size_of::<LrUnit>()) as u64 + rows.upscaled.map_or(0, |u| u.bytes())
    }

    /// `lvl`, `limit`, `blimit` and `thresh` as 7.14.4 and 7.14.5 write them,
    /// for the block at a position. `i` counts the planes and passes.
    fn strength_by_the_spec(
        f: &Frame<'_>,
        tile: &TileBlocks,
        at: (usize, usize),
        i: usize,
    ) -> [i32; 4] {
        let (hdr, mi) = (f.hdr, tile.mi(at.0, at.1));
        // Neither an intra mode, GLOBALMV nor GLOBAL_GLOBALMV.
        let mode_type = usize::from(mi.y_mode >= 14 && mi.y_mode != 16 && mi.y_mode != 24);
        let delta_lf = tile.delta_lf(at.0, at.1)[if hdr.delta_lf_multi { i } else { 0 }];
        let lf = &hdr.loop_filter;
        let mut lvl = (i32::from(delta_lf) + i32::from(lf.level[i])).clamp(0, 63);
        let (seg, segment) = (&hdr.segmentation, usize::from(mi.segment_id));
        if seg.enabled && seg.feature_enabled[segment][1 + i] {
            lvl = (lvl + i32::from(seg.feature_data[segment][1 + i])).clamp(0, 63);
        }
        if lf.delta_enabled {
            let scale = if lvl >= 32 { 2 } else { 1 };
            lvl += scale * i32::from(lf.ref_deltas[mi.ref_frame[0] as usize]);
            if mi.ref_frame[0] > 0 {
                lvl += scale * i32::from(lf.mode_deltas[mode_type]);
            }
            lvl = lvl.clamp(0, 63);
        }
        let limit = match i32::from(lf.sharpness) {
            0 => lvl.max(1),
            sharp @ 1..=4 => (lvl / 2).clamp(1, 9 - sharp),
            sharp => (lvl / 4).clamp(1, 9 - sharp),
        };
        [lvl, limit, 2 * (lvl + 2) + limit, lvl / 16]
    }

    /// Every segment, reference frame and mode of every plane and pass, found
    /// anew and found again, against the specification for each block.
    #[test]
    fn known_strengths_are_those_of_each_block() {
        let mut below = xorshift();
        let (mut levels, mut told_apart) = (HashSet::new(), 0);
        for (k, frame) in frames(29, 48).into_iter().enumerate() {
            let (seq, mut hdr) = (frame.seq, frame.hdr);
            hdr.delta_lf_present = k % 6 == 5;
            hdr.delta_lf_multi = k % 12 == 5;
            let lf = &mut hdr.loop_filter;
            lf.level = std::array::from_fn(|_| below(64) as u8);
            lf.sharpness = (k % 8) as u8;
            lf.delta_enabled = k % 3 != 0;
            lf.ref_deltas = std::array::from_fn(|_| below(127) as i8 - 63);
            lf.mode_deltas = std::array::from_fn(|_| below(127) as i8 - 63);
            let seg = &mut hdr.segmentation;
            seg.enabled = k % 4 != 0;
            for segment in 0..8 {
                for feature in SEG_LVL_ALT_LF_Y_V..SEG_LVL_ALT_LF_Y_V + 4 {
                    seg.feature_enabled[segment][feature] = below(2) == 1;
                    seg.feature_data[segment][feature] = below(127) as i16 - 63;
                }
            }
            let blocks = FrameBlocks::new(&hdr, (0, 0)).unwrap();
            let f = Frame::new(&seq, &hdr, &blocks).unwrap();
            let passes = [Pass::Vertical, Pass::Horizontal];
            for (plane, pass) in (0..3).flat_map(|plane| passes.map(|pass| (plane, pass))) {
                let mut known = Strengths([None; 128]);
                for _ in 0..2 {
                    for of in (0..8 * 8 * 26).collect::<Vec<_>>().chunks(256) {
                        let mut tile = TileBlocks::new(0..16, 0..16, (0, 0)).unwrap();
                        for (i, &n) in of.iter().enumerate() {
                            let mi = ModeInfo {
                                segment_id: (n % 8) as u8,
                                ref_frame: [(n / 8 % 8) as i8, 0],
                                y_mode: (n / 64) as u8,
                                ..ModeInfo::default()
                            };
                            let at = (i / 16, i % 16);
                            tile.set(at.0, at.1, 1, 1, mi).unwrap();
                            if hdr.delta_lf_present {
                                let delta = std::array::from_fn(|_| below(127) as i8 - 63);
                                tile.fill_delta_lf(at.0, at.1, 1, 1, delta);
                            }
                        }
                        for at in (0..of.len()).map(|i| (i / 16, i % 16)) {
                            let i = if plane == 0 {
                                usize::from(pass == Pass::Horizontal)
                            } else {
                                plane + 1
                            };
                            let (lvl, s) = f.known_strength(&tile, at, plane, pass, &mut known);
                            let found = [lvl, s.limit.into(), s.blimit.into(), s.thresh.into()];
                            assert_eq!(found, strength_by_the_spec(&f, &tile, at, i));
                            levels.insert(lvl);
                        }
                    }
                }
                let known: HashSet<_> = known.0.iter().flatten().map(|s| s.0).collect();
                assert_eq!(known.is_empty(), hdr.delta_lf_present);
                told_apart += usize::from(known.len() > 8);
            }
        }
        assert!(levels.len() == 64 && told_apart > 20, "{told_apart}");
    }

    #[test]
    fn sides_in_blocks_are_those_of_each_transform_size() {
        for (tx_sz, (&w, &h)) in TX_WIDTH.iter().zip(&TX_HEIGHT).enumerate() {
            assert_eq!(4 * TX_WIDTH_IN_BLOCKS[tx_sz], w);
            assert_eq!(4 * TX_HEIGHT_IN_BLOCKS[tx_sz], h);
        }
    }

    fn xorshift() -> impl FnMut(u64) -> u64 {
        let mut state = 0x9e37_79b9_7f4a_7c15u64;
        move |n| {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            state % n
        }
    }

    /// Every mix of CDEF strengths that are all 0 and that are not, on flat
    /// and on textured blocks, against [`Frame::whole`], which filters them
    /// all.
    #[test]
    fn cdef_leaves_out_only_what_changes_nothing() {
        let mut below = xorshift();
        let mut changed = [0; 16];
        for (k, frame) in frames(23, 96).into_iter().enumerate() {
            let (seq, mut hdr) = (frame.seq, frame.hdr);
            let sub = (
                usize::from(seq.color.subsampling_x),
                usize::from(seq.color.subsampling_y),
            );
            hdr.loop_filter.level = [0; 4];
            hdr.size.use_superres = false;
            hdr.size.upscaled_width = hdr.size.frame_width;
            hdr.loop_restoration.types = [RestorationType::None; 3];
            let mix = k % 16;
            let mut strength = |bit: usize, most: u64| {
                std::array::from_fn(|_| {
                    let on = (mix >> bit) & 1 == 1 && below(3) > 0;
                    if on { 1 + below(most) as u8 } else { 0 }
                })
            };
            hdr.cdef.damping = 3 + (k % 4) as u8;
            hdr.cdef.y_pri_strength = strength(0, 15);
            hdr.cdef.y_sec_strength = strength(1, 2);
            hdr.cdef.uv_pri_strength = strength(2, 15);
            hdr.cdef.uv_sec_strength = strength(3, 2);
            if seq.color.num_planes() == 1 {
                (hdr.cdef.uv_pri_strength, hdr.cdef.uv_sec_strength) = ([0; 8], [0; 8]);
            }
            let mut blocks = FrameBlocks::new(&hdr, sub).unwrap();
            let (rows, cols) = blocks.mi_dims();
            for tile in 0..hdr.tile_info.num_tiles() {
                let tile = blocks.tile_mut(tile).unwrap();
                for (r, c) in (0..rows)
                    .step_by(16)
                    .flat_map(|r| (0..cols).step_by(16).map(move |c| (r, c)))
                {
                    if let Some(idx) = tile.cdef_slot(r, c) {
                        *idx = below(9) as i8 - 1;
                    }
                }
            }
            let mut samples = Samples::new(&seq, &hdr).unwrap();
            let most = (1 << seq.color.bit_depth) - 1;
            for plane in 0..seq.color.num_planes() {
                for y in 0..samples.sizes()[plane].1 {
                    let mut value = |x: usize| {
                        let flat = 40 + 8 * ((x / 8 + y / 8) % 5) as u64;
                        let noise = if (x / 16 + y / 16) % 3 == 0 {
                            0
                        } else {
                            below(24)
                        };
                        (flat + noise).min(most)
                    };
                    match &mut samples {
                        Samples::Eight(p) => {
                            let row = p.row_mut(plane, y).unwrap();
                            (0..row.len()).for_each(|x| row[x] = value(x) as u8);
                        }
                        Samples::High(p) => {
                            let row = p.row_mut(plane, y).unwrap();
                            (0..row.len()).for_each(|x| row[x] = value(x) as u16);
                        }
                    }
                }
            }
            let before = samples.clone();
            let after = postfilter(&seq, &hdr, &blocks, samples).unwrap();
            let same = match (&before, &after) {
                (Samples::Eight(a), Samples::Eight(b)) => a == b,
                (Samples::High(a), Samples::High(b)) => a == b,
                _ => false,
            };
            changed[mix] += usize::from(!same);
        }
        assert_eq!(changed[0], 0);
        assert!(changed[1..].iter().all(|&n| n > 0), "{changed:?}");
    }

    #[test]
    fn the_budget_covers_the_filters_and_the_grain_copy() {
        let (mut none, mut buffered, mut upscaled, mut grained) = (0, 0, 0, 0);
        let mut kept_rows = 0;
        for frame in frames(21, 200) {
            let (seq, hdr) = (&frame.seq, &frame.hdr);
            let sub = (
                usize::from(seq.color.subsampling_x),
                usize::from(seq.color.subsampling_y),
            );
            let blocks = FrameBlocks::new(hdr, sub).unwrap();
            let f = Frame::new(seq, hdr, &blocks).unwrap();
            let samples = Samples::new(seq, hdr).unwrap();
            let own = samples.bytes();
            let filters = match samples {
                Samples::Eight(planes) => allocated(&f, planes),
                Samples::High(planes) => allocated(&f, planes),
            };
            assert!(filter_bytes(seq, hdr) >= filters);
            let mut samples = Samples::new(seq, hdr).unwrap();
            let mut behind = RowFilter::new(seq, hdr, &blocks, &samples).unwrap();
            if hdr.size.mi_rows > 16 {
                behind.advance(&mut samples, 16).unwrap();
            }
            let kept = match &behind {
                RowFilter::Eight(f) => f.kept.iter().map(Vec::capacity).sum::<usize>(),
                RowFilter::High(f) => 2 * f.kept.iter().map(Vec::capacity).sum::<usize>(),
            };
            assert!(Samples::row_bytes(seq, hdr) >= kept as u64);
            let buffers = Scratch::new(seq, hdr).bytes() as u64;
            assert!((buffers..=buffers + 1024).contains(&Scratch::bytes_for(seq, hdr)));
            assert_eq!(context_bytes(hdr), allocated_contexts(seq, hdr));
            kept_rows += usize::from(kept > 0);
            let charged = frame_bytes(seq, hdr);
            assert!(charged >= own + filters, "{charged} {own} {filters}");
            let parts = filter_bytes(seq, hdr)
                + FrameBlocks::bytes_for(hdr, lr_units(seq, hdr))
                + 2 * size_of::<Cdfs>() as u64
                + context_bytes(hdr)
                + WORKING_BYTES as u64
                + OWN_BYTES
                + buffers;
            assert!(one_thread_bytes(seq, hdr) >= own + parts + superblock_bytes(seq, hdr));
            assert!(Threads::bytes(seq, hdr, 0) >= parts + ParsedFrame::bytes_for(seq, hdr));
            none += usize::from(filter_bytes(seq, hdr) == 0);
            buffered += usize::from(filters > 0);
            upscaled += usize::from(hdr.size.use_superres);
            if seq.film_grain_params_present {
                grained += 1;
                assert!(charged >= 2 * own);
            }
        }
        assert!(none > 0 && buffered > 0 && upscaled > 0 && grained > 0 && kept_rows > 0);
    }
}
