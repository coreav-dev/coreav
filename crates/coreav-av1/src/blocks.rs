//! The block information of a frame (`YModes`, `RefFrames`, `Mvs` and the
//! arrays beside them), each tile's part in arrays of its own. A tile
//! reads no block of another tile, since every neighbour passes
//! `is_inside( )` (5.11.51); the in-loop filters, which do, look a
//! position up through the tile that holds it.

use std::ops::Range;

use crate::error::{Error, LimitKind, Result};
use crate::frame::FrameHeader;
use crate::mv::{Mv, NONE};
use crate::tables::{DC_PRED, FRAME_LF_COUNT, TX_4X4};
use crate::tile::{at, filled};

/// What one 4x4 block of the frame holds once its block is decoded, as far
/// as later blocks' contexts and motion vector candidates read it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct ModeInfo {
    /// `MiSizes`.
    pub(crate) mi_size: u8,
    /// `YModes`.
    pub(crate) y_mode: u8,
    /// `Skips`.
    pub(crate) skip: bool,
    /// `SegmentIds`.
    pub(crate) segment_id: u8,
    /// `IsInters`.
    pub(crate) is_inter: bool,
    /// `RefFrames`: [`NONE`] in both lists where this frame has not
    /// written them.
    pub(crate) ref_frame: [i8; 2],
    /// `Mvs`, written for the lists an inter block uses. Valid motion
    /// vectors (6.10.25) fit 16 bits.
    pub(crate) mv: [[i16; 2]; 2],
    /// `SkipModes`.
    pub(crate) skip_mode: bool,
    /// `CompGroupIdxs`.
    pub(crate) comp_group_idx: u8,
    /// `CompoundIdxs`.
    pub(crate) compound_idx: u8,
    /// `InterpFilters`: index 0 filters vertically, index 1 horizontally.
    pub(crate) interp_filter: [u8; 2],
}

const _: () = assert!(core::mem::size_of::<ModeInfo>() <= 20);

/// The mode info of a block that is not decoded.
static UNDECODED: ModeInfo = ModeInfo {
    mi_size: 0,
    y_mode: 0,
    skip: false,
    segment_id: 0,
    is_inter: false,
    ref_frame: [NONE; 2],
    mv: [[0; 2]; 2],
    skip_mode: false,
    comp_group_idx: 0,
    compound_idx: 0,
    interp_filter: [0; 2],
};

impl Default for ModeInfo {
    fn default() -> Self {
        UNDECODED
    }
}

impl ModeInfo {
    /// `Mvs[ row ][ col ][ list ]`.
    pub(crate) fn mv_at(&self, list: usize) -> Mv {
        self.mv
            .get(list)
            .map_or([0, 0], |mv| [i32::from(mv[0]), i32::from(mv[1])])
    }
}

/// The arrays of a rectangle of the frame that is a tile, or holds one: the
/// mode info of each 4x4 block, `cdef_idx` of each 64x64 block, `DeltaLFs`,
/// `LoopfilterTxSizes` and the loop restoration units the tile reads. Rows
/// and columns are the frame's, and the first of each is a multiple of 16.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct TileBlocks {
    first_row: usize,
    first_col: usize,
    rows: usize,
    cols: usize,
    /// `subsampling_x` and `subsampling_y`.
    sub: (usize, usize),
    /// Which of `infos` each 4x4 block has.
    mi: Vec<u32>,
    /// The mode info of a block not decoded, then that of each block
    /// decoded, once however many 4x4 blocks it covers.
    infos: Vec<ModeInfo>,
    /// `UVModes`, apart from the mode info, which it would make larger.
    uv_mode: Vec<u8>,
    /// `InterTxSizes`, which a block may hold several of.
    inter_tx_size: Vec<u8>,
    cdef_cols: usize,
    cdef_idx: Vec<i8>,
    /// `DeltaLFs`, each within `MAX_LOOP_FILTER` of 0.
    delta_lf: Vec<[i8; FRAME_LF_COUNT]>,
    /// `LoopfilterTxSizes` per plane, each indexed by the plane's 4x4 rows
    /// and columns with a row length of `cols`.
    lf_tx_size: [Vec<u8>; 3],
    /// The loop restoration units the tile reads, in the order read.
    lr_units: Vec<PlacedLrUnit>,
}

/// A loop restoration unit with its plane, `unitRow` and `unitCol`.
type PlacedLrUnit = (usize, usize, usize, LrUnit);

impl TileBlocks {
    /// The arrays of `rows` by `cols` 4x4 blocks of a frame whose chroma
    /// subsampling is `sub`, or `Error::Limit(LimitKind::Memory)` when they
    /// cannot be allocated.
    pub(crate) fn new(
        rows: Range<usize>,
        cols: Range<usize>,
        sub: (usize, usize),
    ) -> Result<TileBlocks> {
        let (first_row, first_col) = (rows.start, cols.start);
        let (rows, cols) = (rows.len(), cols.len());
        let len = rows.checked_mul(cols);
        let cdef_cols = cols.div_ceil(16);
        // Room for a block at every position: only what is pushed is touched.
        let mut infos = Vec::new();
        infos
            .try_reserve_exact(len.map_or(usize::MAX, |len| len.saturating_add(1)))
            .map_err(|_| Error::Limit(LimitKind::Memory))?;
        infos.push(UNDECODED);
        Ok(TileBlocks {
            first_row,
            first_col,
            rows,
            cols,
            sub,
            mi: filled(len, 0)?,
            infos,
            uv_mode: filled(len, 0)?,
            inter_tx_size: filled(len, 0)?,
            cdef_cols,
            cdef_idx: filled(rows.div_ceil(16).checked_mul(cdef_cols), -1)?,
            delta_lf: filled(len, [0; FRAME_LF_COUNT])?,
            lf_tx_size: [filled(len, 0)?, filled(len, 0)?, filled(len, 0)?],
            lr_units: Vec::new(),
        })
    }

    /// The arrays of a whole frame of `mi_rows` by `mi_cols` 4x4 blocks.
    #[cfg(test)]
    pub(crate) fn whole(mi_rows: usize, mi_cols: usize) -> Result<TileBlocks> {
        TileBlocks::new(0..mi_rows, 0..mi_cols, (0, 0))
    }

    /// The place of a position of the frame in the arrays, if it is in the
    /// rectangle.
    fn index(&self, row: usize, col: usize) -> Option<usize> {
        let r = row.wrapping_sub(self.first_row);
        let c = col.wrapping_sub(self.first_col);
        (r < self.rows && c < self.cols).then(|| r * self.cols + c)
    }

    /// The mode info at a position, that of a block not decoded outside the
    /// rectangle.
    pub(crate) fn mi(&self, row: usize, col: usize) -> &ModeInfo {
        self.index(row, col)
            .and_then(|i| self.mi.get(i))
            .map_or(&UNDECODED, |&info| self.info(info))
    }

    /// The mode info of each 4x4 block, row by row.
    #[cfg(test)]
    pub(crate) fn each_mi(&self) -> impl Iterator<Item = &ModeInfo> {
        self.mi.iter().map(|&info| self.info(info))
    }

    fn info(&self, info: u32) -> &ModeInfo {
        self.infos.get(info as usize).unwrap_or(&UNDECODED)
    }

    /// Gives the 4x4 blocks of a `rows` by `cols` area that lie inside the
    /// rectangle the mode info `info`. `Error::Limit(LimitKind::Memory)` when
    /// more blocks are set than the rectangle has positions, which no tile
    /// does.
    pub(crate) fn set(
        &mut self,
        row: usize,
        col: usize,
        rows: usize,
        cols: usize,
        info: ModeInfo,
    ) -> Result<()> {
        let count = self.infos.len();
        if count > self.mi.len() {
            return Err(Error::Limit(LimitKind::Memory));
        }
        self.infos.push(info);
        let area = self.area(self.first_row, self.first_col, row, col, rows, cols);
        for_area(&mut self.mi, self.cols, area, |mi| *mi = count as u32);
        Ok(())
    }

    /// Changes the mode info of each 4x4 block of a `rows` by `cols` area.
    #[cfg(test)]
    pub(crate) fn fill(
        &mut self,
        row: usize,
        col: usize,
        rows: usize,
        cols: usize,
        f: impl Fn(&mut ModeInfo),
    ) {
        for r in row..row + rows {
            for c in col..col + cols {
                let mut info = *self.mi(r, c);
                f(&mut info);
                let area = self.area(self.first_row, self.first_col, r, c, 1, 1);
                let count = self.infos.len() as u32;
                self.infos.push(info);
                for_area(&mut self.mi, self.cols, area, |mi| *mi = count);
            }
        }
    }

    /// The part inside the rectangle of the `rows` by `cols` area at `(row,
    /// col)`, in the arrays' own rows and columns, for arrays whose first
    /// row and column are `first_row` and `first_col`.
    fn area(
        &self,
        first_row: usize,
        first_col: usize,
        row: usize,
        col: usize,
        rows: usize,
        cols: usize,
    ) -> (Range<usize>, Range<usize>) {
        let r = row.saturating_sub(first_row);
        let c = col.saturating_sub(first_col);
        (r..(r + rows).min(self.rows), c..(c + cols).min(self.cols))
    }

    /// `UVModes[ row ][ col ]`, `DC_PRED` outside the rectangle.
    pub(crate) fn uv_mode(&self, row: usize, col: usize) -> u8 {
        self.index(row, col)
            .map_or(DC_PRED as u8, |i| at(&self.uv_mode, i))
    }

    /// Sets `UVModes` over the 4x4 blocks of a `rows` by `cols` area that lie
    /// inside the rectangle.
    pub(crate) fn fill_uv_mode(
        &mut self,
        row: usize,
        col: usize,
        rows: usize,
        cols: usize,
        mode: u8,
    ) {
        let area = self.area(self.first_row, self.first_col, row, col, rows, cols);
        for_area(&mut self.uv_mode, self.cols, area, |m| *m = mode);
    }

    /// `InterTxSizes[ row ][ col ]`, `TX_4X4` outside the rectangle.
    pub(crate) fn inter_tx_size(&self, row: usize, col: usize) -> usize {
        self.index(row, col)
            .map_or(TX_4X4, |i| usize::from(at(&self.inter_tx_size, i)))
    }

    /// Sets `InterTxSizes` over the 4x4 blocks of a `rows` by `cols` area
    /// that lie inside the rectangle.
    pub(crate) fn fill_inter_tx_size(
        &mut self,
        row: usize,
        col: usize,
        rows: usize,
        cols: usize,
        tx_sz: usize,
    ) {
        let area = self.area(self.first_row, self.first_col, row, col, rows, cols);
        for_area(&mut self.inter_tx_size, self.cols, area, |s| {
            *s = tx_sz as u8
        });
    }

    fn cdef_index(&self, row: usize, col: usize) -> Option<usize> {
        let r = row.wrapping_sub(self.first_row);
        let c = col.wrapping_sub(self.first_col);
        (r < self.rows && c < self.cols).then(|| (r / 16) * self.cdef_cols + c / 16)
    }

    /// `cdef_idx[ row ][ col ]`, -1 outside the rectangle.
    pub(crate) fn cdef_idx(&self, row: usize, col: usize) -> i8 {
        self.cdef_index(row, col)
            .and_then(|i| self.cdef_idx.get(i).copied())
            .unwrap_or(-1)
    }

    pub(crate) fn cdef_slot(&mut self, row: usize, col: usize) -> Option<&mut i8> {
        let i = self.cdef_index(row, col)?;
        self.cdef_idx.get_mut(i)
    }

    /// `DeltaLFs[ row ][ col ]`, 0 outside the rectangle.
    pub(crate) fn delta_lf(&self, row: usize, col: usize) -> [i8; FRAME_LF_COUNT] {
        self.index(row, col)
            .map_or([0; FRAME_LF_COUNT], |i| at(&self.delta_lf, i))
    }

    /// Sets `DeltaLFs` over the 4x4 blocks of a `rows` by `cols` area that
    /// lie inside the rectangle.
    pub(crate) fn fill_delta_lf(
        &mut self,
        row: usize,
        col: usize,
        rows: usize,
        cols: usize,
        delta: [i8; FRAME_LF_COUNT],
    ) {
        let area = self.area(self.first_row, self.first_col, row, col, rows, cols);
        for_area(&mut self.delta_lf, self.cols, area, |d| *d = delta);
    }

    /// The rectangle's first 4x4 row and column of `plane`.
    fn plane_origin(&self, plane: usize) -> (usize, usize) {
        let (sub_x, sub_y) = if plane > 0 { self.sub } else { (0, 0) };
        (self.first_row >> sub_y, self.first_col >> sub_x)
    }

    /// `LoopfilterTxSizes[ plane ]` at the 4x4 luma position `(row, col)`;
    /// `TX_4X4` outside the rectangle.
    pub(crate) fn lf_tx_size(&self, plane: usize, row: usize, col: usize) -> usize {
        let (sub_x, sub_y) = if plane > 0 { self.sub } else { (0, 0) };
        let r = row.wrapping_sub(self.first_row);
        let c = col.wrapping_sub(self.first_col);
        if r >= self.rows || c >= self.cols {
            return TX_4X4;
        }
        let i = (r >> sub_y) * self.cols + (c >> sub_x);
        self.lf_tx_size
            .get(plane)
            .map_or(TX_4X4, |p| usize::from(at(p, i)))
    }

    /// Sets `LoopfilterTxSizes[ plane ]` over a `rows` by `cols` area of
    /// the plane's 4x4 blocks from `(row, col)`, where it lies inside the
    /// rectangle.
    pub(crate) fn fill_lf_tx_size(
        &mut self,
        plane: usize,
        row: usize,
        col: usize,
        rows: usize,
        cols: usize,
        tx_sz: usize,
    ) {
        let (first_row, first_col) = self.plane_origin(plane);
        let area = self.area(first_row, first_col, row, col, rows, cols);
        let len = self.cols;
        if let Some(sizes) = self.lf_tx_size.get_mut(plane) {
            for_area(sizes, len, area, |s| *s = tx_sz as u8);
        }
    }

    /// Keeps the parameters of a unit the tile has read.
    pub(crate) fn push_lr_unit(&mut self, plane: usize, row: usize, col: usize, unit: LrUnit) {
        self.lr_units.push((plane, row, col, unit));
    }
}

/// Applies `f` to the entries of `area` in `entries`, whose rows are `len`
/// long.
fn for_area<T>(
    entries: &mut [T],
    len: usize,
    (rows, cols): (Range<usize>, Range<usize>),
    f: impl Fn(&mut T),
) {
    for r in rows {
        if let Some(row) = entries.get_mut(r * len + cols.start..r * len + cols.end) {
            row.iter_mut().for_each(&f);
        }
    }
}

/// The block information of a frame: that of each of its tiles.
#[derive(Clone, Debug)]
pub(crate) struct FrameBlocks {
    mi_rows: usize,
    mi_cols: usize,
    tile_cols: usize,
    /// The tile row of each 16 4x4 rows, and the tile column of each 16 4x4
    /// columns.
    row_tile: Vec<u8>,
    col_tile: Vec<u8>,
    tiles: Vec<TileBlocks>,
}

impl FrameBlocks {
    /// The arrays of each tile of a frame with `hdr`, whose chroma
    /// subsampling is `sub`, or `Error::Limit(LimitKind::Memory)` when they
    /// cannot be allocated.
    pub(crate) fn new(hdr: &FrameHeader, sub: (usize, usize)) -> Result<FrameBlocks> {
        let t = &hdr.tile_info;
        let (mi_rows, mi_cols) = (hdr.size.mi_rows as usize, hdr.size.mi_cols as usize);
        let edges = |starts: &[u32], count: u32, end: usize| -> Vec<Range<usize>> {
            (0..count.max(1) as usize)
                .map(|i| at(starts, i) as usize..(at(starts, i + 1) as usize).min(end))
                .collect()
        };
        let rows = edges(&t.mi_row_starts, t.tile_rows, mi_rows);
        let cols = edges(&t.mi_col_starts, t.tile_cols, mi_cols);
        let tile_of = |edges: &[Range<usize>], end: usize| -> Vec<u8> {
            let tile = |p: usize| edges.iter().position(|e| e.contains(&p)).unwrap_or(0) as u8;
            (0..end).step_by(16).map(tile).collect()
        };
        let mut tiles = Vec::with_capacity(rows.len() * cols.len());
        for row in &rows {
            for col in &cols {
                tiles.push(TileBlocks::new(row.clone(), col.clone(), sub)?);
            }
        }
        Ok(FrameBlocks {
            mi_rows,
            mi_cols,
            tile_cols: cols.len(),
            row_tile: tile_of(&rows, mi_rows),
            col_tile: tile_of(&cols, mi_cols),
            tiles,
        })
    }

    /// A frame of one tile, whose arrays are `tile`.
    #[cfg(test)]
    pub(crate) fn of_one(tile: TileBlocks) -> FrameBlocks {
        FrameBlocks {
            mi_rows: tile.rows,
            mi_cols: tile.cols,
            tile_cols: 1,
            row_tile: vec![0; tile.rows.div_ceil(16)],
            col_tile: vec![0; tile.cols.div_ceil(16)],
            tiles: vec![tile],
        }
    }

    /// The most bytes the arrays of a frame of `hdr` take, each of its 4x4
    /// blocks decoded as a block of its own and all of its `lr_units` loop
    /// restoration units read, whose vectors double as they grow.
    pub(crate) fn bytes_for(hdr: &FrameHeader, lr_units: u64) -> u64 {
        let (rows, cols) = (u64::from(hdr.size.mi_rows), u64::from(hdr.size.mi_cols));
        let per_block = size_of::<u32>() + size_of::<ModeInfo>() + 2 + FRAME_LF_COUNT + 3;
        let unit = size_of::<PlacedLrUnit>();
        let per_tile = size_of::<TileBlocks>()
            + size_of::<ModeInfo>()
            + 2 * size_of::<Range<usize>>()
            + if lr_units > 0 { 4 * unit } else { 0 };
        let (sb_rows, sb_cols) = (rows.div_ceil(16), cols.div_ceil(16));
        rows * cols * per_block as u64
            + u64::from(hdr.tile_info.num_tiles().max(1)) * per_tile as u64
            + 3 * lr_units * unit as u64
            + sb_rows * sb_cols
            + sb_rows
            + sb_cols
    }

    /// The arrays of tile `tile_num`.
    pub(crate) fn tile_mut(&mut self, tile_num: u32) -> Option<&mut TileBlocks> {
        self.tiles.get_mut(tile_num as usize)
    }

    /// The arrays of the tile that holds a position, or `None` for a position
    /// whose 64x64 luma block is outside the frame.
    pub(crate) fn tile_at(&self, row: usize, col: usize) -> Option<&TileBlocks> {
        let tile_row = usize::from(*self.row_tile.get(row / 16)?);
        let tile_col = usize::from(*self.col_tile.get(col / 16)?);
        self.tiles.get(tile_row * self.tile_cols + tile_col)
    }

    /// [`FrameBlocks::tile_at`] of a position inside the frame.
    #[inline]
    pub(crate) fn tile_of(&self, row: usize, col: usize) -> Option<&TileBlocks> {
        match self.tiles.as_slice() {
            [tile] => Some(tile),
            _ => self.tile_at(row, col),
        }
    }

    /// `MiRows` and `MiCols`.
    pub(crate) fn mi_dims(&self) -> (usize, usize) {
        (self.mi_rows, self.mi_cols)
    }

    /// `SegmentIds`, `MiRows` rows of `MiCols`.
    pub(crate) fn segment_ids(&self) -> Result<Vec<u8>> {
        let mut ids = filled(self.mi_rows.checked_mul(self.mi_cols), 0u8)?;
        for tile in &self.tiles {
            for (r, mi) in tile.mi.chunks_exact(tile.cols.max(1)).enumerate() {
                let start = (tile.first_row + r) * self.mi_cols + tile.first_col;
                for (id, &mi) in ids.iter_mut().skip(start).zip(mi) {
                    *id = tile.info(mi).segment_id;
                }
            }
        }
        Ok(ids)
    }

    /// The mode info at a position, that of a block not decoded outside the
    /// frame.
    #[cfg(test)]
    pub(crate) fn mi(&self, row: usize, col: usize) -> &ModeInfo {
        self.tile_at(row, col)
            .map_or(&UNDECODED, |t| t.mi(row, col))
    }

    /// Calls `f` with halves of the odd columns of a row of the frame, rounded
    /// down, and the mode info of the one block that holds them.
    pub(crate) fn for_odd_cols(&self, row: usize, mut f: impl FnMut(Range<usize>, &ModeInfo)) {
        for tile_col in 0..self.tile_cols {
            let Some(tile) = self
                .row_tile
                .get(row / 16)
                .and_then(|&r| self.tiles.get(usize::from(r) * self.tile_cols + tile_col))
            else {
                continue;
            };
            let start = row.wrapping_sub(tile.first_row).wrapping_mul(tile.cols);
            let infos = tile
                .mi
                .get(start..start.wrapping_add(tile.cols))
                .unwrap_or_default();
            let mut odd = infos.iter().skip(1).step_by(2).peekable();
            let mut start = tile.first_col / 2;
            while let Some(mi) = odd.next() {
                let mut end = start + 1;
                while odd.next_if_eq(&mi).is_some() {
                    end += 1;
                }
                f(start..end, tile.info(*mi));
                start = end;
            }
        }
    }

    /// `cdef_idx[ row ][ col ]`, -1 outside the frame.
    pub(crate) fn cdef_idx(&self, row: usize, col: usize) -> i8 {
        self.tile_at(row, col).map_or(-1, |t| t.cdef_idx(row, col))
    }

    /// `LrType`, `LrWiener`, `LrSgrSet` and `LrSgrXqd` of each of the `rows`
    /// by `cols` units of `plane`, row by row; `RESTORE_NONE` for a unit not
    /// read.
    pub(crate) fn lr_units(&self, plane: usize, rows: usize, cols: usize) -> Result<Vec<LrUnit>> {
        let mut units = filled(rows.checked_mul(cols), LrUnit::default())?;
        for &(p, row, col, unit) in self.tiles.iter().flat_map(|t| &t.lr_units) {
            if p == plane
                && col < cols
                && let Some(u) = units.get_mut(row * cols + col)
            {
                *u = unit;
            }
        }
        Ok(units)
    }
}

/// The parameters of one loop restoration unit (5.11.58): `LrType`, with
/// `LrWiener` for `RESTORE_WIENER`, and `LrSgrSet` and `LrSgrXqd` for
/// `RESTORE_SGRPROJ`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct LrUnit {
    pub(crate) lr_type: u8,
    pub(crate) wiener: [[i8; 3]; 2],
    pub(crate) sgr_set: u8,
    pub(crate) sgr_xqd: [i8; 2],
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tile::tests::{Config, headers};

    #[test]
    fn a_block_gives_its_mode_info_to_the_positions_it_covers_in_the_tile() {
        let mut t = TileBlocks::new(16..20, 32..38, (1, 1)).unwrap();
        let info = |y_mode| ModeInfo {
            y_mode,
            ..Default::default()
        };
        t.set(16, 32, 2, 4, info(1)).unwrap();
        t.set(18, 36, 8, 8, info(2)).unwrap();
        let found: Vec<u8> = t.each_mi().map(|mi| mi.y_mode).collect();
        let rows = [
            [1, 1, 1, 1, 0, 0],
            [1, 1, 1, 1, 0, 0],
            [0, 0, 0, 0, 2, 2],
            [0, 0, 0, 0, 2, 2],
        ];
        assert_eq!(found, rows.concat());
        assert_eq!((t.mi(17, 35).y_mode, t.mi(19, 37).y_mode), (1, 2));
        assert_eq!((t.mi(20, 37), t.mi(16, 31)), (&UNDECODED, &UNDECODED));
        // One mode info for each position, then no more.
        for _ in 2..4 * 6 {
            t.set(16, 32, 1, 1, info(3)).unwrap();
        }
        let more = t.set(16, 32, 1, 1, info(4));
        assert_eq!(more, Err(Error::Limit(LimitKind::Memory)));
        assert_eq!((t.mi(16, 32).y_mode, t.mi(16, 33).y_mode), (3, 1));
    }

    /// A tile of more blocks than 16 bits count.
    #[test]
    fn every_block_of_a_large_tile_keeps_its_own_mode_info() {
        let (rows, cols) = (272, 256);
        let mut t = TileBlocks::new(0..rows, 0..cols, (1, 1)).unwrap();
        let info = |row: usize, col: usize| ModeInfo {
            mv: [[row as i16, col as i16], [0; 2]],
            ..Default::default()
        };
        for row in 0..rows {
            for col in 0..cols {
                t.set(row, col, 1, 1, info(row, col)).unwrap();
            }
        }
        for row in 0..rows {
            for col in 0..cols {
                assert_eq!(*t.mi(row, col), info(row, col));
            }
        }
    }

    #[test]
    fn the_budget_covers_the_arrays_of_a_frame() {
        let (_, hdr) = headers(&Config {
            width: 280,
            height: 160,
            subsampling: (true, true),
            ..Config::default()
        })
        .unwrap();
        let mut frame = FrameBlocks::new(&hdr, (1, 1)).unwrap();
        assert_eq!((frame.mi_dims(), frame.tiles.len()), ((40, 70), 1));
        for units in 0..100 {
            let t = &frame.tiles[0];
            let lf_tx_size: usize = t.lf_tx_size.iter().map(Vec::len).sum();
            let arrays = size_of_val(&t.mi[..])
                + t.infos.capacity() * size_of::<ModeInfo>()
                + size_of_val(&t.delta_lf[..])
                + t.uv_mode.len()
                + t.inter_tx_size.len()
                + lf_tx_size
                + t.cdef_idx.len()
                + frame.row_tile.len()
                + frame.col_tile.len()
                + size_of_val(&frame.tiles[..])
                + 2 * size_of::<Range<usize>>();
            let charged = FrameBlocks::bytes_for(&hdr, units) as usize;
            // A vector that grows holds its old memory too, half as large.
            let read = t.lr_units.capacity() * size_of::<PlacedLrUnit>();
            assert!(charged - arrays >= read + read / 2, "{units}");
            if units == 0 {
                assert_eq!(charged, arrays);
            }
            frame.tiles[0].push_lr_unit(0, 0, 0, LrUnit::default());
        }
    }

    /// Every block size sets `InterTxSizes` over all of its area and no more.
    #[test]
    fn transform_sizes_cover_the_block_they_are_set_for() {
        for rows in [1, 2, 4, 8, 16, 32] {
            for cols in [1, 2, 4, 8, 16, 32] {
                let mut t = TileBlocks::new(0..40, 0..70, (1, 1)).unwrap();
                t.fill_inter_tx_size(0, 64, rows, cols, 3);
                for row in 0..40 {
                    for col in 0..70 {
                        let inside = row < rows && (64..64 + cols).contains(&col);
                        assert_eq!(t.inter_tx_size(row, col), if inside { 3 } else { 0 });
                    }
                }
                let mut t = TileBlocks::new(0..40, 0..70, (1, 1)).unwrap();
                t.fill_inter_tx_size(0, 32, rows, cols, 3);
                let set = (0..40 * 70).filter(|i| t.inter_tx_size(i / 70, i % 70) == 3);
                assert_eq!(set.count(), rows * cols);
            }
        }
    }

    /// A frame of 40 by 70 4x4 blocks in 4:2:0, in 3 by 3 tiles, holds what
    /// the same writes leave in one rectangle.
    #[test]
    fn a_position_reads_the_same_through_its_tile() {
        let sub = (1, 1);
        let rows = [0..16, 16..32, 32..40];
        let cols = [0..32, 32..64, 64..70];
        let mut one = TileBlocks::new(0..40, 0..70, sub).unwrap();
        let mut tiles = Vec::new();
        for r in &rows {
            for c in &cols {
                tiles.push(TileBlocks::new(r.clone(), c.clone(), sub).unwrap());
            }
        }
        for (n, tile) in tiles.iter_mut().enumerate() {
            let (tile_rows, tile_cols) = (rows[n / 3].clone(), cols[n % 3].clone());
            for row in tile_rows.step_by(4) {
                for col in tile_cols.clone().step_by(8) {
                    let v = row * 70 + col;
                    for t in [&mut *tile, &mut one] {
                        t.fill(row, col, 4, 8, |mi| mi.segment_id = v as u8);
                        t.fill_delta_lf(row, col, 4, 8, [(v % 63) as i8; FRAME_LF_COUNT]);
                        t.fill_inter_tx_size(row, col, 4, 8, v % 13);
                        t.fill_lf_tx_size(0, row, col, 4, 8, v % 19);
                        t.fill_lf_tx_size(1, row / 2, col / 2, 2, 4, v % 17);
                        if row % 16 == 0 && col % 16 == 0 {
                            *t.cdef_slot(row, col).unwrap() = (v % 8) as i8;
                        }
                    }
                }
            }
            let unit = LrUnit {
                lr_type: n as u8,
                ..LrUnit::default()
            };
            tile.push_lr_unit(1, n / 3, n % 3, unit);
            one.push_lr_unit(1, n / 3, n % 3, unit);
        }
        let frame = FrameBlocks {
            mi_rows: 40,
            mi_cols: 70,
            tile_cols: 3,
            row_tile: vec![0, 1, 2],
            col_tile: vec![0, 0, 1, 1, 2],
            tiles,
        };
        let one = FrameBlocks::of_one(one);
        for row in 0..42 {
            let mut odd = Vec::new();
            frame.for_odd_cols(row, |halves, mi| odd.extend(halves.map(|half| (half, *mi))));
            let cols = if row < 40 { 70 } else { 0 };
            let each = (1..cols).step_by(2).map(|col| (col / 2, *one.mi(row, col)));
            assert!(odd.into_iter().eq(each));
            for col in 0..72 {
                assert_eq!(frame.mi(row, col), one.mi(row, col));
                let (tile, whole) = (frame.tile_at(row, col), one.tile_at(row, col));
                let delta_lf = |t: &TileBlocks| t.delta_lf(row, col);
                assert_eq!(tile.map(delta_lf), whole.map(delta_lf));
                assert_eq!(frame.cdef_idx(row, col), one.cdef_idx(row, col));
                let inter_tx_size = |t: &TileBlocks| t.inter_tx_size(row, col);
                assert_eq!(tile.map(inter_tx_size), whole.map(inter_tx_size));
                for plane in 0..3 {
                    let size = |t: &TileBlocks| t.lf_tx_size(plane, row, col);
                    assert_eq!(tile.map(size), whole.map(size));
                }
            }
        }
        assert_eq!(frame.segment_ids(), one.segment_ids());
        assert_eq!(frame.lr_units(1, 3, 3), one.lr_units(1, 3, 3));
        assert_eq!(frame.lr_units(1, 3, 3).unwrap()[5].lr_type, 5);
    }
}
