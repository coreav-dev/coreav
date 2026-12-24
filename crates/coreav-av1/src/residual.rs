//! The residual syntax of a block (sections 5.11.34 to 5.11.37): its
//! transform blocks and trees.

use crate::coeffs::TxBlock;
use crate::error::{Error, Result};
use crate::parsed::ParsedTransform;
use crate::symbol::Symbols;
use crate::tables::{
    BLOCK_64X64, MAX_TX_SIZE_RECT, MI_SIZE, NUM_4X4_BLOCKS_HIGH, NUM_4X4_BLOCKS_WIDE, TX_4X4,
    TX_16X32, TX_32X16, TX_32X32, TX_HEIGHT, TX_SIZES_ALL, TX_WIDTH,
};
use crate::tile::{Block, Tile, at, block_height, block_width, find_tx_size};

impl<S: Symbols> Tile<'_, S> {
    /// `residual( )` (5.11.34).
    pub(crate) fn residual(&mut self, b: &Block) -> Result<()> {
        let width_chunks = (block_width(b.mi_size) >> 6).max(1);
        let height_chunks = (block_height(b.mi_size) >> 6).max(1);
        let mi_size_chunk = if width_chunks > 1 || height_chunks > 1 {
            BLOCK_64X64
        } else {
            b.mi_size
        };
        let planes = if b.has_chroma { 3 } else { 1 };
        for chunk_y in 0..height_chunks {
            for chunk_x in 0..width_chunks {
                for plane in 0..planes {
                    let tx_sz = if b.lossless {
                        TX_4X4
                    } else {
                        self.get_tx_size(b, plane, b.tx_size)
                    };
                    let step_x = (usize::from(at(&TX_WIDTH, tx_sz)) >> 2).max(1);
                    let step_y = (usize::from(at(&TX_HEIGHT, tx_sz)) >> 2).max(1);
                    let plane_sz = self.residual_size(mi_size_chunk, plane);
                    let num4x4_w = usize::from(at(&NUM_4X4_BLOCKS_WIDE, plane_sz));
                    let num4x4_h = usize::from(at(&NUM_4X4_BLOCKS_HIGH, plane_sz));
                    let (sx, sy) = self.subsampling(plane);
                    if b.is_inter && !b.lossless && plane == 0 {
                        let base_x = (b.mi_col + (chunk_x << 4)) * MI_SIZE;
                        let base_y = (b.mi_row + (chunk_y << 4)) * MI_SIZE;
                        self.transform_tree(b, base_x, base_y, num4x4_w * 4, num4x4_h * 4)?;
                        continue;
                    }
                    let base_x_block = (b.mi_col >> sx) * MI_SIZE;
                    let base_y_block = (b.mi_row >> sy) * MI_SIZE;
                    for y in (0..num4x4_h).step_by(step_y) {
                        for x in (0..num4x4_w).step_by(step_x) {
                            self.transform_block(
                                b,
                                plane,
                                base_x_block,
                                base_y_block,
                                tx_sz,
                                x + ((chunk_x << 4) >> sx),
                                y + ((chunk_y << 4) >> sy),
                            )?;
                        }
                    }
                }
            }
        }
        Ok(())
    }

    /// `transform_tree( startX, startY, w, h )` (5.11.36), the luma
    /// transform blocks of an inter block by its `InterTxSizes`.
    fn transform_tree(
        &mut self,
        b: &Block,
        start_x: usize,
        start_y: usize,
        w: usize,
        h: usize,
    ) -> Result<()> {
        let max_x = self.mi_cols * MI_SIZE;
        let max_y = self.mi_rows * MI_SIZE;
        if start_x >= max_x || start_y >= max_y {
            return Ok(());
        }
        let row = start_y >> 2;
        let col = start_x >> 2;
        let luma_tx_sz = usize::from(self.blocks.mi(row, col).inter_tx_size);
        let luma_w = usize::from(at(&TX_WIDTH, luma_tx_sz));
        let luma_h = usize::from(at(&TX_HEIGHT, luma_tx_sz));
        if w <= luma_w && h <= luma_h {
            let tx_sz = find_tx_size(w, h);
            if tx_sz == TX_SIZES_ALL {
                return Err(Error::Invalid("a transform tree has no transform size"));
            }
            return self.transform_block(b, 0, start_x, start_y, tx_sz, 0, 0);
        }
        let (hw, hh) = (w / 2, h / 2);
        if w > h {
            self.transform_tree(b, start_x, start_y, hw, h)?;
            self.transform_tree(b, start_x + hw, start_y, hw, h)
        } else if w < h {
            self.transform_tree(b, start_x, start_y, w, hh)?;
            self.transform_tree(b, start_x, start_y + hh, w, hh)
        } else {
            self.transform_tree(b, start_x, start_y, hw, hh)?;
            self.transform_tree(b, start_x + hw, start_y, hw, hh)?;
            self.transform_tree(b, start_x, start_y + hh, hw, hh)?;
            self.transform_tree(b, start_x + hw, start_y + hh, hw, hh)
        }
    }

    /// `get_tx_size( plane, txSz )` (5.11.37).
    fn get_tx_size(&self, b: &Block, plane: usize, tx_sz: usize) -> usize {
        if plane == 0 {
            return tx_sz;
        }
        let uv_tx = usize::from(at(&MAX_TX_SIZE_RECT, self.residual_size(b.mi_size, plane)));
        let (w, h) = (at(&TX_WIDTH, uv_tx), at(&TX_HEIGHT, uv_tx));
        if w == 64 || h == 64 {
            if w == 16 {
                return TX_16X32;
            }
            if h == 16 {
                return TX_32X16;
            }
            return TX_32X32;
        }
        uv_tx
    }

    /// `transform_block( plane, baseX, baseY, txSz, x, y )` (5.11.35): the
    /// coefficients, which reconstruction reads once the superblock is
    /// parsed.
    #[allow(clippy::too_many_arguments)]
    fn transform_block(
        &mut self,
        b: &Block,
        plane: usize,
        base_x: usize,
        base_y: usize,
        tx_sz: usize,
        x: usize,
        y: usize,
    ) -> Result<()> {
        let start_x = base_x + 4 * x;
        let start_y = base_y + 4 * y;
        let (sx, sy) = self.subsampling(plane);
        let max_x = (self.mi_cols * MI_SIZE) >> sx;
        let max_y = (self.mi_rows * MI_SIZE) >> sy;
        if start_x >= max_x || start_y >= max_y {
            return Ok(());
        }
        let mut transform = ParsedTransform {
            start_x: start_x as u32,
            start_y: start_y as u32,
            plane: plane as u8,
            tx_sz: tx_sz as u8,
            x: x as u8,
            y: y as u8,
            plane_tx_type: 0,
            eob: 0,
        };
        if !b.skip {
            let t = TxBlock {
                plane,
                tx_sz,
                x4: start_x >> 2,
                y4: start_y >> 2,
            };
            let (eob, plane_tx_type) = self.coeffs(b, t)?;
            transform.eob = eob as u16;
            transform.plane_tx_type = plane_tx_type as u8;
        }
        self.parsed.transforms.push(transform);
        self.blocks.fill_lf_tx_size(
            plane,
            start_y >> 2,
            start_x >> 2,
            usize::from(at(&TX_HEIGHT, tx_sz)) >> 2,
            usize::from(at(&TX_WIDTH, tx_sz)) >> 2,
            tx_sz,
        );
        Ok(())
    }
}
