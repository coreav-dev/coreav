//! Reconstruction of the blocks of intra frames: the frame's samples
//! (`CurrFrame`), the prediction and reconstruct calls of `transform_block(
//! )` (5.11.35) with the availability of each transform block's
//! neighbours, the intra filter type (7.11.2.8), palette prediction
//! (7.11.4), the prediction of intra block copy (5.11.33, 7.11.3) and
//! dequantization (7.12.3), around the kernels of `coreav-kernels-av1`.

use std::ops::Range;
use std::sync::Arc;

use coreav_kernels_av1::{
    BitDepth, Cfl, InterBlock, Intra, IntraMode, Pixel, Plane, PlaneMut, SampleWriter,
    SharedSamples, TxSize, TxType, block_inter_prediction, inverse_transform_add, predict_cfl,
    predict_intra, predict_palette, write_prediction,
};

use crate::blocks::TileBlocks;
use crate::error::{Error, LimitKind, Result};
use crate::frame::FrameHeader;
use crate::mv::Mv;
use crate::palette::color_map_size;
use crate::parsed::{Level, ParsedTransform, Superblock};
use crate::refs::{FrameReferences, NUM_REF_FRAMES};
use crate::sequence::SequenceHeader;
use crate::stored::View;
use crate::tables::{
    AC_QLOOKUP, ANGLE_STEP, D67_PRED, DC_PRED, DC_QLOOKUP, H_PRED, IDTX, II_DC_PRED, II_H_PRED,
    II_SMOOTH_PRED, II_V_PRED, INTRA_FRAME, MI_SIZE, MODE_TO_ANGLE, PAETH_PRED, QM_OFFSET,
    QUANTIZER_MATRIX, REF_SCALE_SHIFT, SCALE_SUBPEL_BITS, SMOOTH_H_PRED, SMOOTH_PRED,
    SMOOTH_V_PRED, SUBPEL_BITS, TX_16X32, TX_16X64, TX_32X16, TX_32X32, TX_32X64, TX_64X16,
    TX_64X32, TX_64X64, TX_HEIGHT, TX_HEIGHT_LOG2, TX_WIDTH, TX_WIDTH_LOG2, UV_CFL_PRED, V_PRED,
};
use crate::tile::{Block, at, at2};

/// The planes of a frame of samples of type `P` while the frame is made, each
/// `stride` samples wide and `rows` high: the decoded area (`MiCols *
/// MI_SIZE` by `MiRows * MI_SIZE` luma samples) rounded up to 64 luma samples,
/// which holds every transform block that starts inside it. Its first rows
/// may be final: those are only read, here and by later frames.
#[derive(Debug)]
pub(crate) struct Planes<P> {
    data: [SampleWriter<P>; 3],
    stride: [usize; 3],
    rows: [usize; 3],
    /// How many rows are final.
    done: [usize; 3],
}

impl<P: Pixel> Planes<P> {
    pub(crate) fn new(sizes: [(usize, usize); 3]) -> Result<Self> {
        let too_large = Error::Limit(LimitKind::Memory);
        let plane = |(w, h): (usize, usize)| {
            SampleWriter::new(w.checked_mul(h).ok_or(too_large)?).map_err(|_| too_large)
        };
        let [y, u, v] = sizes;
        Ok(Planes {
            data: [plane(y)?, plane(u)?, plane(v)?],
            stride: sizes.map(|s| s.0),
            rows: sizes.map(|s| s.1),
            done: [0; 3],
        })
    }

    /// The planes, for later frames to read as their rows become final.
    pub(crate) fn shared(&self) -> SharedPlanes<P> {
        SharedPlanes {
            data: self.data.each_ref().map(SampleWriter::shared),
            stride: self.stride,
            rows: self.rows,
        }
    }

    /// Makes the first `rows` rows of each plane final.
    pub(crate) fn finish_rows(&mut self, rows: [usize; 3]) {
        for (plane, data) in self.data.iter_mut().enumerate() {
            let rows = at(&rows, plane)
                .min(at(&self.rows, plane))
                .max(at(&self.done, plane));
            data.finish(rows * at(&self.stride, plane));
            if let Some(done) = self.done.get_mut(plane) {
                *done = rows;
            }
        }
    }

    /// Makes every row final.
    pub(crate) fn finish(mut self) -> SharedPlanes<P> {
        self.finish_rows(self.rows);
        self.shared()
    }

    /// The rows of `plane` that are not final, to write, and the number of
    /// the first of them.
    pub(crate) fn open(&mut self, plane: usize) -> Option<(PlaneMut<'_, P>, usize)> {
        let rows = (*self.done.get(plane)?, *self.rows.get(plane)?);
        open(self.data.get_mut(plane)?, *self.stride.get(plane)?, rows)
    }

    /// Every plane to write, or `None` when a row is final.
    pub(crate) fn planes_mut(&mut self) -> Option<[PlaneMut<'_, P>; 3]> {
        let [y, u, v] = &mut self.data;
        let whole = |data, plane| {
            let rows = (at(&self.done, plane), at(&self.rows, plane));
            let (view, first) = open(data, at(&self.stride, plane), rows)?;
            (first == 0).then_some(view)
        };
        Some([whole(y, 0)?, whole(u, 1)?, whole(v, 2)?])
    }

    /// The first `width` samples of the first `height` rows of `plane`.
    pub(crate) fn plane(&self, plane: usize, width: usize, height: usize) -> Option<Plane<'_, P>> {
        self.band(plane, 0..height, width)
    }

    /// The first `width` samples of the rows `rows` of `plane`, the first of
    /// them row 0.
    pub(crate) fn band(
        &self,
        plane: usize,
        rows: Range<usize>,
        width: usize,
    ) -> Option<Plane<'_, P>> {
        let stride = *self.stride.get(plane)?;
        let height = rows.len();
        Plane::new(self.rows(plane, rows)?, stride, width, height)
    }

    /// The rows `rows` of `plane` to write, the first of them row 0, or `None`
    /// when one is final.
    pub(crate) fn band_mut(&mut self, plane: usize, rows: Range<usize>) -> Option<PlaneMut<'_, P>> {
        let stride = *self.stride.get(plane)?;
        let height = rows.len();
        PlaneMut::new(self.rows_mut(plane, rows)?, stride, stride, height)
    }

    /// Row `y` of `plane` to write, or `None` when it is final.
    pub(crate) fn row_mut(&mut self, plane: usize, y: usize) -> Option<&mut [P]> {
        self.rows_mut(plane, y..y + 1)
    }

    fn rows_mut(&mut self, plane: usize, rows: Range<usize>) -> Option<&mut [P]> {
        let stride = *self.stride.get(plane)?;
        let data = self.data.get_mut(plane)?;
        let first = data.first_open();
        let (start, end) = (rows.start * stride, rows.end * stride);
        data.open()
            .get_mut(start.checked_sub(first)?..end.checked_sub(first)?)
    }

    /// The samples of the rows `rows` of `plane`.
    pub(crate) fn rows(&self, plane: usize, rows: Range<usize>) -> Option<&[P]> {
        let stride = *self.stride.get(plane)?;
        let data = self.data.get(plane)?;
        data.all().get(rows.start * stride..rows.end * stride)
    }

    /// Each plane's row length and row count.
    pub(crate) fn sizes(&self) -> [(usize, usize); 3] {
        std::array::from_fn(|i| (at(&self.stride, i), at(&self.rows, i)))
    }

    /// The rows of the chroma plane `plane` that are not final, to write, the
    /// number of the first of them, and the luma plane from the row beside it
    /// on to read.
    fn chroma_and_luma(
        &mut self,
        plane: usize,
        sub_y: bool,
    ) -> Option<(PlaneMut<'_, P>, usize, Plane<'_, P>)> {
        let [y, u, v] = &mut self.data;
        let chroma = match plane {
            1 => u,
            2 => v,
            _ => return None,
        };
        let rows = (*self.done.get(plane)?, *self.rows.get(plane)?);
        let (chroma, first) = open(chroma, *self.stride.get(plane)?, rows)?;
        let first_luma = first << u8::from(sub_y);
        let luma = Plane::new(
            y.all().get(first_luma * self.stride[0]..)?,
            self.stride[0],
            self.stride[0],
            self.rows[0].checked_sub(first_luma)?,
        )?;
        Some((chroma, first, luma))
    }

    /// The width and height of `plane`.
    pub(crate) fn size(&self, plane: usize) -> Option<(usize, usize)> {
        Some((*self.stride.get(plane)?, *self.rows.get(plane)?))
    }
}

/// The rows of `data` that are not final, from row `first` to `rows`, each
/// of `stride` samples, and `first`.
fn open<P: Pixel>(
    data: &mut SampleWriter<P>,
    stride: usize,
    (first, rows): (usize, usize),
) -> Option<(PlaneMut<'_, P>, usize)> {
    let view = PlaneMut::new(data.open(), stride, stride, rows.checked_sub(first)?)?;
    Some((view, first))
}

/// [`Planes`] as later frames and pictures read them: only the rows that are
/// final.
#[derive(Clone, Debug)]
pub(crate) struct SharedPlanes<P> {
    data: [Arc<SharedSamples<P>>; 3],
    stride: [usize; 3],
    rows: [usize; 3],
}

impl<P: Pixel> SharedPlanes<P> {
    /// The first `rows` rows of `plane`, when they are final.
    pub(crate) fn plane(&self, plane: usize, rows: usize) -> Option<Plane<'_, P>> {
        let stride = *self.stride.get(plane)?;
        Plane::new(self.data.get(plane)?.done(), stride, stride, rows)
    }

    /// Row `y` of `plane`, its first `width` samples, when it is final.
    pub(crate) fn row(&self, plane: usize, y: usize, width: usize) -> Option<&[P]> {
        let stride = *self.stride.get(plane)?;
        if width > stride {
            return None;
        }
        let done = self.data.get(plane)?.done();
        done.get(y * stride..y * stride + width)
    }

    /// The bytes of the samples.
    pub(crate) fn bytes(&self) -> u64 {
        let samples: usize = self.data.iter().map(|plane| plane.len()).sum();
        samples as u64 * size_of::<P>() as u64
    }

    /// Each plane's row length and row count.
    pub(crate) fn sizes(&self) -> [(usize, usize); 3] {
        std::array::from_fn(|i| (at(&self.stride, i), at(&self.rows, i)))
    }

    /// The planes to write again, none of their rows final, or `None` when
    /// something still reads them.
    fn again(self) -> Option<Planes<P>> {
        let [y, u, v] = self.data;
        Some(Planes {
            data: [
                SampleWriter::again(y)?,
                SampleWriter::again(u)?,
                SampleWriter::again(v)?,
            ],
            stride: self.stride,
            rows: self.rows,
            done: [0; 3],
        })
    }

    /// A copy to write, or `Error::Limit(LimitKind::Memory)` when it cannot be
    /// allocated.
    fn try_copy(&self) -> Result<Planes<P>> {
        let mut copy = Planes::new(self.sizes())?;
        for (to, from) in copy.data.iter_mut().zip(&self.data) {
            let from = from.done();
            to.open()
                .get_mut(..from.len())
                .ok_or(ROWS_ERROR)?
                .copy_from_slice(from);
        }
        Ok(copy)
    }
}

/// The type of the samples of [`Samples`]' planes.
pub(crate) trait Held: Pixel {
    fn planes(samples: SharedFrame) -> Option<SharedPlanes<Self>>;
    fn samples_of(planes: Planes<Self>) -> Samples;
}

impl Held for u8 {
    fn planes(samples: SharedFrame) -> Option<SharedPlanes<u8>> {
        match samples {
            SharedFrame::Eight(planes) => Some(planes),
            SharedFrame::High(_) => None,
        }
    }

    fn samples_of(planes: Planes<u8>) -> Samples {
        Samples::Eight(planes)
    }
}

impl Held for u16 {
    fn planes(samples: SharedFrame) -> Option<SharedPlanes<u16>> {
        match samples {
            SharedFrame::High(planes) => Some(planes),
            SharedFrame::Eight(_) => None,
        }
    }

    fn samples_of(planes: Planes<u16>) -> Samples {
        Samples::High(planes)
    }
}

impl<P: Held> Planes<P> {
    /// Planes of `sizes` whose samples are 0, in the memory of `idle` when
    /// its planes have them and nothing reads it.
    pub(crate) fn zeroed(idle: Option<SharedFrame>, sizes: [(usize, usize); 3]) -> Result<Samples> {
        let same = idle
            .and_then(P::planes)
            .filter(|planes| planes.sizes() == sizes)
            .and_then(SharedPlanes::again);
        Ok(P::samples_of(match same {
            Some(mut planes) => {
                for plane in &mut planes.data {
                    plane.open().fill(P::default());
                }
                planes
            }
            None => Planes::new(sizes)?,
        }))
    }
}

const ROWS_ERROR: Error = Error::Invalid("rows outside the frame");

/// `CurrFrame`: 8-bit samples, or 10- and 12-bit ones.
#[derive(Debug)]
pub(crate) enum Samples {
    /// `BitDepth` 8.
    Eight(Planes<u8>),
    /// `BitDepth` 10 or 12.
    High(Planes<u16>),
}

/// [`Samples`] as later frames and pictures read them.
#[derive(Clone, Debug)]
pub(crate) enum SharedFrame {
    /// `BitDepth` 8.
    Eight(SharedPlanes<u8>),
    /// `BitDepth` 10 or 12.
    High(SharedPlanes<u16>),
}

impl SharedFrame {
    /// A copy to write, or `Error::Limit(LimitKind::Memory)` when it cannot be
    /// allocated.
    pub(crate) fn try_copy(&self) -> Result<Samples> {
        Ok(match self {
            SharedFrame::Eight(planes) => Samples::Eight(planes.try_copy()?),
            SharedFrame::High(planes) => Samples::High(planes.try_copy()?),
        })
    }

    /// The bytes of the samples.
    pub(crate) fn bytes(&self) -> u64 {
        match self {
            SharedFrame::Eight(planes) => planes.bytes(),
            SharedFrame::High(planes) => planes.bytes(),
        }
    }
}

impl Samples {
    /// The samples, for later frames to read as their rows become final.
    pub(crate) fn shared(&self) -> SharedFrame {
        match self {
            Samples::Eight(planes) => SharedFrame::Eight(planes.shared()),
            Samples::High(planes) => SharedFrame::High(planes.shared()),
        }
    }

    /// Makes every row final.
    pub(crate) fn finish(self) -> SharedFrame {
        match self {
            Samples::Eight(planes) => SharedFrame::Eight(planes.finish()),
            Samples::High(planes) => SharedFrame::High(planes.finish()),
        }
    }

    /// The bytes of one row of every plane of a frame of `hdr`, upscaled when
    /// that makes them longer.
    pub(crate) fn row_bytes(seq: &SequenceHeader, hdr: &FrameHeader) -> u64 {
        let w = (u64::from(hdr.size.mi_cols) * MI_SIZE as u64)
            .max(u64::from(hdr.size.upscaled_width))
            .next_multiple_of(64);
        let c = &seq.color;
        let chroma = if c.num_planes() > 1 {
            2 * (w >> u8::from(c.subsampling_x))
        } else {
            0
        };
        (w + chroma) * if c.bit_depth == 8 { 1 } else { 2 }
    }

    /// The bytes of the samples [`Samples::new`] allocates for a frame of
    /// `hdr`, or of the upscaled frame the in-loop filters make of them
    /// when that is larger.
    pub(crate) fn bytes_for(seq: &SequenceHeader, hdr: &FrameHeader) -> u64 {
        let side = |mi: u32| (u64::from(mi) * MI_SIZE as u64).next_multiple_of(64);
        let w = side(hdr.size.mi_cols).max(u64::from(hdr.size.upscaled_width).next_multiple_of(64));
        let h = side(hdr.size.mi_rows);
        let c = &seq.color;
        let chroma = if c.num_planes() > 1 {
            2 * (w >> u8::from(c.subsampling_x)) * (h >> u8::from(c.subsampling_y))
        } else {
            0
        };
        (w * h + chroma) * if c.bit_depth == 8 { 1 } else { 2 }
    }

    #[cfg(test)]
    pub(crate) fn new(seq: &SequenceHeader, hdr: &FrameHeader) -> Result<Samples> {
        Samples::renewed(None, seq, hdr)
    }

    /// The samples of a frame of `hdr`'s size in `seq`'s format, all 0, in
    /// the memory of `idle` where that is of the same size and format and
    /// nothing reads it, or `Error::Limit(LimitKind::Memory)` when they cannot
    /// be allocated.
    pub(crate) fn renewed(
        idle: Option<SharedFrame>,
        seq: &SequenceHeader,
        hdr: &FrameHeader,
    ) -> Result<Samples> {
        let align = |mi: u32| {
            (mi as usize)
                .checked_mul(MI_SIZE)
                .and_then(|n| n.checked_next_multiple_of(64))
                .ok_or(Error::Limit(LimitKind::Memory))
        };
        let (w, h) = (align(hdr.size.mi_cols)?, align(hdr.size.mi_rows)?);
        let c = &seq.color;
        let chroma = if c.num_planes() > 1 {
            (
                w >> u8::from(c.subsampling_x),
                h >> u8::from(c.subsampling_y),
            )
        } else {
            (0, 0)
        };
        let sizes = [(w, h), chroma, chroma];
        if c.bit_depth == 8 {
            Planes::<u8>::zeroed(idle, sizes)
        } else {
            Planes::<u16>::zeroed(idle, sizes)
        }
    }
}

#[cfg(test)]
mod whole_frames {
    use super::*;

    impl<P: Pixel> Planes<P> {
        /// `plane` to write, none of whose rows is final.
        pub(crate) fn plane_mut(&mut self, plane: usize) -> Option<PlaneMut<'_, P>> {
            self.open(plane)
                .filter(|(_, first)| *first == 0)
                .map(|(view, _)| view)
        }

        pub(crate) fn bytes(&self) -> u64 {
            self.shared().bytes()
        }

        fn samples(&self) -> [&[P]; 3] {
            self.data.each_ref().map(SampleWriter::all)
        }
    }

    /// The samples alone: no row of the copy is final.
    impl<P: Pixel> Clone for Planes<P> {
        fn clone(&self) -> Self {
            let mut copy = Planes::new(self.sizes()).unwrap();
            for (to, from) in copy.data.iter_mut().zip(self.samples()) {
                to.open().copy_from_slice(from);
            }
            copy
        }
    }

    impl<P: Pixel> PartialEq for Planes<P> {
        fn eq(&self, other: &Self) -> bool {
            self.sizes() == other.sizes() && self.samples() == other.samples()
        }
    }

    impl Clone for Samples {
        fn clone(&self) -> Self {
            match self {
                Samples::Eight(planes) => Samples::Eight(planes.clone()),
                Samples::High(planes) => Samples::High(planes.clone()),
            }
        }
    }

    impl PartialEq for Samples {
        fn eq(&self, other: &Self) -> bool {
            match (self, other) {
                (Samples::Eight(a), Samples::Eight(b)) => a == b,
                (Samples::High(a), Samples::High(b)) => a == b,
                _ => false,
            }
        }
    }

    impl Samples {
        pub(crate) fn bytes(&self) -> u64 {
            self.shared().bytes()
        }

        pub(crate) fn sizes(&self) -> [(usize, usize); 3] {
            match self {
                Samples::Eight(planes) => planes.sizes(),
                Samples::High(planes) => planes.sizes(),
            }
        }
    }
}

/// The error of a record that does not hold what its blocks need, which no
/// stream gives.
const RECORD_ERROR: Error = Error::Invalid("a parsed superblock is short of data");

/// `BlockDecoded[ plane ][ y ][ x ]` for y and x from -1 to 32, in bit
/// `x + 1` of `[ plane ][ y + 1 ]`.
#[derive(Clone, Debug)]
pub(crate) struct BlockDecoded([[u64; 34]; 3]);

impl Default for BlockDecoded {
    fn default() -> Self {
        BlockDecoded([[0; 34]; 3])
    }
}

impl BlockDecoded {
    fn get(&self, plane: usize, y: isize, x: isize) -> bool {
        let row = usize::try_from(y + 1)
            .ok()
            .and_then(|y| self.0.get(plane)?.get(y));
        let bit = u32::try_from(x + 1).ok();
        row.zip(bit)
            .and_then(|(row, bit)| row.checked_shr(bit))
            .is_some_and(|bits| bits & 1 == 1)
    }

    /// Sets the entries of `rows` and `cols`, which start at 0 or later.
    fn set(&mut self, plane: usize, rows: Range<usize>, cols: Range<usize>) {
        let bits = low_bits(cols.end + 1) & !low_bits(cols.start + 1);
        if let Some(rows) = self
            .0
            .get_mut(plane)
            .and_then(|p| p.get_mut(rows.start + 1..rows.end + 1))
        {
            rows.iter_mut().for_each(|row| *row |= bits);
        }
    }

    /// `clear_block_decoded_flags( )` (5.11.3) for `plane`, whose
    /// superblock has `rows` rows of 4x4 blocks and whose tile has
    /// `sb_height4` by `sb_width4` from the superblock's first on.
    fn clear(&mut self, plane: usize, rows: usize, (sb_height4, sb_width4): (usize, usize)) {
        let Some(plane) = self.0.get_mut(plane) else {
            return;
        };
        for (i, row) in plane.iter_mut().take(rows + 2).enumerate() {
            *row = if i == 0 {
                low_bits(1 + sb_width4)
            } else {
                u64::from(i <= sb_height4.min(rows))
            };
        }
    }
}

/// The lowest `n` bits set.
fn low_bits(n: usize) -> u64 {
    1u64.checked_shl(n as u32).map_or(u64::MAX, |bit| bit - 1)
}

/// A transform block's place: the arguments of `transform_block( )`
/// (5.11.35) with its `startX` and `startY`.
#[derive(Clone, Copy, Debug)]
pub(crate) struct Placed {
    pub(crate) plane: usize,
    pub(crate) start_x: usize,
    pub(crate) start_y: usize,
    pub(crate) tx_sz: usize,
    /// `x` and `y`: the position in 4x4 units in the block.
    pub(crate) x: usize,
    pub(crate) y: usize,
}

/// What reconstruction keeps between blocks, and the buffers it reuses.
pub(crate) struct Scratch {
    /// `BlockDecoded` of the current superblock, with its border.
    block_decoded: BlockDecoded,
    /// `MaxLumaW` and `MaxLumaH`.
    max_luma: (usize, usize),
    /// `Dequant` while a transform block is reconstructed, and zeros between
    /// transform blocks.
    dequant: Vec<i32>,
    /// `preds` of the inter prediction process (7.11.3.1). What an earlier
    /// prediction left has no meaning.
    pub(crate) preds: [Vec<i16>; 2],
    /// `Mask` of the inter prediction process (7.11.3.1), its rows
    /// `mask_stride` weights apart.
    pub(crate) mask: Vec<u8>,
    pub(crate) mask_stride: usize,
    /// `LocalWarpParams` of the block being predicted when `LocalValid` is
    /// 1.
    pub(crate) local_warp: Option<[i64; 6]>,
    /// What is final of each reference, from `LAST_FRAME` on.
    pub(crate) views: Vec<View>,
}

/// The coefficients of the largest transform block.
const DEQUANT_LEN: usize = 32 * 32;

impl Scratch {
    /// The samples of the largest block that a frame of `hdr` predicts from
    /// samples of a frame: none when it has no such block.
    fn block_len(seq: &SequenceHeader, hdr: &FrameHeader) -> usize {
        if hdr.frame_type.is_intra() && !hdr.allow_intrabc {
            0
        } else if seq.use_128x128_superblock {
            128 * 128
        } else {
            64 * 64
        }
    }

    /// The buffers for the blocks of a frame of `hdr`.
    pub(crate) fn new(seq: &SequenceHeader, hdr: &FrameHeader) -> Self {
        let len = Scratch::block_len(seq, hdr);
        Scratch {
            block_decoded: BlockDecoded::default(),
            max_luma: (0, 0),
            dequant: vec![0; DEQUANT_LEN],
            preds: [vec![0; len], vec![0; len]],
            mask: vec![0; len],
            mask_stride: 0,
            local_warp: None,
            views: Vec::new(),
        }
    }
}

/// The reconstruction of a tile's superblocks: the frame's samples, and
/// what it reads of the frame's headers, blocks and references.
pub(crate) struct Reconstruction<'a> {
    pub(crate) seq: &'a SequenceHeader,
    pub(crate) hdr: &'a FrameHeader,
    pub(crate) blocks: &'a TileBlocks,
    /// The earlier frames this frame reads.
    pub(crate) refs: &'a FrameReferences,
    pub(crate) mi_row_end: usize,
    pub(crate) mi_col_end: usize,
    pub(crate) mi_rows: usize,
    pub(crate) mi_cols: usize,
    pub(crate) num_planes: usize,
    pub(crate) sub_x: usize,
    pub(crate) sub_y: usize,
    /// `CurrFrame`.
    pub(crate) samples: &'a mut Samples,
    pub(crate) scratch: &'a mut Scratch,
}

impl Scratch {
    /// The bytes of [`Scratch::new`], and of the views of the references.
    pub(crate) fn bytes_for(seq: &SequenceHeader, hdr: &FrameHeader) -> u64 {
        let block = Scratch::block_len(seq, hdr) * (2 * size_of::<i16>() + 1);
        (DEQUANT_LEN * size_of::<i32>() + block + NUM_REF_FRAMES * size_of::<View>()) as u64
    }

    /// The bytes the buffers take.
    #[cfg(test)]
    pub(crate) fn bytes(&self) -> usize {
        let preds: usize = self.preds.iter().map(|p| size_of_val(&p[..])).sum();
        size_of_val(&self.dequant[..]) + preds + self.mask.len()
    }

    /// Whether the buffers are those of a frame of `hdr`.
    pub(crate) fn is_for(&self, seq: &SequenceHeader, hdr: &FrameHeader) -> bool {
        self.mask.len() == Scratch::block_len(seq, hdr)
    }

    /// Reads the references `refs` from now on.
    pub(crate) fn start_frame(&mut self, refs: &FrameReferences) {
        self.end_frame();
        self.views
            .extend(refs.refs.iter().map(|r| View::new(&r.stored)));
    }

    /// Lets go of the references.
    pub(crate) fn end_frame(&mut self) {
        self.views.clear();
    }
}

impl<'a> Reconstruction<'a> {
    /// The reconstruction of superblocks of the tile that `blocks` holds and
    /// that ends at the 4x4 row and column of `ends`.
    pub(crate) fn new(
        (seq, hdr): (&'a SequenceHeader, &'a FrameHeader),
        blocks: &'a TileBlocks,
        refs: &'a FrameReferences,
        ends: (usize, usize),
        samples: &'a mut Samples,
        scratch: &'a mut Scratch,
    ) -> Self {
        Reconstruction {
            seq,
            hdr,
            blocks,
            refs,
            mi_row_end: ends.0,
            mi_col_end: ends.1,
            mi_rows: hdr.size.mi_rows as usize,
            mi_cols: hdr.size.mi_cols as usize,
            num_planes: seq.color.num_planes(),
            sub_x: usize::from(seq.color.subsampling_x),
            sub_y: usize::from(seq.color.subsampling_y),
            samples,
            scratch,
        }
    }

    /// Predicts and reconstructs the blocks of the superblock at the 4x4
    /// position `(r, c)`.
    pub(crate) fn superblock(
        &mut self,
        (r, c): (usize, usize),
        parsed: Superblock<'_>,
    ) -> Result<()> {
        self.clear_block_decoded_flags(r, c, self.sb_mask() + 1);
        let (mut transforms, mut levels) = (parsed.transforms, parsed.levels);
        for parsed_block in parsed.blocks {
            let b = &parsed_block.block;
            self.compute_prediction(b)?;
            let (own, rest) = transforms
                .split_at_checked(parsed_block.transforms)
                .ok_or(RECORD_ERROR)?;
            transforms = rest;
            for t in own {
                let (own, rest) = levels
                    .split_at_checked(usize::from(t.levels))
                    .ok_or(RECORD_ERROR)?;
                levels = rest;
                let maps = parsed_block
                    .color_maps
                    .map(|start| parsed.color_maps.get(start..).unwrap_or_default());
                self.transform_block(b, t, own, maps)?;
            }
        }
        debug_assert!(transforms.is_empty() && levels.is_empty());
        Ok(())
    }

    /// `transform_block( )` (5.11.35) after its syntax: the palette or intra
    /// prediction of an intra block, and the reconstruction of the
    /// coefficients `levels`.
    fn transform_block(
        &mut self,
        b: &Block,
        t: &ParsedTransform,
        levels: &[Level],
        color_maps: [&[u8]; 2],
    ) -> Result<()> {
        let plane = usize::from(t.plane);
        let p = Placed {
            plane,
            start_x: t.start_x as usize,
            start_y: t.start_y as usize,
            tx_sz: usize::from(t.tx_sz),
            x: usize::from(t.x),
            y: usize::from(t.y),
        };
        if !b.is_inter {
            if at(&b.palette, usize::from(plane > 0)).size > 0 {
                self.predict_palette(b, p, color_maps)?;
            } else {
                self.predict_intra(b, p)?;
            }
            if plane == 0 {
                self.scratch.max_luma = (
                    p.start_x + usize::from(at(&TX_WIDTH, p.tx_sz)),
                    p.start_y + usize::from(at(&TX_HEIGHT, p.tx_sz)),
                );
            }
        }
        if !levels.is_empty() {
            self.reconstruct(b, p, usize::from(t.plane_tx_type), levels)?;
        }
        self.set_block_decoded(p);
        Ok(())
    }

    /// `subsampling_x` and `subsampling_y` for a chroma plane, 0 for luma.
    pub(crate) fn subsampling(&self, plane: usize) -> (usize, usize) {
        if plane > 0 {
            (self.sub_x, self.sub_y)
        } else {
            (0, 0)
        }
    }

    /// `clear_block_decoded_flags( r, c, sbSize4 )` (5.11.3).
    pub(crate) fn clear_block_decoded_flags(&mut self, r: usize, c: usize, sb_size4: usize) {
        for plane in 0..self.num_planes {
            let (sub_x, sub_y) = self.subsampling(plane);
            let left = (
                self.mi_row_end.saturating_sub(r) >> sub_y,
                self.mi_col_end.saturating_sub(c) >> sub_x,
            );
            self.scratch
                .block_decoded
                .clear(plane, sb_size4 >> sub_y, left);
        }
    }

    /// The superblock mask of `transform_block( )`: `sbMask`.
    fn sb_mask(&self) -> usize {
        if self.seq.use_128x128_superblock {
            31
        } else {
            15
        }
    }

    /// The transform block's `subBlockMiRow >> subY` and `subBlockMiCol >>
    /// subX`, and its `stepX` and `stepY`.
    fn sub_block(&self, p: Placed) -> (isize, isize, isize, isize) {
        let (sub_x, sub_y) = self.subsampling(p.plane);
        let row = (p.start_y << sub_y) >> 2;
        let col = (p.start_x << sub_x) >> 2;
        let mask = self.sb_mask();
        (
            ((row & mask) >> sub_y) as isize,
            ((col & mask) >> sub_x) as isize,
            (usize::from(at(&TX_WIDTH, p.tx_sz)) >> 2) as isize,
            (usize::from(at(&TX_HEIGHT, p.tx_sz)) >> 2) as isize,
        )
    }

    /// The `BlockDecoded` loop at the end of `transform_block( )`.
    pub(crate) fn set_block_decoded(&mut self, p: Placed) {
        let (row, col, step_x, step_y) = self.sub_block(p);
        let (row, col) = (row as usize, col as usize);
        let (rows, cols) = (row..row + step_y as usize, col..col + step_x as usize);
        self.scratch.block_decoded.set(p.plane, rows, cols);
    }

    /// `is_smooth( row, col, plane )` (7.11.2.8).
    fn is_smooth(&self, row: usize, col: usize, plane: usize) -> bool {
        let mi = self.blocks.mi(row, col);
        let mode = if plane == 0 {
            mi.y_mode
        } else if i32::from(mi.ref_frame[0]) > INTRA_FRAME as i32 {
            return false;
        } else {
            self.blocks.uv_mode(row, col)
        };
        (SMOOTH_PRED..=SMOOTH_H_PRED).contains(&usize::from(mode))
    }

    /// The intra filter type process (7.11.2.8): `get_filter_type( plane )`.
    fn filter_type(&self, b: &Block, plane: usize) -> bool {
        let (sub_x, sub_y) = (self.sub_x == 1, self.sub_y == 1);
        let (avail_u, avail_l) = if plane == 0 {
            (b.avail_u, b.avail_l)
        } else {
            (b.avail_u_chroma, b.avail_l_chroma)
        };
        let above = avail_u.then(|| {
            let (mut r, mut c) = (b.mi_row.checked_sub(1), Some(b.mi_col));
            if plane > 0 {
                if sub_x && b.mi_col & 1 == 0 {
                    c = c.map(|c| c + 1);
                }
                if sub_y && b.mi_row & 1 == 1 {
                    r = r.and_then(|r| r.checked_sub(1));
                }
            }
            r.zip(c).is_some_and(|(r, c)| self.is_smooth(r, c, plane))
        });
        let left = avail_l.then(|| {
            let (mut r, mut c) = (Some(b.mi_row), b.mi_col.checked_sub(1));
            if plane > 0 {
                if sub_x && b.mi_col & 1 == 1 {
                    c = c.and_then(|c| c.checked_sub(1));
                }
                if sub_y && b.mi_row & 1 == 0 {
                    r = r.map(|r| r + 1);
                }
            }
            r.zip(c).is_some_and(|(r, c)| self.is_smooth(r, c, plane))
        });
        above == Some(true) || left == Some(true)
    }

    /// The prediction of `transform_block( )` (5.11.35) for an intra block
    /// without a palette: `predict_intra( )` (7.11.2), then for chroma from
    /// luma `predict_chroma_from_luma( )` (7.11.5).
    pub(crate) fn predict_intra(&mut self, b: &Block, p: Placed) -> Result<()> {
        let plane = p.plane;
        let (sub_x, sub_y) = self.subsampling(plane);
        let (row, col, step_x, step_y) = self.sub_block(p);
        let (avail_u, avail_l) = if plane == 0 {
            (b.avail_u, b.avail_l)
        } else {
            (b.avail_u_chroma, b.avail_l_chroma)
        };
        let is_cfl = plane > 0 && b.uv_mode == UV_CFL_PRED;
        let mode = if plane == 0 {
            b.y_mode
        } else if is_cfl {
            DC_PRED
        } else {
            b.uv_mode
        };
        let angle_delta = if plane == 0 {
            b.angle_delta_y
        } else {
            b.angle_delta_uv
        };
        let intra_mode = if plane == 0 && b.use_filter_intra {
            IntraMode::Filter(b.filter_intra_mode as u8)
        } else {
            match mode {
                DC_PRED => IntraMode::Dc,
                V_PRED..=D67_PRED => IntraMode::Directional(
                    i32::from(at(&MODE_TO_ANGLE, mode)) + angle_delta * ANGLE_STEP as i32,
                ),
                SMOOTH_PRED => IntraMode::Smooth,
                SMOOTH_V_PRED => IntraMode::SmoothV,
                SMOOTH_H_PRED => IntraMode::SmoothH,
                PAETH_PRED => IntraMode::Paeth,
                _ => return Err(Error::Invalid("an intra block's mode is out of range")),
            }
        };
        let intra = Intra {
            x: p.start_x,
            y: p.start_y,
            log2w: u32::from(at(&TX_WIDTH_LOG2, p.tx_sz)),
            log2h: u32::from(at(&TX_HEIGHT_LOG2, p.tx_sz)),
            have_left: avail_l || p.x > 0,
            have_above: avail_u || p.y > 0,
            have_above_right: self.scratch.block_decoded.get(plane, row - 1, col + step_x),
            have_below_left: self.scratch.block_decoded.get(plane, row + step_y, col - 1),
            max_x: ((self.mi_cols * MI_SIZE) >> sub_x).saturating_sub(1),
            max_y: ((self.mi_rows * MI_SIZE) >> sub_y).saturating_sub(1),
            mode: intra_mode,
            edge_filter: self
                .seq
                .enable_intra_edge_filter
                .then(|| self.filter_type(b, plane)),
        };
        let cfl = is_cfl.then_some(Cfl {
            x: p.start_x,
            y: p.start_y,
            log2w: intra.log2w,
            log2h: intra.log2h,
            sub_x: sub_x == 1,
            sub_y: sub_y == 1,
            max_luma_w: self.scratch.max_luma.0,
            max_luma_h: self.scratch.max_luma.1,
            alpha: if plane == 1 {
                b.cfl_alpha_u
            } else {
                b.cfl_alpha_v
            },
        });
        let bit_depth = self.bit_depth()?;
        let done = match &mut *self.samples {
            Samples::Eight(planes) => predict(planes, plane, &intra, cfl.as_ref(), bit_depth),
            Samples::High(planes) => predict(planes, plane, &intra, cfl.as_ref(), bit_depth),
        };
        done.ok_or(Error::Invalid(
            "an intra prediction reads or writes samples outside the frame",
        ))
    }

    /// The intra prediction of an inter-intra block in `compute_prediction(
    /// )` (5.11.33): `predict_intra( )` (7.11.2) of the whole block in
    /// `plane`, `w` by `h` 4x4 blocks of the plane at `(x, y)`, by the intra
    /// mode `interintra_mode` names, into `CurrFrame`.
    pub(crate) fn predict_inter_intra_intra(
        &mut self,
        b: &Block,
        plane: usize,
        (x, y): (usize, usize),
        (w, h): (usize, usize),
    ) -> Result<()> {
        let (sub_x, sub_y) = self.subsampling(plane);
        let mask = self.sb_mask();
        let row = ((b.mi_row & mask) >> sub_y) as isize;
        let col = ((b.mi_col & mask) >> sub_x) as isize;
        let (avail_u, avail_l) = if plane == 0 {
            (b.avail_u, b.avail_l)
        } else {
            (b.avail_u_chroma, b.avail_l_chroma)
        };
        let mode = match b.interintra_mode {
            II_DC_PRED => IntraMode::Dc,
            II_V_PRED => IntraMode::Directional(i32::from(at(&MODE_TO_ANGLE, V_PRED))),
            II_H_PRED => IntraMode::Directional(i32::from(at(&MODE_TO_ANGLE, H_PRED))),
            II_SMOOTH_PRED => IntraMode::Smooth,
            _ => return Err(Error::Invalid("an interintra_mode is out of range")),
        };
        let intra = Intra {
            x,
            y,
            log2w: (w * 4).trailing_zeros(),
            log2h: (h * 4).trailing_zeros(),
            have_left: avail_l,
            have_above: avail_u,
            have_above_right: self
                .scratch
                .block_decoded
                .get(plane, row - 1, col + w as isize),
            have_below_left: self
                .scratch
                .block_decoded
                .get(plane, row + h as isize, col - 1),
            max_x: ((self.mi_cols * MI_SIZE) >> sub_x).saturating_sub(1),
            max_y: ((self.mi_rows * MI_SIZE) >> sub_y).saturating_sub(1),
            mode,
            edge_filter: self
                .seq
                .enable_intra_edge_filter
                .then(|| self.filter_type(b, plane)),
        };
        let bit_depth = self.bit_depth()?;
        let done = match &mut *self.samples {
            Samples::Eight(planes) => predict(planes, plane, &intra, None, bit_depth),
            Samples::High(planes) => predict(planes, plane, &intra, None, bit_depth),
        };
        done.ok_or(Error::Invalid(
            "an inter-intra block's intra prediction writes outside the frame",
        ))
    }

    /// `predict_palette( plane, startX, startY, x, y, txSz )` (7.11.4).
    fn predict_palette(&mut self, b: &Block, p: Placed, color_maps: [&[u8]; 2]) -> Result<()> {
        let (w, h) = (
            usize::from(at(&TX_WIDTH, p.tx_sz)),
            usize::from(at(&TX_HEIGHT, p.tx_sz)),
        );
        let bit_depth = self.bit_depth()?;
        let (palette, map) = match p.plane {
            0 => (b.palette[0].colors(), color_maps[0]),
            1 => (b.palette[1].colors(), color_maps[1]),
            _ => (
                b.palette_colors_v
                    .get(..usize::from(b.palette[1].size))
                    .unwrap_or_default(),
                color_maps[1],
            ),
        };
        #[cfg(test)]
        crate::tile::tests::coverage::palette();
        let (stride, _) = color_map_size(b.mi_size, self.subsampling(p.plane));
        let start = (p.y * 4) * stride + p.x * 4;
        let map = map.get(start..).unwrap_or_default();
        let (x, y) = (p.start_x, p.start_y);
        let done = match &mut *self.samples {
            Samples::Eight(planes) => planes.open(p.plane).and_then(|(mut plane, first)| {
                let y = y.checked_sub(first)?;
                predict_palette(&mut plane, x, y, w, h, palette, map, stride, bit_depth)
            }),
            Samples::High(planes) => planes.open(p.plane).and_then(|(mut plane, first)| {
                let y = y.checked_sub(first)?;
                predict_palette(&mut plane, x, y, w, h, palette, map, stride, bit_depth)
            }),
        };
        done.ok_or(Error::Invalid(
            "a palette prediction writes outside the frame or reads past its palette",
        ))
    }

    pub(crate) fn bit_depth(&self) -> Result<BitDepth> {
        BitDepth::from_bits(self.seq.color.bit_depth)
            .ok_or(Error::Invalid("a bit depth other than 8, 10 and 12"))
    }

    /// `reconstruct( plane, x, y, txSz )` (7.12.3) of the coefficients in
    /// `levels`, whose transform type is `plane_tx_type`.
    fn reconstruct(
        &mut self,
        b: &Block,
        p: Placed,
        plane_tx_type: usize,
        levels: &[Level],
    ) -> Result<()> {
        let plane = p.plane;
        let tx_sz = p.tx_sz;
        let dq_shift = dq_shift(tx_sz);
        let bit_depth = self.bit_depth()?;
        let depth = usize::from(self.seq.color.bit_depth - 8) >> 1;
        let q = &self.hdr.quantization;
        let qindex = b.qindex;
        let (dc_delta, ac_delta) = match plane {
            0 => (q.delta_q_y_dc, 0),
            1 => (q.delta_q_u_dc, q.delta_q_u_ac),
            _ => (q.delta_q_v_dc, q.delta_q_v_ac),
        };
        let lookup = |table: &[[u16; 256]; 3], delta: i8| {
            i64::from(at2(
                table,
                depth,
                (qindex + i32::from(delta)).clamp(0, 255) as usize,
            ))
        };
        let dc_quant = lookup(&DC_QLOOKUP, dc_delta);
        let ac_quant = lookup(&AC_QLOOKUP, ac_delta);
        let qm_level = usize::from(at2(&self.hdr.seg_qm_level, plane, b.segment_id));
        let matrix = (q.using_qmatrix && plane_tx_type < IDTX && qm_level < 15)
            .then(|| {
                QUANTIZER_MATRIX
                    .get(qm_level)
                    .and_then(|m| m.get(usize::from(plane > 0)))
            })
            .flatten();
        let qm_offset = usize::from(at(&QM_OFFSET, tx_sz));
        let limit = 1i64 << (7 + self.seq.color.bit_depth);
        debug_assert!(self.scratch.dequant.iter().all(|&d| d == 0));
        for level in levels {
            let k = level.position();
            let q = if k == 0 { dc_quant } else { ac_quant };
            let q2 = match matrix {
                Some(m) => (q * i64::from(at(m, qm_offset + k)) + 16) >> 5,
                None => q,
            };
            if let Some(d) = self.scratch.dequant.get_mut(k) {
                *d = dequantized(*level, q2, dq_shift, limit);
            }
        }
        #[cfg(test)]
        crate::tile::tests::coverage::transform(b.is_inter, plane_tx_type);
        let tx_size = TxSize::from_value(tx_sz);
        let tx_type = TxType::from_value(plane_tx_type);
        let (Some(tx_size), Some(tx_type)) = (tx_size, tx_type) else {
            return Err(Error::Invalid("a transform size or type is out of range"));
        };
        let at = (p.start_x, p.start_y);
        let lossless = b.lossless;
        let dequant = &self.scratch.dequant;
        let done = match &mut *self.samples {
            Samples::Eight(planes) => planes.open(plane).and_then(|(mut plane, first)| {
                let y = at.1.checked_sub(first)?;
                inverse_transform_add(
                    &mut plane, at.0, y, tx_size, tx_type, lossless, dequant, bit_depth,
                )
            }),
            Samples::High(planes) => planes.open(plane).and_then(|(mut plane, first)| {
                let y = at.1.checked_sub(first)?;
                inverse_transform_add(
                    &mut plane, at.0, y, tx_size, tx_type, lossless, dequant, bit_depth,
                )
            }),
        };
        for level in levels {
            if let Some(d) = self.scratch.dequant.get_mut(level.position()) {
                *d = 0;
            }
        }
        done.ok_or(Error::Invalid(
            "a transform block is outside the frame or of a type its size does not have",
        ))
    }
}

/// The motion vector scaling process (7.11.3.3) of a frame of `(FrameWidth,
/// FrameHeight)` samples from a reference of `(RefUpscaledWidth[ refIdx ],
/// RefFrameHeight[ refIdx ])`, for the plane with subsampling `(subX, subY)`,
/// at `(x, y)`, with the motion vector `mv`: `(startX, startY, stepX,
/// stepY)`.
pub(crate) fn motion_vector_scaling(
    (frame_width, frame_height): (i64, i64),
    (ref_width, ref_height): (i64, i64),
    (sub_x, sub_y): (usize, usize),
    (x, y): (usize, usize),
    mv: Mv,
) -> (i64, i64, i64, i64) {
    let x_scale = ((ref_width << REF_SCALE_SHIFT) + frame_width / 2) / frame_width.max(1);
    let y_scale = ((ref_height << REF_SCALE_SHIFT) + frame_height / 2) / frame_height.max(1);
    let half_sample = 1i64 << (SUBPEL_BITS - 1);
    let orig_x = ((x as i64) << SUBPEL_BITS) + ((2 * i64::from(mv[1])) >> sub_x) + half_sample;
    let orig_y = ((y as i64) << SUBPEL_BITS) + ((2 * i64::from(mv[0])) >> sub_y) + half_sample;
    let base_x = orig_x * x_scale - (half_sample << REF_SCALE_SHIFT);
    let base_y = orig_y * y_scale - (half_sample << REF_SCALE_SHIFT);
    let off = (1i64 << (SCALE_SUBPEL_BITS - SUBPEL_BITS)) / 2;
    let shift = (REF_SCALE_SHIFT + SUBPEL_BITS - SCALE_SUBPEL_BITS) as u32;
    let step_shift = (REF_SCALE_SHIFT - SCALE_SUBPEL_BITS) as u32;
    (
        round2_signed(base_x, shift) + off,
        round2_signed(base_y, shift) + off,
        round2_signed(x_scale, step_shift),
        round2_signed(y_scale, step_shift),
    )
}

/// `Round2Signed( x, n )` (4.7), `n` above 0.
fn round2_signed(x: i64, n: u32) -> i64 {
    let round2 = |x: i64| (x + (1 << (n - 1))) >> n;
    if x >= 0 { round2(x) } else { -round2(-x) }
}

/// Predicts the block `block` describes from `plane` of `planes` into the
/// same plane at `(x, y)`, up to the plane's edges, by way of `pred`.
pub(crate) fn inter<P: Pixel>(
    planes: &mut Planes<P>,
    plane: usize,
    x: usize,
    y: usize,
    block: &InterBlock,
    bit_depth: BitDepth,
    pred: &mut Vec<i16>,
) -> Option<()> {
    let w = block.w.min(planes.stride.get(plane)?.checked_sub(x)?);
    let h = block.h.min(planes.rows.get(plane)?.checked_sub(y)?);
    let pred = room(pred, block.w * block.h);
    let (width, height) = planes.size(plane)?;
    block_inter_prediction(&planes.plane(plane, width, height)?, block, bit_depth, pred)?;
    let (mut samples, first) = planes.open(plane)?;
    let y = y.checked_sub(first)?;
    write_prediction(&mut samples, x, y, w, h, pred, block.w, bit_depth)
}

/// The first `len` values of `pred`, which grows to hold them. They are what
/// an earlier prediction left there, for the caller to overwrite.
pub(crate) fn room(pred: &mut Vec<i16>, len: usize) -> &mut [i16] {
    if pred.len() < len {
        pred.resize(len, 0);
    }
    pred.get_mut(..len).unwrap_or_default()
}

/// Predicts one transform block of `plane` in `planes`.
fn predict<P: Pixel>(
    planes: &mut Planes<P>,
    plane: usize,
    intra: &Intra,
    cfl: Option<&Cfl>,
    bit_depth: BitDepth,
) -> Option<()> {
    let (mut samples, first) = planes.open(plane)?;
    let intra = Intra {
        y: intra.y.checked_sub(first)?,
        max_y: intra.max_y.checked_sub(first)?,
        ..*intra
    };
    predict_intra(&mut samples, &intra, bit_depth)?;
    if let Some(cfl) = cfl {
        let (mut chroma, first, luma) = planes.chroma_and_luma(plane, cfl.sub_y)?;
        let cfl = Cfl {
            y: cfl.y.checked_sub(first)?,
            max_luma_h: cfl.max_luma_h.checked_sub(first << u8::from(cfl.sub_y))?,
            ..*cfl
        };
        predict_cfl(&mut chroma, &luma, &cfl, bit_depth)?;
    }
    Some(())
}

/// `dqDenom` of a transform size (7.12.3) as a shift.
fn dq_shift(tx_sz: usize) -> u32 {
    match tx_sz {
        TX_32X32 | TX_16X32 | TX_32X16 | TX_16X64 | TX_64X16 => 1,
        TX_64X64 | TX_32X64 | TX_64X32 => 2,
        _ => 0,
    }
}

/// An entry of `Dequant` (7.12.3) from `level` and its `q2`, below `limit`
/// and not below `-limit`.
#[inline]
fn dequantized(level: Level, q2: i64, dq_shift: u32, limit: i64) -> i32 {
    let magnitude = ((i64::from(level.magnitude()) * q2) & 0xFF_FFFF) >> dq_shift;
    let dq2 = if level.is_negative() {
        -magnitude
    } else {
        magnitude
    };
    dq2.clamp(-limit, limit - 1) as i32
}

#[cfg(test)]
mod tests {
    use super::{BlockDecoded, Level, dequantized, dq_shift};
    use crate::tables::{TX_HEIGHT, TX_WIDTH};

    #[test]
    fn dequantization_by_hand() {
        for (tx_sz, (&w, &h)) in TX_WIDTH.iter().zip(&TX_HEIGHT).enumerate() {
            let area = u32::from(w) * u32::from(h);
            let want = u32::from(area > 256) + u32::from(area > 1024);
            assert_eq!(dq_shift(tx_sz), want, "{w}x{h}");
        }
        let value = |magnitude, negative, q2, shift, limit| {
            dequantized(Level::new(3, magnitude, negative), q2, shift, limit)
        };
        assert_eq!(value(3, false, 101, 0, 1 << 15), 303);
        assert_eq!(value(3, false, 101, 1, 1 << 15), 151);
        assert_eq!(value(3, true, 101, 1, 1 << 15), -151);
        assert_eq!(value(3, true, 101, 2, 1 << 15), -75);
        assert_eq!(value(1 << 19, false, 1 << 4, 2, 1 << 19), (1 << 19) - 1);
        assert_eq!(value(1 << 19, true, 1 << 4, 2, 1 << 19), -(1 << 19));
        assert_eq!(value((1 << 19) + 1, true, 1 << 5, 0, 1 << 15), -32);
        assert_eq!(value((1 << 19) + 1, true, 1 << 5, 2, 1 << 15), -8);
    }

    /// `clear_block_decoded_flags( )` (5.11.3) and the loop at the end of
    /// `transform_block( )` (5.11.35), flag by flag.
    #[test]
    fn the_decoded_flags_are_those_set_one_at_a_time() {
        let mut flags = BlockDecoded::default();
        for size in [
            (32, 32),
            (16, 32),
            (32, 16),
            (16, 16),
            (8, 16),
            (16, 8),
            (8, 8),
        ] {
            for left in [(0, 0), (1, 2), (5, 40), (40, 5), size, (100, 100)] {
                let (rows, cols) = (size.0 as isize, size.1 as isize);
                let (sb_height4, sb_width4) = (left.0 as isize, left.1 as isize);
                let at = |y: isize, x: isize| ((y + 1) * 34 + x + 1) as usize;
                let mut each = [false; 34 * 34];
                for y in -1..=rows {
                    for x in -1..=cols {
                        each[at(y, x)] = (y < 0 && x < sb_width4) || (x < 0 && y < sb_height4);
                    }
                }
                each[at(rows, -1)] = false;
                flags.clear(1, size.0, left);
                for (n, (step_y, step_x)) in
                    [(1, 1), (4, 2), (2, 8), (8, 8)].into_iter().enumerate()
                {
                    for y in -1..=rows {
                        for x in -1..=cols {
                            assert_eq!(
                                flags.get(1, y, x),
                                each[at(y, x)],
                                "{size:?} {left:?} {y} {x}"
                            );
                        }
                    }
                    let (row, col) = (size.0 - step_y, (size.1 - step_x) / (n + 1) / 8 * 8);
                    flags.set(1, row..row + step_y, col..col + step_x);
                    for y in row..row + step_y {
                        for x in col..col + step_x {
                            each[at(y as isize, x as isize)] = true;
                        }
                    }
                }
            }
        }
        assert!(!flags.get(0, -1, -1) && !flags.get(1, -2, 0) && !flags.get(1, 0, 90));
    }
}
