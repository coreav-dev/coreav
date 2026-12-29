//! Tile decoding (sections 5.11 and 6.10): the partition walk, each block's
//! mode info (with palettes and intra block copy; that of inter frames is
//! in `inter`), transform size and residual, the CDEF, delta and loop
//! restoration syntax, with the CDF selection of 8.3.2.

use std::ops::Range;

pub(crate) use crate::blocks::ModeInfo;
use crate::blocks::{FrameBlocks, LrUnit, TileBlocks};
use crate::cdf::{Cdfs, DEFAULT_INTRA_FRAME_Y_MODE_CDF};
use crate::error::{Error, LimitKind, Result};
use crate::filter::restoration_units;
use crate::frame::{FrameHeader, RestorationType, TxMode};
use crate::mv::{Mv, NONE};
use crate::palette::{ColorMap, MAP_SIZE, Palette, color_map_size};
use crate::parsed::{ParsedBlock, ParsedSuperblock, RecordCounts, Superblock, reserve};
use crate::recon::{Reconstruction, Samples, Scratch};
use crate::refs::FrameReferences;
use crate::sequence::SequenceHeader;
use crate::symbol::Symbols;
use crate::tables::{
    BILINEAR, BLOCK_4X4, BLOCK_8X8, BLOCK_64X64, BLOCK_128X128, BLOCK_INVALID, CFL_SIGN_NEG,
    CFL_SIGN_ZERO, D67_PRED, DC_PRED, DELTA_LF_SMALL, DELTA_Q_SMALL,
    FILTER_INTRA_MODE_TO_INTRA_DIR, FRAME_LF_COUNT, INTRA_FRAME, INTRA_MODE_CONTEXT,
    MAX_ANGLE_DELTA, MAX_LOOP_FILTER, MAX_TX_DEPTH, MAX_TX_SIZE_RECT, MAX_VARTX_DEPTH,
    MI_HEIGHT_LOG2, MI_SIZE, MI_WIDTH_LOG2, NUM_4X4_BLOCKS_HIGH, NUM_4X4_BLOCKS_WIDE,
    PARTITION_HORZ, PARTITION_HORZ_4, PARTITION_HORZ_A, PARTITION_HORZ_B, PARTITION_NONE,
    PARTITION_SPLIT, PARTITION_SUBSIZE, PARTITION_VERT, PARTITION_VERT_4, PARTITION_VERT_A,
    PARTITION_VERT_B, RESTORE_NONE, RESTORE_SGRPROJ, RESTORE_WIENER, SEG_LVL_SKIP, SGR_PARAMS,
    SGRPROJ_PARAMS_BITS, SGRPROJ_PRJ_BITS, SGRPROJ_PRJ_SUBEXP_K, SGRPROJ_XQD_MAX, SGRPROJ_XQD_MID,
    SGRPROJ_XQD_MIN, SPLIT_TX_SIZE, SUBSAMPLED_SIZE, SUPERRES_NUM, TX_4X4, TX_HEIGHT,
    TX_SIZE_SQR_UP, TX_SIZES, TX_SIZES_ALL, TX_WIDTH, UV_CFL_PRED, V_PRED, WIENER_TAPS_K,
    WIENER_TAPS_MAX, WIENER_TAPS_MID, WIENER_TAPS_MIN,
};

/// A vector of `len` copies of `value`, if `len` is known and the allocator
/// gives the memory.
pub(crate) fn filled<T: Clone>(len: Option<usize>, value: T) -> Result<Vec<T>> {
    let len = len.ok_or(Error::Limit(LimitKind::Memory))?;
    let mut values = Vec::new();
    values
        .try_reserve_exact(len)
        .map_err(|_| Error::Limit(LimitKind::Memory))?;
    values.resize(len, value);
    Ok(values)
}

/// `SEG_LVL_ALT_Q`.
const SEG_LVL_ALT_Q: usize = 0;

/// The entry of `table` at `i`. Every index the decoder computes is in
/// range; one that is not reads as 0.
pub(crate) fn at<T: Copy + Default>(table: &[T], i: usize) -> T {
    table.get(i).copied().unwrap_or_default()
}

/// The entry of `table` at `[i][j]`, as [`at`].
pub(crate) fn at2<T: Copy + Default, const N: usize>(table: &[[T; N]], i: usize, j: usize) -> T {
    table
        .get(i)
        .and_then(|row| row.get(j))
        .copied()
        .unwrap_or_default()
}

/// `Block_Width[ bSize ]`.
pub(crate) fn block_width(b_size: usize) -> usize {
    4 * usize::from(at(&NUM_4X4_BLOCKS_WIDE, b_size))
}

/// `Block_Height[ bSize ]`.
pub(crate) fn block_height(b_size: usize) -> usize {
    4 * usize::from(at(&NUM_4X4_BLOCKS_HIGH, b_size))
}

/// Reads a symbol with the CDF array `cdf`, which the CDF selection process
/// chose by contexts the decoder computes.
pub(crate) fn symbol<S: Symbols, const N: usize>(
    sd: &mut S,
    cdf: Option<&mut [u16; N]>,
) -> Result<usize> {
    cdf.map(|cdf| sd.read_symbol_of(cdf))
        .ok_or(Error::Invalid("a symbol's context is out of range"))
}

/// The variables the syntax of one block sets and its later syntax reads.
#[derive(Clone, Copy, Debug, Default)]
pub(crate) struct Block {
    pub(crate) mi_row: usize,
    pub(crate) mi_col: usize,
    pub(crate) mi_size: usize,
    pub(crate) has_chroma: bool,
    pub(crate) avail_u: bool,
    pub(crate) avail_l: bool,
    pub(crate) avail_u_chroma: bool,
    pub(crate) avail_l_chroma: bool,
    pub(crate) skip: bool,
    pub(crate) segment_id: usize,
    pub(crate) lossless: bool,
    /// `get_qindex( 0, segment_id )` (7.12.2).
    pub(crate) qindex: i32,
    pub(crate) y_mode: usize,
    pub(crate) uv_mode: usize,
    pub(crate) angle_delta_y: i32,
    pub(crate) angle_delta_uv: i32,
    pub(crate) cfl_alpha_u: i32,
    pub(crate) cfl_alpha_v: i32,
    pub(crate) use_filter_intra: bool,
    pub(crate) filter_intra_mode: usize,
    pub(crate) tx_size: usize,
    pub(crate) use_intrabc: bool,
    pub(crate) is_inter: bool,
    /// `RefFrame`.
    pub(crate) ref_frame: [i8; 2],
    /// `Mv`.
    pub(crate) mv: [Mv; 2],
    /// `PaletteSizeY` with `palette_colors_y`, and `PaletteSizeUV` with
    /// `palette_colors_u`.
    pub(crate) palette: [Palette; 2],
    /// `palette_colors_v`.
    pub(crate) palette_colors_v: [u16; 8],
    /// `skip_mode`.
    pub(crate) skip_mode: bool,
    /// `interp_filter`.
    pub(crate) interp_filter: [u8; 2],
    /// `motion_mode`.
    pub(crate) motion_mode: usize,
    /// `interintra`, `interintra_mode` and `wedge_interintra`.
    pub(crate) interintra: bool,
    pub(crate) interintra_mode: usize,
    pub(crate) wedge_interintra: bool,
    /// `compound_type`, `comp_group_idx` and `compound_idx`.
    pub(crate) compound_type: usize,
    pub(crate) comp_group_idx: u8,
    pub(crate) compound_idx: u8,
    /// `wedge_index`, `wedge_sign` and `mask_type`.
    pub(crate) wedge_index: usize,
    pub(crate) wedge_sign: usize,
    pub(crate) mask_type: usize,
    /// `NumSamples`, `NumSamplesScanned` and `CandList` of the find
    /// warp samples process (7.10.4).
    pub(crate) num_samples: usize,
    pub(crate) num_samples_scanned: usize,
    pub(crate) cand_list: [[i32; 4]; 8],
}

/// One tile being decoded: its symbols and CDF arrays, the frame's arrays,
/// and the contexts the specification keeps per tile.
pub(crate) struct Tile<'a, S> {
    pub(crate) sd: S,
    pub(crate) cdf: Box<Cdfs>,
    pub(crate) intra_frame_y_mode_cdf: [[[u16; 14]; 5]; 5],
    pub(crate) seq: &'a SequenceHeader,
    pub(crate) hdr: &'a FrameHeader,
    pub(crate) blocks: &'a mut TileBlocks,
    /// The earlier frames this frame reads.
    pub(crate) refs: &'a FrameReferences,
    pub(crate) mi_row_start: usize,
    pub(crate) mi_row_end: usize,
    pub(crate) mi_col_start: usize,
    pub(crate) mi_col_end: usize,
    pub(crate) mi_rows: usize,
    pub(crate) mi_cols: usize,
    pub(crate) num_planes: usize,
    pub(crate) sub_x: usize,
    pub(crate) sub_y: usize,
    /// `AboveLevelContext`, `AboveDcContext`, `LeftLevelContext` and
    /// `LeftDcContext`, per plane, indexed by the frame's 4x4 columns or
    /// rows of the plane.
    pub(crate) above_level: [Vec<u8>; 3],
    pub(crate) above_dc: [Vec<u8>; 3],
    pub(crate) left_level: [Vec<u8>; 3],
    pub(crate) left_dc: [Vec<u8>; 3],
    /// `AboveSegPredContext` and `LeftSegPredContext`.
    pub(crate) above_seg_pred: Vec<u8>,
    pub(crate) left_seg_pred: Vec<u8>,
    /// The levels in `Quant`, as `coeffs::both_limits` gives them, while a
    /// transform block's coefficients are read, in rows with a border of zeros
    /// (`coeffs::QUANT_SIZE`), and zeros between transform blocks.
    pub(crate) quant: Vec<u16>,
    /// What the superblocks being parsed leave for reconstruction.
    pub(crate) parsed: ParsedSuperblock,
    /// `TxTypes` of the block being decoded, indexed by its 4x4 rows and
    /// columns from `MiRow` and `MiCol`.
    pub(crate) tx_types: [[u8; 32]; 32],
    /// The palettes of the last block decoded over each 4x4 column and
    /// row of the frame, with `allow_screen_content_tools`.
    pub(crate) above_palette: Vec<[Palette; 2]>,
    pub(crate) left_palette: Vec<[Palette; 2]>,
    /// `ColorMapY` and `ColorMapUV` of the block being decoded.
    pub(crate) color_map_y: ColorMap,
    pub(crate) color_map_uv: ColorMap,
    pub(crate) read_deltas: bool,
    pub(crate) current_q_index: i32,
    delta_lf: [i32; FRAME_LF_COUNT],
    ref_lr_wiener: [[[i32; 3]; 2]; 3],
    ref_sgr_xqd: [[i32; 2]; 3],
}

/// The frame a tile is decoded into: the arrays its tiles write and read,
/// its samples, and what it reads from earlier frames.
pub(crate) struct TileFrame<'a> {
    pub(crate) blocks: &'a mut TileBlocks,
    pub(crate) samples: &'a mut Samples,
    /// The frame's CDF arrays, which each tile copies.
    pub(crate) cdfs: &'a Cdfs,
    pub(crate) refs: &'a FrameReferences,
}

/// The 4x4 rows and columns of a tile.
struct TileArea {
    rows: Range<usize>,
    cols: Range<usize>,
}

impl TileArea {
    fn new(hdr: &FrameHeader, tile_num: u32) -> TileArea {
        let t = &hdr.tile_info;
        let tile_cols = t.tile_cols.max(1);
        let span = |starts: &[u32], i: u32, end: u32| {
            let i = i as usize;
            at(starts, i) as usize..at(starts, i + 1).min(end) as usize
        };
        TileArea {
            rows: span(&t.mi_row_starts, tile_num / tile_cols, hdr.size.mi_rows),
            cols: span(&t.mi_col_starts, tile_num % tile_cols, hdr.size.mi_cols),
        }
    }
}

/// Decodes the tile `tile_num` from `sd`, which holds its bytes, and
/// reconstructs its blocks: `CurrentQIndex = base_q_idx`, then
/// `decode_tile( )` (5.11.2), with the tile's own copy of the frame's CDF
/// arrays. The caller runs the exit process. `frame.blocks` holds what
/// earlier tiles of the frame wrote and nothing else. Returns the symbols
/// and the tile's CDF arrays as decoding left them.
pub(crate) fn decode_tile<S: Symbols>(
    sd: S,
    seq: &SequenceHeader,
    hdr: &FrameHeader,
    frame: TileFrame<'_>,
    tile_num: u32,
) -> Result<(S, Box<Cdfs>)> {
    let TileFrame {
        blocks,
        samples,
        cdfs,
        refs,
    } = frame;
    let mut scratch = Scratch::new(seq, hdr);
    scratch.start_frame(refs);
    let mut tile = Tile::new(sd, seq, hdr, (blocks, cdfs, refs), tile_num)?;
    let counts = record_counts(seq, hdr, superblock_dims(seq, hdr));
    tile.parsed.reserve(counts)?;
    tile.superblocks(|tile, at| {
        let ends = (tile.mi_row_end, tile.mi_col_end);
        Reconstruction::new((seq, hdr), tile.blocks, refs, ends, samples, &mut scratch)
            .superblock(at, tile.parsed.superblock())?;
        tile.parsed.clear();
        Ok(())
    })?;
    debug_assert_eq!(tile.parsed.capacities(), counts);
    Ok((tile.sd, tile.cdf))
}

/// The most records an area of `rows` by `cols` 4x4 blocks of a frame of
/// `hdr` gives: blocks and transform blocks of 4x4 samples, a coefficient for
/// each sample of the transform blocks and, with palettes, two color index
/// maps.
fn record_counts(
    seq: &SequenceHeader,
    hdr: &FrameHeader,
    (rows, cols): (u64, u64),
) -> RecordCounts {
    let area = |rows: u64, cols: u64| {
        let c = &seq.color;
        let chroma = 2 * u64::from(!c.mono_chrome);
        let shift = u32::from(c.subsampling_x) + u32::from(c.subsampling_y);
        rows * cols + ((chroma * rows * cols) >> shift)
    };
    let samples = |mi: u64| (mi * MI_SIZE as u64).next_multiple_of(64);
    RecordCounts {
        blocks: rows * cols,
        transforms: area(rows, cols),
        levels: area(samples(rows), samples(cols)),
        color_maps: if hdr.allow_screen_content_tools {
            2 * samples(rows) * samples(cols)
        } else {
            0
        },
    }
}

/// The 4x4 rows and columns of the largest superblock of a frame of `hdr`.
fn superblock_dims(seq: &SequenceHeader, hdr: &FrameHeader) -> (u64, u64) {
    let side = if seq.use_128x128_superblock { 32 } else { 16 };
    (
        u64::from(hdr.size.mi_rows.min(side)),
        u64::from(hdr.size.mi_cols.min(side)),
    )
}

/// The bytes that [`decode_tile`] takes for the records of a superblock.
pub(crate) fn superblock_bytes(seq: &SequenceHeader, hdr: &FrameHeader) -> u64 {
    record_counts(seq, hdr, superblock_dims(seq, hdr)).bytes()
}

/// The most bytes that parsing a tile of a frame of `hdr` takes beside the
/// frame's arrays, the CDF arrays and the records: what [`Tile::new`]
/// allocates.
pub(crate) fn context_bytes(hdr: &FrameHeader) -> u64 {
    let (rows, cols) = (u64::from(hdr.size.mi_rows), u64::from(hdr.size.mi_cols));
    let palettes = if hdr.allow_screen_content_tools {
        (rows + cols) * size_of::<[Palette; 2]>() as u64
    } else {
        0
    };
    7 * (rows + 32 + cols + 32) + (crate::coeffs::QUANT_SIZE * size_of::<u16>()) as u64 + palettes
}

/// The bytes [`context_bytes`] stands for, as [`Tile::new`] allocates them.
#[cfg(test)]
pub(crate) fn allocated_contexts(seq: &SequenceHeader, hdr: &FrameHeader) -> u64 {
    let mut blocks = TileBlocks::whole(0, 0).unwrap_or_else(|e| panic!("{e}"));
    let (cdfs, refs) = (Cdfs::new(0), FrameReferences::default());
    let sd = crate::symbol::SymbolDecoder::init_symbol(&[0; 8], true);
    let tile = Tile::new(sd, seq, hdr, (&mut blocks, &cdfs, &refs), 0);
    let tile = tile.unwrap_or_else(|e| panic!("{e}"));
    let planes = [
        &tile.above_level,
        &tile.above_dc,
        &tile.left_level,
        &tile.left_dc,
    ];
    let segments = [&tile.above_seg_pred, &tile.left_seg_pred];
    let contexts = planes.into_iter().flatten().chain(segments);
    let bytes = contexts.map(Vec::len).sum::<usize>()
        + size_of_val(&tile.quant[..])
        + size_of_val(&tile.above_palette[..])
        + size_of_val(&tile.left_palette[..]);
    bytes as u64
}

/// The parsed tiles of a frame, whose reconstruction comes after them.
#[derive(Default)]
pub(crate) struct ParsedFrame {
    records: ParsedSuperblock,
    superblocks: Vec<Mark>,
    /// What [`ParsedFrame::start`] allocated, for tests to check that it
    /// was enough.
    capacities: (RecordCounts, u64),
}

/// A superblock of a [`ParsedFrame`].
struct Mark {
    /// Its 4x4 position.
    at: (usize, usize),
    tile_num: u32,
    /// Where its records end: blocks, transform blocks and coefficients.
    ends: [usize; 3],
    starts: [usize; 3],
}

impl ParsedFrame {
    /// The most records a frame of `hdr` gives, and its superblocks.
    fn capacities(seq: &SequenceHeader, hdr: &FrameHeader) -> (RecordCounts, u64) {
        let (rows, cols) = (u64::from(hdr.size.mi_rows), u64::from(hdr.size.mi_cols));
        (
            record_counts(seq, hdr, (rows, cols)),
            rows.div_ceil(16) * cols.div_ceil(16),
        )
    }

    /// The bytes [`ParsedFrame::start`] makes room for.
    pub(crate) fn bytes_for(seq: &SequenceHeader, hdr: &FrameHeader) -> u64 {
        let (records, superblocks) = ParsedFrame::capacities(seq, hdr);
        records.bytes() + superblocks * size_of::<Mark>() as u64
    }

    /// Makes room for every record of a frame of `hdr`, and no more, so that
    /// parsing allocates nothing.
    pub(crate) fn start(&mut self, seq: &SequenceHeader, hdr: &FrameHeader) -> Result<()> {
        let (records, superblocks) = ParsedFrame::capacities(seq, hdr);
        self.records.reserve(records)?;
        reserve(&mut self.superblocks, superblocks)?;
        self.capacities = self.allocated();
        Ok(())
    }

    /// Whether [`ParsedFrame::start`] keeps every allocation for a frame of
    /// `hdr`.
    pub(crate) fn is_for(&self, seq: &SequenceHeader, hdr: &FrameHeader) -> bool {
        self.allocated() == ParsedFrame::capacities(seq, hdr)
    }

    fn allocated(&self) -> (RecordCounts, u64) {
        (
            self.records.capacities(),
            self.superblocks.capacity() as u64,
        )
    }

    /// Parses the tile `tile_num` like [`decode_tile`], and keeps its records
    /// instead of reconstructing its blocks.
    pub(crate) fn parse_tile<S: Symbols>(
        &mut self,
        sd: S,
        (seq, hdr): (&SequenceHeader, &FrameHeader),
        (blocks, cdfs, refs): (&mut TileBlocks, &Cdfs, &FrameReferences),
        tile_num: u32,
    ) -> Result<(S, Box<Cdfs>)> {
        let mut tile = Tile::new(sd, seq, hdr, (blocks, cdfs, refs), tile_num)?;
        tile.parsed = core::mem::take(&mut self.records);
        let ends = |p: &ParsedSuperblock| [p.blocks.len(), p.transforms.len(), p.levels.len()];
        let mut starts = ends(&tile.parsed);
        let superblocks = &mut self.superblocks;
        let done = tile.superblocks(|tile, at| {
            let ends = ends(&tile.parsed);
            superblocks.push(Mark {
                at,
                tile_num,
                starts: core::mem::replace(&mut starts, ends),
                ends,
            });
            Ok(())
        });
        self.records = tile.parsed;
        done.map(|()| (tile.sd, tile.cdf))
    }

    /// Orders the superblocks by rows of the frame, whatever their tiles. No
    /// two are at one position, and a stable sort would allocate.
    pub(crate) fn order_by_rows(&mut self) {
        debug_assert_eq!(self.capacities, self.allocated());
        self.superblocks.sort_unstable_by_key(|mark| mark.at);
        debug_assert!(self.superblocks.is_sorted_by(|a, b| a.at < b.at));
    }

    /// Reconstructs each row of superblocks in turn, then calls `row_done`
    /// with the 4x4 row it ends at.
    pub(crate) fn reconstruct(
        &self,
        headers: (&SequenceHeader, &FrameHeader),
        blocks: &FrameBlocks,
        refs: &FrameReferences,
        samples: &mut Samples,
        scratch: &mut Scratch,
        mut row_done: impl FnMut(&mut Samples, usize) -> Result<()>,
    ) -> Result<()> {
        let (mi_rows, _) = blocks.mi_dims();
        let sb_size4 = if headers.0.use_128x128_superblock {
            32
        } else {
            16
        };
        for row in self.superblocks.chunk_by(|a, b| a.at.0 == b.at.0) {
            for mark in row {
                let area = TileArea::new(headers.1, mark.tile_num);
                let ends = (area.rows.end, area.cols.end);
                let tile = blocks
                    .tile_at(mark.at.0, mark.at.1)
                    .ok_or(Error::Invalid("a superblock outside the frame's tiles"))?;
                Reconstruction::new(headers, tile, refs, ends, samples, scratch)
                    .superblock(mark.at, self.superblock(mark))?;
            }
            let start = row.first().map_or(0, |mark| mark.at.0);
            row_done(samples, (start + sb_size4).min(mi_rows))?;
        }
        Ok(())
    }

    fn superblock(&self, mark: &Mark) -> Superblock<'_> {
        fn part<'a, T>(records: &'a [T], mark: &Mark, kind: usize) -> &'a [T] {
            let (start, end) = (at(&mark.starts, kind), at(&mark.ends, kind));
            records.get(start..end).unwrap_or_default()
        }
        Superblock {
            blocks: part(&self.records.blocks, mark, 0),
            transforms: part(&self.records.transforms, mark, 1),
            levels: part(&self.records.levels, mark, 2),
            color_maps: &self.records.color_maps,
        }
    }
}

impl<'a, S: Symbols> Tile<'a, S> {
    fn new(
        sd: S,
        seq: &'a SequenceHeader,
        hdr: &'a FrameHeader,
        (blocks, cdfs, refs): (&'a mut TileBlocks, &Cdfs, &'a FrameReferences),
        tile_num: u32,
    ) -> Result<Self> {
        let area = TileArea::new(hdr, tile_num);
        let mi_rows = hdr.size.mi_rows as usize;
        let mi_cols = hdr.size.mi_cols as usize;
        let planes = || std::array::from_fn(|_| vec![0u8; mi_cols + 32]);
        let rows = || std::array::from_fn(|_| vec![0u8; mi_rows + 32]);
        let palettes = |len: usize| {
            let len = if hdr.allow_screen_content_tools {
                len
            } else {
                0
            };
            filled(Some(len), [Palette::default(); 2])
        };
        Ok(Tile {
            sd,
            cdf: Box::new(cdfs.clone()),
            intra_frame_y_mode_cdf: DEFAULT_INTRA_FRAME_Y_MODE_CDF,
            seq,
            hdr,
            blocks,
            refs,
            mi_row_start: area.rows.start,
            mi_row_end: area.rows.end,
            mi_col_start: area.cols.start,
            mi_col_end: area.cols.end,
            mi_rows,
            mi_cols,
            num_planes: seq.color.num_planes(),
            sub_x: usize::from(seq.color.subsampling_x),
            sub_y: usize::from(seq.color.subsampling_y),
            above_level: planes(),
            above_dc: planes(),
            left_level: rows(),
            left_dc: rows(),
            above_seg_pred: vec![0; mi_cols + 32],
            left_seg_pred: vec![0; mi_rows + 32],
            quant: vec![0; crate::coeffs::QUANT_SIZE],
            parsed: ParsedSuperblock::default(),
            tx_types: [[0; 32]; 32],
            above_palette: palettes(mi_cols)?,
            left_palette: palettes(mi_rows)?,
            color_map_y: [[0; MAP_SIZE]; MAP_SIZE],
            color_map_uv: [[0; MAP_SIZE]; MAP_SIZE],
            read_deltas: false,
            current_q_index: i32::from(hdr.quantization.base_q_idx),
            delta_lf: [0; FRAME_LF_COUNT],
            ref_lr_wiener: [[WIENER_TAPS_MID; 2]; 3],
            ref_sgr_xqd: [SGRPROJ_XQD_MID; 3],
        })
    }

    /// `decode_tile( )` (5.11.2): parses each superblock after what `parsed`
    /// holds, then calls `parsed` with its 4x4 position. The above contexts,
    /// `DeltaLF`, `RefSgrXqd` and `RefLrWiener` start as the tile's
    /// construction set them.
    fn superblocks(
        &mut self,
        mut parsed: impl FnMut(&mut Self, (usize, usize)) -> Result<()>,
    ) -> Result<()> {
        let sb_size = if self.seq.use_128x128_superblock {
            BLOCK_128X128
        } else {
            BLOCK_64X64
        };
        let sb_size4 = usize::from(at(&NUM_4X4_BLOCKS_WIDE, sb_size));
        for r in (self.mi_row_start..self.mi_row_end).step_by(sb_size4) {
            self.clear_left_context();
            for c in (self.mi_col_start..self.mi_col_end).step_by(sb_size4) {
                self.read_deltas = self.hdr.delta_q_present;
                self.clear_cdef(r, c);
                self.read_lr(r, c, sb_size);
                self.decode_partition(r, c, sb_size)?;
                parsed(self, (r, c))?;
            }
        }
        Ok(())
    }

    /// `clear_left_context( )` (6.10.2).
    fn clear_left_context(&mut self) {
        for plane in self.left_level.iter_mut().chain(&mut self.left_dc) {
            plane.fill(0);
        }
        self.left_seg_pred.fill(0);
    }

    /// `clear_cdef( r, c )` (5.11.55).
    fn clear_cdef(&mut self, r: usize, c: usize) {
        let mut clear = |row, col| {
            if let Some(idx) = self.blocks.cdef_slot(row, col) {
                *idx = -1;
            }
        };
        clear(r, c);
        if self.seq.use_128x128_superblock {
            let cdef_size4 = usize::from(at(&NUM_4X4_BLOCKS_WIDE, BLOCK_64X64));
            clear(r, c + cdef_size4);
            clear(r + cdef_size4, c);
            clear(r + cdef_size4, c + cdef_size4);
        }
    }

    /// `is_inside( candidateR, candidateC )` (5.11.51), for positions above
    /// or to the left of a block, which may be -1.
    fn is_inside(&self, r: Option<usize>, c: Option<usize>) -> bool {
        match (r, c) {
            (Some(r), Some(c)) => {
                (self.mi_col_start..self.mi_col_end).contains(&c)
                    && (self.mi_row_start..self.mi_row_end).contains(&r)
            }
            _ => false,
        }
    }

    /// `decode_partition( r, c, bSize )` (5.11.4).
    fn decode_partition(&mut self, r: usize, c: usize, b_size: usize) -> Result<()> {
        if r >= self.mi_rows || c >= self.mi_cols {
            return Ok(());
        }
        let avail_u = self.is_inside(r.checked_sub(1), Some(c));
        let avail_l = self.is_inside(Some(r), c.checked_sub(1));
        let num4x4 = usize::from(at(&NUM_4X4_BLOCKS_WIDE, b_size));
        let half_block4x4 = num4x4 >> 1;
        let quarter_block4x4 = half_block4x4 >> 1;
        let has_rows = (r + half_block4x4) < self.mi_rows;
        let has_cols = (c + half_block4x4) < self.mi_cols;
        let partition = if b_size < BLOCK_8X8 {
            PARTITION_NONE
        } else if has_rows && has_cols {
            self.read_partition(r, c, b_size, avail_u, avail_l, None)?
        } else if has_cols {
            let split_or_horz = self.read_partition(r, c, b_size, avail_u, avail_l, Some(true))?;
            if split_or_horz == 1 {
                PARTITION_SPLIT
            } else {
                PARTITION_HORZ
            }
        } else if has_rows {
            let split_or_vert = self.read_partition(r, c, b_size, avail_u, avail_l, Some(false))?;
            if split_or_vert == 1 {
                PARTITION_SPLIT
            } else {
                PARTITION_VERT
            }
        } else {
            PARTITION_SPLIT
        };
        let sub_size = usize::from(at2(&PARTITION_SUBSIZE, partition, b_size));
        let split_size = usize::from(at2(&PARTITION_SUBSIZE, PARTITION_SPLIT, b_size));
        if sub_size >= BLOCK_INVALID || self.residual_size(sub_size, 1) >= BLOCK_INVALID {
            return Err(Error::Invalid(
                "a partition gives chroma blocks of an invalid size",
            ));
        }
        let (h, q) = (half_block4x4, quarter_block4x4);
        match partition {
            PARTITION_NONE => self.decode_block(r, c, sub_size)?,
            PARTITION_HORZ => {
                self.decode_block(r, c, sub_size)?;
                if has_rows {
                    self.decode_block(r + h, c, sub_size)?;
                }
            }
            PARTITION_VERT => {
                self.decode_block(r, c, sub_size)?;
                if has_cols {
                    self.decode_block(r, c + h, sub_size)?;
                }
            }
            PARTITION_SPLIT => {
                self.decode_partition(r, c, sub_size)?;
                self.decode_partition(r, c + h, sub_size)?;
                self.decode_partition(r + h, c, sub_size)?;
                self.decode_partition(r + h, c + h, sub_size)?;
            }
            PARTITION_HORZ_A => {
                self.decode_block(r, c, split_size)?;
                self.decode_block(r, c + h, split_size)?;
                self.decode_block(r + h, c, sub_size)?;
            }
            PARTITION_HORZ_B => {
                self.decode_block(r, c, sub_size)?;
                self.decode_block(r + h, c, split_size)?;
                self.decode_block(r + h, c + h, split_size)?;
            }
            PARTITION_VERT_A => {
                self.decode_block(r, c, split_size)?;
                self.decode_block(r + h, c, split_size)?;
                self.decode_block(r, c + h, sub_size)?;
            }
            PARTITION_VERT_B => {
                self.decode_block(r, c, sub_size)?;
                self.decode_block(r, c + h, split_size)?;
                self.decode_block(r + h, c + h, split_size)?;
            }
            PARTITION_HORZ_4 => {
                for i in 0..4 {
                    if i < 3 || r + q * 3 < self.mi_rows {
                        self.decode_block(r + q * i, c, sub_size)?;
                    }
                }
            }
            _ => {
                for i in 0..4 {
                    if i < 3 || c + q * 3 < self.mi_cols {
                        self.decode_block(r, c + q * i, sub_size)?;
                    }
                }
            }
        }
        Ok(())
    }

    /// `partition`, or with `horz` `split_or_horz` (true) or
    /// `split_or_vert` (false), with the CDF selection of 8.3.2.
    fn read_partition(
        &mut self,
        r: usize,
        c: usize,
        b_size: usize,
        avail_u: bool,
        avail_l: bool,
        horz: Option<bool>,
    ) -> Result<usize> {
        let bsl = at(&MI_WIDTH_LOG2, b_size);
        let above = avail_u
            && at(
                &MI_WIDTH_LOG2,
                usize::from(self.blocks.mi(r - 1, c).mi_size),
            ) < bsl;
        let left = avail_l
            && at(
                &MI_HEIGHT_LOG2,
                usize::from(self.blocks.mi(r, c - 1).mi_size),
            ) < bsl;
        let ctx = usize::from(left) * 2 + usize::from(above);
        let cdf = &mut self.cdf;
        let partition_cdf: &mut [u16] = match bsl {
            1 => cdf.partition_w8.get_mut(ctx).map(|c| c.as_mut_slice()),
            2 => cdf.partition_w16.get_mut(ctx).map(|c| c.as_mut_slice()),
            3 => cdf.partition_w32.get_mut(ctx).map(|c| c.as_mut_slice()),
            4 => cdf.partition_w64.get_mut(ctx).map(|c| c.as_mut_slice()),
            _ => cdf.partition_w128.get_mut(ctx).map(|c| c.as_mut_slice()),
        }
        .ok_or(Error::Invalid("a symbol's context is out of range"))?;
        let Some(horz) = horz else {
            return Ok(self.sd.read_symbol(partition_cdf));
        };
        let p = |i: usize| i32::from(at(partition_cdf, i)) - i32::from(at(partition_cdf, i - 1));
        let (summed, four) = if horz {
            (
                [
                    PARTITION_VERT,
                    PARTITION_SPLIT,
                    PARTITION_HORZ_A,
                    PARTITION_VERT_A,
                    PARTITION_VERT_B,
                ],
                PARTITION_VERT_4,
            )
        } else {
            (
                [
                    PARTITION_HORZ,
                    PARTITION_SPLIT,
                    PARTITION_HORZ_A,
                    PARTITION_HORZ_B,
                    PARTITION_VERT_A,
                ],
                PARTITION_HORZ_4,
            )
        };
        let mut psum: i32 = summed.iter().map(|&i| p(i)).sum();
        if b_size != BLOCK_128X128 {
            psum += p(four);
        }
        let first = ((1 << 15) - psum).clamp(0, 1 << 15) as u16;
        Ok(self.sd.read_symbol(&mut [first, 1 << 15, 0]))
    }

    /// `get_plane_residual_size( subsize, plane )` (5.11.38).
    pub(crate) fn residual_size(&self, subsize: usize, plane: usize) -> usize {
        plane_residual_size(self.subsampling(plane), subsize)
    }

    /// `subsampling_x` and `subsampling_y` for a chroma plane, 0 for luma.
    pub(crate) fn subsampling(&self, plane: usize) -> (usize, usize) {
        if plane > 0 {
            (self.sub_x, self.sub_y)
        } else {
            (0, 0)
        }
    }

    /// Keeps the color index maps of a block for its reconstruction: where
    /// each starts.
    fn push_color_maps(&mut self, b: &Block) -> [usize; 2] {
        let sizes = [0, 1].map(|plane| color_map_size(b.mi_size, self.subsampling(plane)));
        let maps = [&self.color_map_y, &self.color_map_uv];
        let kept = &mut self.parsed.color_maps;
        let mut starts = [0; 2];
        for (((start, (w, h)), map), palette) in
            starts.iter_mut().zip(sizes).zip(maps).zip(&b.palette)
        {
            *start = kept.len();
            if palette.size > 0 {
                for row in map.iter().take(h) {
                    kept.extend(row.iter().take(w));
                }
            }
        }
        starts
    }

    /// `decode_block( r, c, subSize )` (5.11.5).
    fn decode_block(&mut self, r: usize, c: usize, sub_size: usize) -> Result<()> {
        if self.sd.exhausted() {
            return Err(Error::Invalid(
                "a tile's symbols need more bits than the tile holds",
            ));
        }
        let bw4 = usize::from(at(&NUM_4X4_BLOCKS_WIDE, sub_size));
        let bh4 = usize::from(at(&NUM_4X4_BLOCKS_HIGH, sub_size));
        let has_chroma = !(bh4 == 1 && self.sub_y == 1 && r & 1 == 0)
            && !(bw4 == 1 && self.sub_x == 1 && c & 1 == 0)
            && self.num_planes > 1;
        let avail_u = self.is_inside(r.checked_sub(1), Some(c));
        let avail_l = self.is_inside(Some(r), c.checked_sub(1));
        let (avail_u_chroma, avail_l_chroma) = if has_chroma {
            (
                if self.sub_y == 1 && bh4 == 1 {
                    self.is_inside(r.checked_sub(2), Some(c))
                } else {
                    avail_u
                },
                if self.sub_x == 1 && bw4 == 1 {
                    self.is_inside(Some(r), c.checked_sub(2))
                } else {
                    avail_l
                },
            )
        } else {
            (false, false)
        };
        let mut b = Block {
            mi_row: r,
            mi_col: c,
            mi_size: sub_size,
            has_chroma,
            avail_u,
            avail_l,
            avail_u_chroma,
            avail_l_chroma,
            ..Block::default()
        };
        if self.hdr.frame_type.is_intra() {
            self.intra_frame_mode_info(&mut b)?;
        } else {
            self.inter_frame_mode_info(&mut b)?;
        }
        self.palette_tokens(&b)?;
        let color_maps = self.push_color_maps(&b);
        let one_tx_size = self.read_block_tx_size(&mut b)?;
        if b.skip {
            self.reset_block_context(&b, bw4, bh4);
        }
        let mut info = ModeInfo {
            mi_size: b.mi_size as u8,
            y_mode: b.y_mode as u8,
            skip: b.skip,
            segment_id: b.segment_id as u8,
            is_inter: b.is_inter,
            ref_frame: b.ref_frame,
            skip_mode: b.skip_mode,
            ..ModeInfo::default()
        };
        if b.is_inter {
            if !b.use_intrabc {
                info.comp_group_idx = b.comp_group_idx;
                info.compound_idx = b.compound_idx;
            }
            info.interp_filter = b.interp_filter;
            info.mv = b.mv.map(|mv| mv.map(|v| v as i16));
        }
        self.blocks.set(r, c, bh4, bw4, info)?;
        if one_tx_size {
            self.blocks.fill_inter_tx_size(r, c, bh4, bw4, b.tx_size);
        }
        b.qindex = self.qindex(&b);
        let transforms = self.parsed.transforms.len();
        self.residual(&b)?;
        self.parsed.blocks.push(ParsedBlock {
            block: b,
            transforms: self.parsed.transforms.len() - transforms,
            color_maps,
        });
        self.store_palettes(&b, bw4, bh4);
        let delta_lf = self.delta_lf.map(|d| d as i8);
        if delta_lf != [0; FRAME_LF_COUNT] {
            self.blocks.fill_delta_lf(r, c, bh4, bw4, delta_lf);
        }
        if has_chroma && b.uv_mode != DC_PRED {
            self.blocks.fill_uv_mode(r, c, bh4, bw4, b.uv_mode as u8);
        }
        Ok(())
    }

    /// `reset_block_context( bw4, bh4 )` (5.11.5).
    fn reset_block_context(&mut self, b: &Block, bw4: usize, bh4: usize) {
        let planes = if b.has_chroma { 3 } else { 1 };
        for plane in 0..planes {
            let (sx, sy) = if plane > 0 {
                (self.sub_x, self.sub_y)
            } else {
                (0, 0)
            };
            let cols = (b.mi_col >> sx)..((b.mi_col + bw4) >> sx);
            let rows = (b.mi_row >> sy)..((b.mi_row + bh4) >> sy);
            for ctx in [&mut self.above_level, &mut self.above_dc] {
                if let Some(ctx) = ctx.get_mut(plane).and_then(|p| p.get_mut(cols.clone())) {
                    ctx.fill(0);
                }
            }
            for ctx in [&mut self.left_level, &mut self.left_dc] {
                if let Some(ctx) = ctx.get_mut(plane).and_then(|p| p.get_mut(rows.clone())) {
                    ctx.fill(0);
                }
            }
        }
    }

    /// `intra_frame_mode_info( )` (5.11.7).
    fn intra_frame_mode_info(&mut self, b: &mut Block) -> Result<()> {
        let pre_skip = self.hdr.segmentation.seg_id_pre_skip;
        if pre_skip {
            self.intra_segment_id(b)?;
        }
        self.read_skip(b)?;
        if !pre_skip {
            self.intra_segment_id(b)?;
        }
        self.read_cdef(b);
        self.read_delta_qindex(b)?;
        self.read_delta_lf(b)?;
        self.read_deltas = false;
        b.ref_frame = [INTRA_FRAME as i8, NONE];
        b.use_intrabc =
            self.hdr.allow_intrabc && symbol(&mut self.sd, Some(&mut self.cdf.intrabc))? == 1;
        if b.use_intrabc {
            b.is_inter = true;
            b.y_mode = DC_PRED;
            b.uv_mode = DC_PRED;
            b.interp_filter = [BILINEAR as u8; 2];
            b.mv[0] = self.intrabc_mv(b)?;
            return Ok(());
        }
        let above_mode = if b.avail_u {
            self.blocks.mi(b.mi_row - 1, b.mi_col).y_mode
        } else {
            DC_PRED as u8
        };
        let left_mode = if b.avail_l {
            self.blocks.mi(b.mi_row, b.mi_col - 1).y_mode
        } else {
            DC_PRED as u8
        };
        let above_ctx = usize::from(at(&INTRA_MODE_CONTEXT, usize::from(above_mode)));
        let left_ctx = usize::from(at(&INTRA_MODE_CONTEXT, usize::from(left_mode)));
        b.y_mode = symbol(
            &mut self.sd,
            self.intra_frame_y_mode_cdf
                .get_mut(above_ctx)
                .and_then(|c| c.get_mut(left_ctx)),
        )?;
        self.intra_modes(b)
    }

    /// What `intra_frame_mode_info( )` (5.11.7) and `intra_block_mode_info(
    /// )` (5.11.22) read after `YMode`: the angles, the chroma mode, the
    /// palettes and filter intra.
    pub(crate) fn intra_modes(&mut self, b: &mut Block) -> Result<()> {
        b.angle_delta_y = self.intra_angle_info(b, b.y_mode)?;
        if b.has_chroma {
            let cfl_allowed = if b.lossless {
                self.residual_size(b.mi_size, 1) == BLOCK_4X4
            } else {
                block_width(b.mi_size).max(block_height(b.mi_size)) <= 32
            };
            b.uv_mode = if cfl_allowed {
                symbol(&mut self.sd, self.cdf.uv_mode_cfl_allowed.get_mut(b.y_mode))?
            } else {
                symbol(
                    &mut self.sd,
                    self.cdf.uv_mode_cfl_not_allowed.get_mut(b.y_mode),
                )?
            };
            if b.uv_mode == UV_CFL_PRED {
                (b.cfl_alpha_u, b.cfl_alpha_v) = self.read_cfl_alphas()?;
            }
            b.angle_delta_uv = self.intra_angle_info(b, b.uv_mode)?;
        }
        if b.mi_size >= BLOCK_8X8
            && block_width(b.mi_size) <= 64
            && block_height(b.mi_size) <= 64
            && self.hdr.allow_screen_content_tools
        {
            self.palette_mode_info(b)?;
        }
        self.filter_intra_mode_info(b)
    }

    /// `intra_segment_id( )` (5.11.8).
    fn intra_segment_id(&mut self, b: &mut Block) -> Result<()> {
        b.segment_id = if self.hdr.segmentation.enabled {
            self.read_segment_id(b)?
        } else {
            0
        };
        b.lossless = self.hdr.lossless_array.get(b.segment_id).copied() == Some(true);
        Ok(())
    }

    /// `read_segment_id( )` (5.11.9).
    pub(crate) fn read_segment_id(&mut self, b: &Block) -> Result<usize> {
        let id = |r: usize, c: usize| i32::from(self.blocks.mi(r, c).segment_id);
        let (r, c) = (b.mi_row, b.mi_col);
        let prev_ul = if b.avail_u && b.avail_l {
            id(r - 1, c - 1)
        } else {
            -1
        };
        let prev_u = if b.avail_u { id(r - 1, c) } else { -1 };
        let prev_l = if b.avail_l { id(r, c - 1) } else { -1 };
        let pred = if prev_u == -1 {
            prev_l.max(0)
        } else if prev_l == -1 || prev_ul == prev_u {
            prev_u
        } else {
            prev_l
        };
        if b.skip {
            return Ok(pred as usize);
        }
        let ctx = if prev_ul < 0 {
            0
        } else if prev_ul == prev_u && prev_ul == prev_l {
            2
        } else if prev_ul == prev_u || prev_ul == prev_l || prev_u == prev_l {
            1
        } else {
            0
        };
        let coded = symbol(&mut self.sd, self.cdf.segment_id.get_mut(ctx))? as i32;
        let last = i32::from(self.hdr.segmentation.last_active_seg_id);
        let segment_id = neg_deinterleave(coded, pred, last + 1);
        if !(0..=last).contains(&segment_id) {
            return Err(Error::Invalid("segment_id is above LastActiveSegId"));
        }
        Ok(segment_id as usize)
    }

    /// `seg_feature_active( feature )` (5.11.14) for the block's segment.
    pub(crate) fn seg_feature_active(&self, b: &Block, feature: usize) -> bool {
        let s = &self.hdr.segmentation;
        s.enabled && at2(&s.feature_enabled, b.segment_id, feature)
    }

    /// `read_skip( )` (5.11.11).
    pub(crate) fn read_skip(&mut self, b: &mut Block) -> Result<()> {
        b.skip =
            if self.hdr.segmentation.seg_id_pre_skip && self.seg_feature_active(b, SEG_LVL_SKIP) {
                true
            } else {
                let mut ctx = 0;
                if b.avail_u {
                    ctx += usize::from(self.blocks.mi(b.mi_row - 1, b.mi_col).skip);
                }
                if b.avail_l {
                    ctx += usize::from(self.blocks.mi(b.mi_row, b.mi_col - 1).skip);
                }
                symbol(&mut self.sd, self.cdf.skip.get_mut(ctx))? == 1
            };
        Ok(())
    }

    /// `read_cdef( )` (5.11.56).
    pub(crate) fn read_cdef(&mut self, b: &Block) {
        if b.skip || self.hdr.coded_lossless || !self.seq.enable_cdef || self.hdr.allow_intrabc {
            return;
        }
        let cdef_size4 = usize::from(at(&NUM_4X4_BLOCKS_WIDE, BLOCK_64X64));
        let r = b.mi_row & !(cdef_size4 - 1);
        let c = b.mi_col & !(cdef_size4 - 1);
        if self.blocks.cdef_slot(r, c).is_some_and(|idx| *idx == -1) {
            let idx = self.sd.read_literal(u32::from(self.hdr.cdef.bits)) as i8;
            let w4 = usize::from(at(&NUM_4X4_BLOCKS_WIDE, b.mi_size));
            let h4 = usize::from(at(&NUM_4X4_BLOCKS_HIGH, b.mi_size));
            for i in (r..r + h4).step_by(cdef_size4) {
                for j in (c..c + w4).step_by(cdef_size4) {
                    if let Some(slot) = self.blocks.cdef_slot(i, j) {
                        *slot = idx;
                    }
                }
            }
        }
    }

    /// The superblock size, for the delta syntax.
    fn sb_size(&self) -> usize {
        if self.seq.use_128x128_superblock {
            BLOCK_128X128
        } else {
            BLOCK_64X64
        }
    }

    /// `read_delta_qindex( )` (5.11.12).
    pub(crate) fn read_delta_qindex(&mut self, b: &Block) -> Result<()> {
        if b.mi_size == self.sb_size() && b.skip {
            return Ok(());
        }
        if self.read_deltas {
            let mut delta_q_abs = symbol(&mut self.sd, Some(&mut self.cdf.delta_q))? as i32;
            if delta_q_abs == DELTA_Q_SMALL as i32 {
                let delta_q_rem_bits = self.sd.read_literal(3) + 1;
                let delta_q_abs_bits = self.sd.read_literal(delta_q_rem_bits) as i32;
                delta_q_abs = delta_q_abs_bits + (1 << delta_q_rem_bits) + 1;
            }
            if delta_q_abs != 0 {
                let sign = self.sd.read_literal(1) == 1;
                let reduced = if sign { -delta_q_abs } else { delta_q_abs };
                self.current_q_index =
                    (self.current_q_index + (reduced << self.hdr.delta_q_res)).clamp(1, 255);
            }
        }
        Ok(())
    }

    /// `read_delta_lf( )` (5.11.13).
    pub(crate) fn read_delta_lf(&mut self, b: &Block) -> Result<()> {
        if b.mi_size == self.sb_size() && b.skip {
            return Ok(());
        }
        if !(self.read_deltas && self.hdr.delta_lf_present) {
            return Ok(());
        }
        let frame_lf_count = if !self.hdr.delta_lf_multi {
            1
        } else if self.num_planes > 1 {
            FRAME_LF_COUNT
        } else {
            FRAME_LF_COUNT - 2
        };
        for i in 0..frame_lf_count {
            let cdf = if self.hdr.delta_lf_multi {
                self.cdf.delta_lf_multi.get_mut(i)
            } else {
                Some(&mut self.cdf.delta_lf)
            };
            let delta_lf_abs = symbol(&mut self.sd, cdf)? as i32;
            let delta_lf_abs = if delta_lf_abs == DELTA_LF_SMALL as i32 {
                let n = self.sd.read_literal(3) + 1;
                let delta_lf_abs_bits = self.sd.read_literal(n) as i32;
                delta_lf_abs_bits + (1 << n) + 1
            } else {
                delta_lf_abs
            };
            if delta_lf_abs != 0 {
                let sign = self.sd.read_literal(1) == 1;
                let reduced = if sign { -delta_lf_abs } else { delta_lf_abs };
                if let Some(delta) = self.delta_lf.get_mut(i) {
                    *delta = (*delta + (reduced << self.hdr.delta_lf_res))
                        .clamp(-(MAX_LOOP_FILTER as i32), MAX_LOOP_FILTER as i32);
                }
            }
        }
        Ok(())
    }

    /// `intra_angle_info_y( )` and `intra_angle_info_uv( )` (5.11.42,
    /// 5.11.43) for the block's luma or chroma `mode`: `AngleDeltaY` or
    /// `AngleDeltaUV`.
    fn intra_angle_info(&mut self, b: &Block, mode: usize) -> Result<i32> {
        if b.mi_size >= BLOCK_8X8 && (V_PRED..=D67_PRED).contains(&mode) {
            let angle_delta = symbol(&mut self.sd, self.cdf.angle_delta.get_mut(mode - V_PRED))?;
            return Ok(angle_delta as i32 - MAX_ANGLE_DELTA as i32);
        }
        Ok(0)
    }

    /// `read_cfl_alphas( )` (5.11.45): `CflAlphaU` and `CflAlphaV`.
    fn read_cfl_alphas(&mut self) -> Result<(i32, i32)> {
        let cfl_alpha_signs = symbol(&mut self.sd, Some(&mut self.cdf.cfl_sign))?;
        let sign_u = (cfl_alpha_signs + 1) / 3;
        let sign_v = (cfl_alpha_signs + 1) % 3;
        let mut alpha = |sign: usize, other: usize| -> Result<i32> {
            if sign == CFL_SIGN_ZERO {
                return Ok(0);
            }
            let ctx = (sign - 1) * 3 + other;
            let magnitude = 1 + symbol(&mut self.sd, self.cdf.cfl_alpha.get_mut(ctx))? as i32;
            Ok(if sign == CFL_SIGN_NEG {
                -magnitude
            } else {
                magnitude
            })
        };
        let alpha_u = alpha(sign_u, sign_v)?;
        let alpha_v = alpha(sign_v, sign_u)?;
        Ok((alpha_u, alpha_v))
    }

    /// `filter_intra_mode_info( )` (5.11.24).
    fn filter_intra_mode_info(&mut self, b: &mut Block) -> Result<()> {
        b.use_filter_intra = false;
        if self.seq.enable_filter_intra
            && b.y_mode == DC_PRED
            && b.palette[0].size == 0
            && block_width(b.mi_size).max(block_height(b.mi_size)) <= 32
        {
            b.use_filter_intra =
                symbol(&mut self.sd, self.cdf.filter_intra.get_mut(b.mi_size))? == 1;
            if b.use_filter_intra {
                b.filter_intra_mode = symbol(&mut self.sd, Some(&mut self.cdf.filter_intra_mode))?;
            }
        }
        Ok(())
    }

    /// The intra prediction direction that selects the transform type's
    /// CDF (8.3.2, `intra_tx_type`).
    pub(crate) fn intra_dir(b: &Block) -> usize {
        if b.use_filter_intra {
            usize::from(at(&FILTER_INTRA_MODE_TO_INTRA_DIR, b.filter_intra_mode))
        } else {
            b.y_mode
        }
    }

    /// `read_block_tx_size( )` (5.11.16): whether `InterTxSizes` is `TxSize`
    /// over the whole block. Otherwise this sets it.
    fn read_block_tx_size(&mut self, b: &mut Block) -> Result<bool> {
        let bw4 = usize::from(at(&NUM_4X4_BLOCKS_WIDE, b.mi_size));
        let bh4 = usize::from(at(&NUM_4X4_BLOCKS_HIGH, b.mi_size));
        let one_tx_size = self.hdr.tx_mode != TxMode::Select
            || b.mi_size == BLOCK_4X4
            || !b.is_inter
            || b.skip
            || b.lossless;
        if one_tx_size {
            self.read_tx_size(b, !b.skip || !b.is_inter)?;
        } else {
            let max_tx_sz = usize::from(at(&MAX_TX_SIZE_RECT, b.mi_size));
            let tx_w4 = (usize::from(at(&TX_WIDTH, max_tx_sz)) / MI_SIZE).max(1);
            let tx_h4 = (usize::from(at(&TX_HEIGHT, max_tx_sz)) / MI_SIZE).max(1);
            for row in (b.mi_row..b.mi_row + bh4).step_by(tx_h4) {
                for col in (b.mi_col..b.mi_col + bw4).step_by(tx_w4) {
                    self.read_var_tx_size(b, row, col, max_tx_sz, 0)?;
                }
            }
        }
        Ok(one_tx_size)
    }

    /// `read_var_tx_size( row, col, txSz, depth )` (5.11.17).
    fn read_var_tx_size(
        &mut self,
        b: &mut Block,
        row: usize,
        col: usize,
        tx_sz: usize,
        depth: usize,
    ) -> Result<()> {
        if row >= self.mi_rows || col >= self.mi_cols {
            return Ok(());
        }
        let txfm_split = if tx_sz == TX_4X4 || depth == MAX_VARTX_DEPTH {
            false
        } else {
            let ctx = self.txfm_split_ctx(b, row, col, tx_sz);
            symbol(&mut self.sd, self.cdf.txfm_split.get_mut(ctx))? == 1
        };
        let w4 = usize::from(at(&TX_WIDTH, tx_sz)) / MI_SIZE;
        let h4 = usize::from(at(&TX_HEIGHT, tx_sz)) / MI_SIZE;
        if txfm_split {
            let sub_tx_sz = usize::from(at(&SPLIT_TX_SIZE, tx_sz));
            let step_w = (usize::from(at(&TX_WIDTH, sub_tx_sz)) / MI_SIZE).max(1);
            let step_h = (usize::from(at(&TX_HEIGHT, sub_tx_sz)) / MI_SIZE).max(1);
            for i in (0..h4).step_by(step_h) {
                for j in (0..w4).step_by(step_w) {
                    self.read_var_tx_size(b, row + i, col + j, sub_tx_sz, depth + 1)?;
                }
            }
        } else {
            self.blocks.fill_inter_tx_size(row, col, h4, w4, tx_sz);
            b.tx_size = tx_sz;
        }
        Ok(())
    }

    /// The context of `txfm_split` (8.3.2).
    fn txfm_split_ctx(&self, b: &Block, row: usize, col: usize, tx_sz: usize) -> usize {
        let above = self.above_tx_width(b, row, col) < usize::from(at(&TX_WIDTH, tx_sz));
        let left = self.left_tx_height(b, row, col) < usize::from(at(&TX_HEIGHT, tx_sz));
        let size = block_width(b.mi_size).max(block_height(b.mi_size)).min(64);
        let max_tx_sz = find_tx_size(size, size);
        let tx_sz_sqr_up = usize::from(at(&TX_SIZE_SQR_UP, tx_sz));
        usize::from(tx_sz_sqr_up != max_tx_sz) * 3
            + (TX_SIZES - 1).saturating_sub(max_tx_sz) * 6
            + usize::from(above)
            + usize::from(left)
    }

    /// `get_above_tx_width( row, col )` (8.3.2).
    fn above_tx_width(&self, b: &Block, row: usize, col: usize) -> usize {
        let Some(above_row) = row.checked_sub(1) else {
            return 64;
        };
        let above = self.blocks.mi(above_row, col);
        if row == b.mi_row {
            if !b.avail_u {
                return 64;
            } else if above.skip && above.is_inter {
                return block_width(usize::from(above.mi_size));
            }
        }
        usize::from(at(&TX_WIDTH, self.blocks.inter_tx_size(above_row, col)))
    }

    /// `get_left_tx_height( row, col )` (8.3.2).
    fn left_tx_height(&self, b: &Block, row: usize, col: usize) -> usize {
        let Some(left_col) = col.checked_sub(1) else {
            return 64;
        };
        let left = self.blocks.mi(row, left_col);
        if col == b.mi_col {
            if !b.avail_l {
                return 64;
            } else if left.skip && left.is_inter {
                return block_height(usize::from(left.mi_size));
            }
        }
        usize::from(at(&TX_HEIGHT, self.blocks.inter_tx_size(row, left_col)))
    }

    /// `read_tx_size( allowSelect )` (5.11.15).
    fn read_tx_size(&mut self, b: &mut Block, allow_select: bool) -> Result<()> {
        if b.lossless {
            b.tx_size = TX_4X4;
            return Ok(());
        }
        let max_rect_tx_size = usize::from(at(&MAX_TX_SIZE_RECT, b.mi_size));
        let max_tx_depth = at(&MAX_TX_DEPTH, b.mi_size);
        b.tx_size = max_rect_tx_size;
        if b.mi_size > BLOCK_4X4 && allow_select && self.hdr.tx_mode == TxMode::Select {
            let ctx = self.tx_depth_ctx(b, max_rect_tx_size);
            let cdf = &mut self.cdf;
            let tx_depth = match max_tx_depth {
                4 => symbol(&mut self.sd, cdf.tx_64x64.get_mut(ctx))?,
                3 => symbol(&mut self.sd, cdf.tx_32x32.get_mut(ctx))?,
                2 => symbol(&mut self.sd, cdf.tx_16x16.get_mut(ctx))?,
                _ => symbol(&mut self.sd, cdf.tx_8x8.get_mut(ctx))?,
            };
            for _ in 0..tx_depth {
                b.tx_size = usize::from(at(&SPLIT_TX_SIZE, b.tx_size));
            }
        }
        Ok(())
    }

    /// The context of `tx_depth` (8.3.2).
    fn tx_depth_ctx(&self, b: &Block, max_rect_tx_size: usize) -> usize {
        let max_tx_width = usize::from(at(&TX_WIDTH, max_rect_tx_size));
        let max_tx_height = usize::from(at(&TX_HEIGHT, max_rect_tx_size));
        let above_w = if !b.avail_u {
            0
        } else {
            let above = self.blocks.mi(b.mi_row - 1, b.mi_col);
            if above.is_inter {
                block_width(usize::from(above.mi_size))
            } else {
                self.above_tx_width(b, b.mi_row, b.mi_col)
            }
        };
        let left_h = if !b.avail_l {
            0
        } else {
            let left = self.blocks.mi(b.mi_row, b.mi_col - 1);
            if left.is_inter {
                block_height(usize::from(left.mi_size))
            } else {
                self.left_tx_height(b, b.mi_row, b.mi_col)
            }
        };
        usize::from(above_w >= max_tx_width) + usize::from(left_h >= max_tx_height)
    }

    /// `read_lr( r, c, bSize )` (5.11.57).
    fn read_lr(&mut self, r: usize, c: usize, b_size: usize) {
        if self.hdr.allow_intrabc {
            return;
        }
        let w = usize::from(at(&NUM_4X4_BLOCKS_WIDE, b_size));
        let h = usize::from(at(&NUM_4X4_BLOCKS_HIGH, b_size));
        let lr = self.hdr.loop_restoration;
        let size = self.hdr.size;
        for plane in 0..self.num_planes {
            let kind = at(&lr.types, plane);
            if kind == RestorationType::None {
                continue;
            }
            let (sx, sy) = if plane == 0 {
                (0, 0)
            } else {
                (self.sub_x, self.sub_y)
            };
            let unit_size = usize::from(at(&lr.sizes, plane)).max(1);
            let (unit_rows, unit_cols) = restoration_units(self.hdr, plane, (sx, sy));
            let unit_row_start = (r * (MI_SIZE >> sy)).div_ceil(unit_size);
            let unit_row_end = unit_rows.min(((r + h) * (MI_SIZE >> sy)).div_ceil(unit_size));
            let (numerator, denominator) = if size.use_superres {
                (
                    (MI_SIZE >> sx) * size.superres_denom as usize,
                    unit_size * SUPERRES_NUM,
                )
            } else {
                (MI_SIZE >> sx, unit_size)
            };
            let unit_col_start = (c * numerator).div_ceil(denominator);
            let unit_col_end = unit_cols.min(((c + w) * numerator).div_ceil(denominator));
            for unit_row in unit_row_start..unit_row_end {
                for unit_col in unit_col_start..unit_col_end {
                    let unit = self.read_lr_unit(plane, kind);
                    self.blocks.push_lr_unit(plane, unit_row, unit_col, unit);
                }
            }
        }
    }

    /// `read_lr_unit( plane, unitRow, unitCol )` (5.11.58), for a plane whose
    /// `FrameRestorationType` is `kind`: the unit's parameters.
    fn read_lr_unit(&mut self, plane: usize, kind: RestorationType) -> LrUnit {
        let mut unit = LrUnit::default();
        let sd = &mut self.sd;
        let restoration_type = match kind {
            RestorationType::Wiener => {
                if sd.read_symbol(&mut self.cdf.use_wiener) == 1 {
                    RESTORE_WIENER
                } else {
                    RESTORE_NONE
                }
            }
            RestorationType::Sgrproj => {
                if sd.read_symbol(&mut self.cdf.use_sgrproj) == 1 {
                    RESTORE_SGRPROJ
                } else {
                    RESTORE_NONE
                }
            }
            _ => sd.read_symbol(&mut self.cdf.restoration_type),
        };
        unit.lr_type = restoration_type as u8;
        if restoration_type == RESTORE_WIENER {
            let Some(refs) = self.ref_lr_wiener.get_mut(plane) else {
                return unit;
            };
            for (pass, coeffs) in refs.iter_mut().zip(unit.wiener.iter_mut()) {
                let first_coeff = usize::from(plane > 0);
                let read = pass.iter_mut().zip(coeffs.iter_mut());
                for (j, (reference, coeff)) in read.enumerate().skip(first_coeff) {
                    let min = at(&WIENER_TAPS_MIN, j);
                    let max = at(&WIENER_TAPS_MAX, j);
                    let k = at(&WIENER_TAPS_K, j);
                    *reference =
                        decode_signed_subexp_with_ref_bool(sd, min, max + 1, k, *reference);
                    *coeff = *reference as i8;
                }
            }
        } else if restoration_type == RESTORE_SGRPROJ {
            let lr_sgr_set = sd.read_literal(SGRPROJ_PARAMS_BITS as u32) as usize;
            unit.sgr_set = lr_sgr_set as u8;
            let Some(refs) = self.ref_sgr_xqd.get_mut(plane) else {
                return unit;
            };
            for i in 0..2 {
                let radius = at2(&SGR_PARAMS, lr_sgr_set, i * 2);
                let min = at(&SGRPROJ_XQD_MIN, i);
                let max = at(&SGRPROJ_XQD_MAX, i);
                let v = if radius != 0 {
                    decode_signed_subexp_with_ref_bool(
                        sd,
                        min,
                        max + 1,
                        SGRPROJ_PRJ_SUBEXP_K as i32,
                        at(refs, i),
                    )
                } else if i == 1 {
                    ((1 << SGRPROJ_PRJ_BITS) - at(refs, 0)).clamp(min, max)
                } else {
                    0
                };
                if let Some(reference) = refs.get_mut(i) {
                    *reference = v;
                }
                if let Some(xqd) = unit.sgr_xqd.get_mut(i) {
                    *xqd = v as i8;
                }
            }
        }
        unit
    }

    /// `get_qindex( 0, segmentId )` (7.12.2) for the block's segment.
    pub(crate) fn qindex(&self, b: &Block) -> i32 {
        if self.seg_feature_active(b, SEG_LVL_ALT_Q) {
            let data = i32::from(at2(
                &self.hdr.segmentation.feature_data,
                b.segment_id,
                SEG_LVL_ALT_Q,
            ));
            let base = if self.hdr.delta_q_present {
                self.current_q_index
            } else {
                i32::from(self.hdr.quantization.base_q_idx)
            };
            (base + data).clamp(0, 255)
        } else if self.hdr.delta_q_present {
            self.current_q_index
        } else {
            i32::from(self.hdr.quantization.base_q_idx)
        }
    }

    /// `get_qindex( 1, segmentId )` (7.12.2) for the block's segment.
    pub(crate) fn qindex_ignoring_delta(&self, b: &Block) -> i32 {
        let base = i32::from(self.hdr.quantization.base_q_idx);
        if self.seg_feature_active(b, SEG_LVL_ALT_Q) {
            let data = i32::from(at2(
                &self.hdr.segmentation.feature_data,
                b.segment_id,
                SEG_LVL_ALT_Q,
            ));
            (base + data).clamp(0, 255)
        } else {
            base
        }
    }
}

/// `get_plane_residual_size( subsize, plane )` (5.11.38) for a plane whose
/// subsampling is `(sub_x, sub_y)`.
pub(crate) fn plane_residual_size((sub_x, sub_y): (usize, usize), subsize: usize) -> usize {
    SUBSAMPLED_SIZE
        .get(subsize)
        .and_then(|s| s.get(sub_x))
        .and_then(|s| s.get(sub_y))
        .map_or(BLOCK_INVALID, |&b| usize::from(b))
}

/// `neg_deinterleave( diff, ref, max )` (5.11.9).
fn neg_deinterleave(diff: i32, r: i32, max: i32) -> i32 {
    if r == 0 {
        return diff;
    }
    if r >= max - 1 {
        return max - diff - 1;
    }
    if 2 * r < max {
        if diff <= 2 * r {
            if diff & 1 == 1 {
                return r + ((diff + 1) >> 1);
            }
            return r - (diff >> 1);
        }
        diff
    } else {
        if diff <= 2 * (max - r - 1) {
            if diff & 1 == 1 {
                return r + ((diff + 1) >> 1);
            }
            return r - (diff >> 1);
        }
        max - (diff + 1)
    }
}

/// `find_tx_size( w, h )` (5.11.36): the transform size of `w` by `h`
/// samples, or `TX_SIZES_ALL` if there is none.
pub(crate) fn find_tx_size(w: usize, h: usize) -> usize {
    (0..TX_SIZES_ALL)
        .find(|&t| usize::from(at(&TX_WIDTH, t)) == w && usize::from(at(&TX_HEIGHT, t)) == h)
        .unwrap_or(TX_SIZES_ALL)
}

/// `NS( n )` (4.10.10) through the symbol decoder.
pub(crate) fn read_ns<S: Symbols>(sd: &mut S, n: i32) -> i32 {
    if n <= 1 {
        return 0;
    }
    let w = n.ilog2() + 1;
    let m = (1 << w) - n;
    let v = sd.read_literal(w - 1) as i32;
    if v < m {
        return v;
    }
    let extra_bit = sd.read_literal(1) as i32;
    (v << 1) - m + extra_bit
}

/// `inverse_recenter( r, v )` (5.9.29).
fn inverse_recenter(r: i32, v: i32) -> i32 {
    if v > 2 * r {
        v
    } else if v & 1 == 1 {
        r - ((v + 1) >> 1)
    } else {
        r + (v >> 1)
    }
}

/// `decode_signed_subexp_with_ref_bool( low, high, k, r )` (5.11.58).
fn decode_signed_subexp_with_ref_bool<S: Symbols>(
    sd: &mut S,
    low: i32,
    high: i32,
    k: i32,
    r: i32,
) -> i32 {
    let mx = high - low;
    let r = r - low;
    let v = decode_subexp_bool(sd, mx, k);
    let x = if (r << 1) <= mx {
        inverse_recenter(r, v)
    } else {
        mx - 1 - inverse_recenter(mx - 1 - r, v)
    };
    x + low
}

/// `decode_subexp_bool( numSyms, k )` (5.11.58).
fn decode_subexp_bool<S: Symbols>(sd: &mut S, num_syms: i32, k: i32) -> i32 {
    let mut i = 0;
    let mut mk = 0;
    loop {
        let b2 = if i != 0 { k + i - 1 } else { k };
        let a = 1 << b2;
        if num_syms <= mk + 3 * a {
            return read_ns(sd, num_syms - mk) + mk;
        }
        if sd.read_literal(1) == 1 {
            i += 1;
            mk += a;
        } else {
            return sd.read_literal(b2 as u32) as i32 + mk;
        }
    }
}

#[cfg(test)]
pub(crate) mod tests;
