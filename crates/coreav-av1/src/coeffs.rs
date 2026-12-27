//! The coefficients of a transform block (sections 5.11.39 to 5.11.41,
//! 5.11.47 and 5.11.48): transform types, scans and levels, with the
//! coefficient contexts of 8.3.2.

use std::sync::LazyLock;

use crate::error::{Error, Result};
use crate::parsed::Level;
use crate::symbol::Symbols;
use crate::tables::{
    ADJUSTED_TX_SIZE, BR_CDF_SIZE, COEFF_BASE_CTX_OFFSET, COEFF_BASE_POS_CTX_OFFSET,
    COEFF_BASE_RANGE, DCT_DCT, DEFAULT_SCAN_4X4, DEFAULT_SCAN_4X8, DEFAULT_SCAN_4X16,
    DEFAULT_SCAN_8X4, DEFAULT_SCAN_8X8, DEFAULT_SCAN_8X16, DEFAULT_SCAN_8X32, DEFAULT_SCAN_16X4,
    DEFAULT_SCAN_16X8, DEFAULT_SCAN_16X16, DEFAULT_SCAN_16X32, DEFAULT_SCAN_32X8,
    DEFAULT_SCAN_32X16, DEFAULT_SCAN_32X32, H_ADST, H_DCT, H_FLIPADST, IDTX,
    MAG_REF_OFFSET_WITH_TX_CLASS, MCOL_SCAN_4X4, MCOL_SCAN_4X8, MCOL_SCAN_4X16, MCOL_SCAN_8X4,
    MCOL_SCAN_8X8, MCOL_SCAN_8X16, MCOL_SCAN_16X4, MCOL_SCAN_16X8, MCOL_SCAN_16X16, MODE_TO_TXFM,
    MROW_SCAN_4X4, MROW_SCAN_4X8, MROW_SCAN_4X16, MROW_SCAN_8X4, MROW_SCAN_8X8, MROW_SCAN_8X16,
    MROW_SCAN_16X4, MROW_SCAN_16X8, MROW_SCAN_16X16, NUM_BASE_LEVELS, SIG_COEF_CONTEXTS,
    SIG_COEF_CONTEXTS_EOB, SIG_REF_DIFF_OFFSET, SIG_REF_DIFF_OFFSET_NUM, TX_16X16, TX_16X64,
    TX_32X32, TX_64X16, TX_64X64, TX_CLASS_2D, TX_CLASS_HORIZ, TX_CLASS_VERT, TX_HEIGHT,
    TX_HEIGHT_LOG2, TX_SET_DCTONLY, TX_SET_INTRA_1, TX_SET_INTRA_2, TX_SIZE_SQR, TX_SIZE_SQR_UP,
    TX_SIZES_ALL, TX_TYPE_IN_SET_INTRA, TX_TYPE_INTRA_INV_SET1, TX_TYPE_INTRA_INV_SET2, TX_WIDTH,
    TX_WIDTH_LOG2, V_ADST, V_DCT, V_FLIPADST,
};
use crate::tables::{
    TX_SET_INTER_1, TX_SET_INTER_2, TX_SET_INTER_3, TX_TYPE_IN_SET_INTER, TX_TYPE_INTER_INV_SET1,
    TX_TYPE_INTER_INV_SET2, TX_TYPE_INTER_INV_SET3,
};
use crate::tile::{Block, Tile, at, at2, block_height, block_width, symbol};

/// A transform block of a plane: its size and position in 4x4 units of
/// the plane.
#[derive(Clone, Copy)]
pub(crate) struct TxBlock {
    pub(crate) plane: usize,
    pub(crate) tx_sz: usize,
    pub(crate) x4: usize,
    pub(crate) y4: usize,
}

impl<S: Symbols> Tile<'_, S> {
    /// `get_tx_set( txSz )` (5.11.48).
    fn get_tx_set(&self, b: &Block, tx_sz: usize) -> usize {
        let tx_sz_sqr = usize::from(at(&TX_SIZE_SQR, tx_sz));
        let tx_sz_sqr_up = usize::from(at(&TX_SIZE_SQR_UP, tx_sz));
        if tx_sz_sqr_up > TX_32X32 {
            TX_SET_DCTONLY
        } else if b.is_inter {
            if self.hdr.reduced_tx_set || tx_sz_sqr_up == TX_32X32 {
                TX_SET_INTER_3
            } else if tx_sz_sqr == TX_16X16 {
                TX_SET_INTER_2
            } else {
                TX_SET_INTER_1
            }
        } else if tx_sz_sqr_up == TX_32X32 {
            TX_SET_DCTONLY
        } else if self.hdr.reduced_tx_set || tx_sz_sqr == TX_16X16 {
            TX_SET_INTRA_2
        } else {
            TX_SET_INTRA_1
        }
    }

    /// `TxTypes[ y4 ][ x4 ]` at a 4x4 luma position of the block.
    fn tx_type_at(&self, b: &Block, x4: usize, y4: usize) -> usize {
        let at_block = |p: usize, start: usize| p.checked_sub(start);
        at_block(y4, b.mi_row)
            .zip(at_block(x4, b.mi_col))
            .and_then(|(r, c)| self.tx_types.get(r).and_then(|row| row.get(c)))
            .map_or(DCT_DCT, |&t| usize::from(t))
    }

    /// Sets `TxTypes` over the luma transform block `t`.
    fn set_tx_types(&mut self, b: &Block, t: TxBlock, tx_type: usize) {
        let w4 = usize::from(at(&TX_WIDTH, t.tx_sz)) >> 2;
        let h4 = usize::from(at(&TX_HEIGHT, t.tx_sz)) >> 2;
        let (Some(r), Some(c)) = (t.y4.checked_sub(b.mi_row), t.x4.checked_sub(b.mi_col)) else {
            return;
        };
        for row in self.tx_types.iter_mut().skip(r).take(h4) {
            for v in row.iter_mut().skip(c).take(w4) {
                *v = tx_type as u8;
            }
        }
    }

    /// `transform_type( x4, y4, txSz )` (5.11.47): the luma transform
    /// block's `TxType`, which it sets in `TxTypes`.
    fn transform_type(&mut self, b: &Block, t: TxBlock) -> Result<()> {
        let tx_type = self.read_tx_type(b, t.tx_sz)?;
        self.set_tx_types(b, t, tx_type);
        Ok(())
    }

    /// `inter_tx_type` or `intra_tx_type` as `TxType` (5.11.47).
    fn read_tx_type(&mut self, b: &Block, tx_sz: usize) -> Result<usize> {
        let set = self.get_tx_set(b, tx_sz);
        let qindex = if self.hdr.segmentation.enabled {
            self.qindex_ignoring_delta(b)
        } else {
            i32::from(self.hdr.quantization.base_q_idx)
        };
        if set == TX_SET_DCTONLY || qindex <= 0 {
            return Ok(DCT_DCT);
        }
        let sqr = usize::from(at(&TX_SIZE_SQR, tx_sz));
        let cdf = &mut self.cdf;
        if b.is_inter {
            let sd = &mut self.sd;
            return Ok(match set {
                TX_SET_INTER_1 => {
                    let i = symbol(sd, cdf.inter_tx_type_set1.get_mut(sqr))?;
                    usize::from(at(&TX_TYPE_INTER_INV_SET1, i))
                }
                TX_SET_INTER_2 => {
                    let i = symbol(sd, Some(&mut cdf.inter_tx_type_set2))?;
                    usize::from(at(&TX_TYPE_INTER_INV_SET2, i))
                }
                TX_SET_INTER_3 => {
                    let i = symbol(sd, cdf.inter_tx_type_set3.get_mut(sqr))?;
                    usize::from(at(&TX_TYPE_INTER_INV_SET3, i))
                }
                _ => DCT_DCT,
            });
        }
        let intra_dir = Self::intra_dir(b);
        Ok(if set == TX_SET_INTRA_1 {
            let intra_tx_type = symbol(
                &mut self.sd,
                cdf.intra_tx_type_set1
                    .get_mut(sqr)
                    .and_then(|c| c.get_mut(intra_dir)),
            )?;
            usize::from(at(&TX_TYPE_INTRA_INV_SET1, intra_tx_type))
        } else {
            let intra_tx_type = symbol(
                &mut self.sd,
                cdf.intra_tx_type_set2
                    .get_mut(sqr)
                    .and_then(|c| c.get_mut(intra_dir)),
            )?;
            usize::from(at(&TX_TYPE_INTRA_INV_SET2, intra_tx_type))
        })
    }

    /// `compute_tx_type( plane, txSz, blockX, blockY )` (5.11.40).
    fn compute_tx_type(&self, b: &Block, t: TxBlock) -> usize {
        let tx_sz_sqr_up = usize::from(at(&TX_SIZE_SQR_UP, t.tx_sz));
        if b.lossless || tx_sz_sqr_up > TX_32X32 {
            return DCT_DCT;
        }
        let tx_set = self.get_tx_set(b, t.tx_sz);
        if t.plane == 0 {
            return self.tx_type_at(b, t.x4, t.y4);
        }
        let (tx_type, in_set) = if b.is_inter {
            let x4 = b.mi_col.max(t.x4 << self.sub_x);
            let y4 = b.mi_row.max(t.y4 << self.sub_y);
            let tx_type = self.tx_type_at(b, x4, y4);
            (tx_type, at2(&TX_TYPE_IN_SET_INTER, tx_set, tx_type))
        } else {
            let tx_type = usize::from(at(&MODE_TO_TXFM, b.uv_mode));
            (tx_type, at2(&TX_TYPE_IN_SET_INTRA, tx_set, tx_type))
        };
        if in_set == 0 { DCT_DCT } else { tx_type }
    }

    /// `coeffs( plane, startX, startY, txSz )` (5.11.39): how many
    /// coefficients are not 0, which it appends to the parsed levels, and
    /// `PlaneTxType`.
    pub(crate) fn coeffs(&mut self, b: &Block, t: TxBlock) -> Result<(usize, usize)> {
        let TxBlock {
            plane,
            tx_sz,
            x4,
            y4,
        } = t;
        let w4 = usize::from(at(&TX_WIDTH, tx_sz)) >> 2;
        let h4 = usize::from(at(&TX_HEIGHT, tx_sz)) >> 2;
        let tx_sz_ctx =
            (usize::from(at(&TX_SIZE_SQR, tx_sz)) + usize::from(at(&TX_SIZE_SQR_UP, tx_sz)) + 1)
                >> 1;
        let ptype = usize::from(plane > 0);
        debug_assert!(self.quant.iter().all(|&q| q == 0));
        let mut nonzero = 0;
        let mut plane_tx_type = DCT_DCT;
        let mut cul_level = 0;
        let mut dc_category = 0;
        let all_zero_ctx = self.all_zero_ctx(b, t, w4, h4);
        let all_zero = symbol(
            &mut self.sd,
            self.cdf
                .txb_skip
                .get_mut(tx_sz_ctx)
                .and_then(|c| c.get_mut(all_zero_ctx)),
        )? == 1;
        if all_zero {
            if plane == 0 {
                self.set_tx_types(b, t, DCT_DCT);
            }
        } else {
            if plane == 0 {
                self.transform_type(b, t)?;
            }
            plane_tx_type = self.compute_tx_type(b, t);
            let tx_class = get_tx_class(plane_tx_type);
            let places = PLACES.get(tx_sz).and_then(|p| p.get(tx_class));
            let places = places.map_or(&[][..], Vec::as_slice);
            let eob = self.read_eob(tx_sz, tx_sz_ctx, ptype, tx_class)?;
            let adj = usize::from(at(&ADJUSTED_TX_SIZE, tx_sz));
            let bwl = usize::from(at(&TX_WIDTH_LOG2, adj));
            let height = usize::from(at(&TX_HEIGHT, adj));
            let br_ctx = tx_sz_ctx.min(TX_32X32);
            let (Some(base_eob), Some(base), Some(br)) = (
                self.cdf
                    .coeff_base_eob
                    .get_mut(tx_sz_ctx)
                    .and_then(|c| c.get_mut(ptype)),
                self.cdf
                    .coeff_base
                    .get_mut(tx_sz_ctx)
                    .and_then(|c| c.get_mut(ptype)),
                self.cdf
                    .coeff_br
                    .get_mut(br_ctx)
                    .and_then(|c| c.get_mut(ptype)),
            ) else {
                return Err(Error::Invalid("a symbol's context is out of range"));
            };
            let cdfs = LevelCdfs { base_eob, base, br };
            let places = places.get(..eob).unwrap_or(places);
            let read = match tx_class {
                TX_CLASS_2D => read_levels::<S, TX_CLASS_2D>,
                TX_CLASS_HORIZ => read_levels::<S, TX_CLASS_HORIZ>,
                _ => read_levels::<S, TX_CLASS_VERT>,
            };
            let eob_ctx = coeff_base_eob_ctx(eob - 1, bwl, height);
            let start = self.parsed.levels.len();
            self.parsed
                .levels
                .resize(start + places.len(), Level::default());
            let levels = self.parsed.levels.get_mut(start..).unwrap_or_default();
            nonzero = read(&mut self.sd, cdfs, &mut self.quant, levels, places, eob_ctx)?;
            self.parsed.levels.truncate(start + nonzero);
            // Every scan starts at position 0, so only the last level read may
            // be that of the DC coefficient, whose sign comes first.
            let dc_sign_ctx = match self.parsed.levels.last() {
                Some(level) if level.position() == 0 => self.dc_sign_ctx(t, w4, h4),
                _ => 0,
            };
            let levels = self.parsed.levels.get_mut(start..).unwrap_or_default();
            let dc_sign = self.cdf.dc_sign.get_mut(ptype);
            let dc_sign = dc_sign.and_then(|c| c.get_mut(dc_sign_ctx));
            (cul_level, dc_category) =
                read_signs(&mut self.sd, dc_sign, &mut self.quant, levels, bwl)?;
        }
        let set = |ctx: &mut [Vec<u8>; 3], start: usize, len: usize, value: u8| {
            if let Some(ctx) = ctx
                .get_mut(plane)
                .and_then(|p| p.get_mut(start..start + len))
            {
                ctx.fill(value);
            }
        };
        set(&mut self.above_level, x4, w4, cul_level as u8);
        set(&mut self.above_dc, x4, w4, dc_category);
        set(&mut self.left_level, y4, h4, cul_level as u8);
        set(&mut self.left_dc, y4, h4, dc_category);
        Ok((nonzero, plane_tx_type))
    }

    /// `eob_pt_*`, `eob_extra` and `eob_extra_bit` (5.11.39): `eob`.
    fn read_eob(
        &mut self,
        tx_sz: usize,
        tx_sz_ctx: usize,
        ptype: usize,
        tx_class: usize,
    ) -> Result<usize> {
        let eob_multisize = usize::from(at(&TX_WIDTH_LOG2, tx_sz)).min(5)
            + usize::from(at(&TX_HEIGHT_LOG2, tx_sz)).min(5)
            - 4;
        let ctx = usize::from(tx_class != TX_CLASS_2D);
        let sd = &mut self.sd;
        let cdf = &mut self.cdf;
        let eob_pt = 1 + match eob_multisize {
            0 => symbol(sd, cdf.eob_pt16.get_mut(ptype).and_then(|c| c.get_mut(ctx)))?,
            1 => symbol(sd, cdf.eob_pt32.get_mut(ptype).and_then(|c| c.get_mut(ctx)))?,
            2 => symbol(sd, cdf.eob_pt64.get_mut(ptype).and_then(|c| c.get_mut(ctx)))?,
            3 => symbol(
                sd,
                cdf.eob_pt128.get_mut(ptype).and_then(|c| c.get_mut(ctx)),
            )?,
            4 => symbol(
                sd,
                cdf.eob_pt256.get_mut(ptype).and_then(|c| c.get_mut(ctx)),
            )?,
            5 => symbol(sd, cdf.eob_pt512.get_mut(ptype))?,
            _ => symbol(sd, cdf.eob_pt1024.get_mut(ptype))?,
        };
        let mut eob = if eob_pt < 2 {
            eob_pt
        } else {
            (1 << (eob_pt - 2)) + 1
        };
        if eob_pt >= 3 {
            let eob_shift = eob_pt - 3;
            let eob_extra = symbol(
                sd,
                cdf.eob_extra
                    .get_mut(tx_sz_ctx)
                    .and_then(|c| c.get_mut(ptype))
                    .and_then(|c| c.get_mut(eob_pt - 3)),
            )?;
            if eob_extra == 1 {
                eob += 1 << eob_shift;
            }
            for i in 1..eob_pt - 2 {
                let eob_shift = eob_pt - 2 - 1 - i;
                if sd.read_literal(1) == 1 {
                    eob += 1 << eob_shift;
                }
            }
        }
        Ok(eob)
    }

    /// The context of `all_zero` (8.3.2).
    fn all_zero_ctx(&self, b: &Block, t: TxBlock, w4: usize, h4: usize) -> usize {
        let (sx, sy) = self.subsampling(t.plane);
        let max_x4 = self.mi_cols >> sx;
        let max_y4 = self.mi_rows >> sy;
        let w = usize::from(at(&TX_WIDTH, t.tx_sz));
        let h = usize::from(at(&TX_HEIGHT, t.tx_sz));
        let bsize = self.residual_size(b.mi_size, t.plane);
        let bw = block_width(bsize);
        let bh = block_height(bsize);
        let above = self.above_level.get(t.plane).map_or(&[][..], Vec::as_slice);
        let left = self.left_level.get(t.plane).map_or(&[][..], Vec::as_slice);
        if t.plane == 0 {
            let mut top = 0;
            let mut lft = 0;
            for k in 0..w4 {
                if t.x4 + k < max_x4 {
                    top = top.max(at(above, t.x4 + k));
                }
            }
            for k in 0..h4 {
                if t.y4 + k < max_y4 {
                    lft = lft.max(at(left, t.y4 + k));
                }
            }
            if bw == w && bh == h {
                0
            } else if top == 0 && lft == 0 {
                1
            } else if top == 0 || lft == 0 {
                2 + usize::from(top.max(lft) > 3)
            } else if top.max(lft) <= 3 {
                4
            } else if top.min(lft) <= 3 {
                5
            } else {
                6
            }
        } else {
            let above_dc = self.above_dc.get(t.plane).map_or(&[][..], Vec::as_slice);
            let left_dc = self.left_dc.get(t.plane).map_or(&[][..], Vec::as_slice);
            let mut a = 0;
            let mut l = 0;
            for i in 0..w4 {
                if t.x4 + i < max_x4 {
                    a |= at(above, t.x4 + i) | at(above_dc, t.x4 + i);
                }
            }
            for i in 0..h4 {
                if t.y4 + i < max_y4 {
                    l |= at(left, t.y4 + i) | at(left_dc, t.y4 + i);
                }
            }
            let mut ctx = usize::from(a != 0) + usize::from(l != 0) + 7;
            if bw * bh > w * h {
                ctx += 3;
            }
            ctx
        }
    }

    /// The context of `dc_sign` (8.3.2).
    fn dc_sign_ctx(&self, t: TxBlock, w4: usize, h4: usize) -> usize {
        let (sx, sy) = self.subsampling(t.plane);
        let max_x4 = self.mi_cols >> sx;
        let max_y4 = self.mi_rows >> sy;
        let above = self.above_dc.get(t.plane).map_or(&[][..], Vec::as_slice);
        let left = self.left_dc.get(t.plane).map_or(&[][..], Vec::as_slice);
        let mut dc_sign = 0i32;
        let mut count = |sign: u8| match sign {
            1 => dc_sign -= 1,
            2 => dc_sign += 1,
            _ => {}
        };
        for k in 0..w4 {
            if t.x4 + k < max_x4 {
                count(at(above, t.x4 + k));
            }
        }
        for k in 0..h4 {
            if t.y4 + k < max_y4 {
                count(at(left, t.y4 + k));
            }
        }
        match dc_sign {
            ..0 => 1,
            1.. => 2,
            0 => 0,
        }
    }
}

/// The columns of `Tile::quant`: 32, and a border of the 4 the contexts reach
/// past a transform block.
const QUANT_STRIDE: usize = 32 + 4;
/// The size of `Tile::quant`, with a border of 4 rows.
pub(crate) const QUANT_SIZE: usize = QUANT_STRIDE * (32 + 4);
/// The values of `Tile::quant` from a coefficient to the last one its
/// contexts reach.
const QUANT_REACH: usize = 4 * QUANT_STRIDE + 1;

/// The place in `Tile::quant` of the coefficient at `pos` of a transform
/// block `1 << bwl` wide.
fn quant_index(pos: usize, bwl: usize) -> usize {
    pos + (pos >> bwl) * (QUANT_STRIDE - (1 << bwl))
}

/// The steps in `Tile::quant` from a coefficient to those its context adds up.
#[expect(clippy::indexing_slicing, reason = "evaluated when compiling")]
const fn steps<const N: usize>(offsets: &[[[u8; 2]; N]; 3]) -> [[usize; N]; 3] {
    let mut steps = [[0; N]; 3];
    let mut i = 0;
    while i < 3 * N {
        let [row, col] = offsets[i / N][i % N];
        steps[i / N][i % N] = row as usize * QUANT_STRIDE + col as usize;
        i += 1;
    }
    steps
}

/// `Sig_Ref_Diff_Offset` and `Mag_Ref_Offset_With_Tx_Class` as steps.
const BASE_STEPS: [[usize; SIG_REF_DIFF_OFFSET_NUM]; 3] = steps(&SIG_REF_DIFF_OFFSET);
const BR_STEPS: [[usize; 3]; 3] = steps(&MAG_REF_OFFSET_WITH_TX_CLASS);

/// The CDF arrays of the levels of a transform size and plane type.
struct LevelCdfs<'a> {
    base_eob: &'a mut [[u16; 4]; SIG_COEF_CONTEXTS_EOB],
    base: &'a mut [[u16; 5]; SIG_COEF_CONTEXTS],
    br: &'a mut [[u16; 5]; 21],
}

/// A coefficient's position, its place in `Tile::quant` and what its place
/// adds to the contexts of `coeff_base` and `coeff_br` (8.3.2).
#[derive(Clone, Copy)]
struct Place(u32);

impl Place {
    fn new(pos: usize, index: usize, base: u8, br: u8) -> Place {
        debug_assert!(pos < 1 << 10 && index < 1 << 11 && base < 1 << 6 && br < 1 << 5);
        Place(pos as u32 | (index as u32) << 10 | u32::from(base) << 21 | u32::from(br) << 27)
    }

    #[inline]
    fn position(self) -> usize {
        (self.0 & 0x3FF) as usize
    }

    #[inline]
    fn index(self) -> usize {
        (self.0 >> 10 & 0x7FF) as usize
    }

    #[inline]
    fn base(self) -> usize {
        (self.0 >> 21 & 0x3F) as usize
    }

    #[inline]
    fn br(self) -> usize {
        (self.0 >> 27) as usize
    }
}

/// The places of the scan (5.11.41) of each transform size and class.
static PLACES: LazyLock<[[Vec<Place>; 3]; TX_SIZES_ALL]> = LazyLock::new(|| {
    std::array::from_fn(|tx_sz| std::array::from_fn(|tx_class| places(tx_sz, tx_class)))
});

fn places(tx_sz: usize, tx_class: usize) -> Vec<Place> {
    let bwl = usize::from(at(&TX_WIDTH_LOG2, at(&ADJUSTED_TX_SIZE, tx_sz).into()));
    let offsets = at(&COEFF_BASE_CTX_OFFSET, tx_sz);
    let tx_type = match tx_class {
        TX_CLASS_2D => DCT_DCT,
        TX_CLASS_HORIZ => H_DCT,
        _ => V_DCT,
    };
    let place = |&pos: &u16| {
        let pos = usize::from(pos);
        let row = pos >> bwl;
        let col = pos - (row << bwl);
        let (base, first) = match tx_class {
            TX_CLASS_2D => (at2(&offsets, row.min(4), col.min(4)), row < 2 && col < 2),
            TX_CLASS_HORIZ => (at(&COEFF_BASE_POS_CTX_OFFSET, col.min(2)), col == 0),
            _ => (at(&COEFF_BASE_POS_CTX_OFFSET, row.min(2)), row == 0),
        };
        let br = match pos {
            0 => 0,
            _ if first => 7,
            _ => 14,
        };
        Place::new(pos, quant_index(pos, bwl), base, br)
    };
    get_scan(tx_sz, tx_type).iter().map(place).collect()
}

/// A level as `Tile::quant` holds it: at most 15 in the low byte, and at most
/// 3 in the high one, so that the levels a context adds up need no limit.
fn both_limits(level: usize) -> u16 {
    (level | level.min(3) << 8) as u16
}

/// Reads the levels, up to 15, of the coefficients at `places` into `quant`,
/// last to first (5.11.39), for a transform type of class `CLASS`. Those that
/// are not 0 also go to the start of `levels`, which is as long as `places`:
/// how many.
fn read_levels<S: Symbols, const CLASS: usize>(
    sd: &mut S,
    cdfs: LevelCdfs<'_>,
    quant: &mut [u16],
    levels: &mut [Level],
    places: &[Place],
    eob_ctx: usize,
) -> Result<usize> {
    let mut nonzero = 0;
    let mut last = true;
    for place in places.iter().rev() {
        let near = quant
            .get_mut(place.index()..)
            .and_then(|quant| quant.first_chunk_mut::<QUANT_REACH>())
            .ok_or(Error::Invalid(
                "a coefficient is outside its transform block",
            ))?;
        let mut level = if last {
            last = false;
            symbol(sd, cdfs.base_eob.get_mut(eob_ctx))? + 1
        } else {
            let ctx = coeff_base_ctx::<CLASS>(near, *place);
            symbol(sd, cdfs.base.get_mut(ctx))?
        };
        if level > NUM_BASE_LEVELS {
            let ctx = coeff_br_ctx::<CLASS>(near, *place);
            for _ in 0..COEFF_BASE_RANGE / (BR_CDF_SIZE - 1) {
                let coeff_br = symbol(sd, cdfs.br.get_mut(ctx))?;
                level += coeff_br;
                if coeff_br < BR_CDF_SIZE - 1 {
                    break;
                }
            }
        }
        near[0] = both_limits(level);
        // Without a branch on the level, which is hard to predict.
        if let Some(to) = levels.get_mut(nonzero) {
            *to = Level::new(place.position(), level as u32, false);
        }
        nonzero += usize::from(level != 0);
    }
    Ok(nonzero)
}

/// Reads the signs of `levels`, which `read_levels` left last to first, and
/// what the large ones have above 14, first to last (5.11.39), and clears
/// `quant`: `culLevel` and `dcCategory`.
fn read_signs<S: Symbols>(
    sd: &mut S,
    mut dc_sign: Option<&mut [u16; 3]>,
    quant: &mut [u16],
    levels: &mut [Level],
    bwl: usize,
) -> Result<(u32, u8)> {
    let mut cul_level = 0;
    let mut dc_category = 0;
    for level in levels.iter_mut().rev() {
        let pos = level.position();
        let mut q = level.magnitude();
        let sign = if pos == 0 {
            let sign = symbol(sd, dc_sign.take())? == 1;
            dc_category = if sign { 1 } else { 2 };
            sign
        } else {
            sd.read_bool()
        };
        if q > (NUM_BASE_LEVELS + COEFF_BASE_RANGE) as u32 {
            let mut length = 0;
            loop {
                length += 1;
                if sd.read_bool() {
                    break;
                }
                if length == 20 {
                    return Err(Error::Invalid(
                        "a coefficient's golomb_length_bit is 0 at length 20",
                    ));
                }
            }
            let mut x = 1;
            for _ in 0..length - 1 {
                x = (x << 1) | u32::from(sd.read_bool());
            }
            q = x + (COEFF_BASE_RANGE + NUM_BASE_LEVELS) as u32;
        }
        q &= 0xFFFFF;
        cul_level += q;
        *level = Level::new(pos, q, sign);
        if let Some(slot) = quant.get_mut(quant_index(pos, bwl)) {
            *slot = 0;
        }
    }
    Ok((cul_level.min(63), dc_category))
}

/// `get_coeff_base_ctx( )` (8.3.2) for a coefficient other than the last
/// nonzero one, from which `near` starts.
#[inline(always)]
fn coeff_base_ctx<const CLASS: usize>(near: &[u16; QUANT_REACH], place: Place) -> usize {
    if CLASS == TX_CLASS_2D && place.position() == 0 {
        return 0;
    }
    let steps = at(&BASE_STEPS, CLASS);
    let mag = steps.iter().map(|&step| at(near, step)).sum::<u16>() >> 8;
    usize::from((mag + 1) >> 1).min(4) + place.base()
}

/// The context of `coeff_br` (8.3.2) for the coefficient from which `near`
/// starts.
#[inline(always)]
fn coeff_br_ctx<const CLASS: usize>(near: &[u16; QUANT_REACH], place: Place) -> usize {
    let steps = at(&BR_STEPS, CLASS);
    let mag = steps.iter().map(|&step| at(near, step)).sum::<u16>() & 0xFF;
    usize::from((mag + 1) >> 1).min(6) + place.br()
}

/// `get_coeff_base_ctx( )` (8.3.2) for the last nonzero coefficient, as
/// `coeff_base_eob` reads it: its result less `SIG_COEF_CONTEXTS -
/// SIG_COEF_CONTEXTS_EOB`.
fn coeff_base_eob_ctx(c: usize, bwl: usize, height: usize) -> usize {
    let ctx = if c == 0 {
        SIG_COEF_CONTEXTS - 4
    } else if c <= (height << bwl) / 8 {
        SIG_COEF_CONTEXTS - 3
    } else if c <= (height << bwl) / 4 {
        SIG_COEF_CONTEXTS - 2
    } else {
        SIG_COEF_CONTEXTS - 1
    };
    ctx + SIG_COEF_CONTEXTS_EOB - SIG_COEF_CONTEXTS
}

/// `get_tx_class( txType )` (8.3.2).
fn get_tx_class(tx_type: usize) -> usize {
    match tx_type {
        V_DCT | V_ADST | V_FLIPADST => TX_CLASS_VERT,
        H_DCT | H_ADST | H_FLIPADST => TX_CLASS_HORIZ,
        _ => TX_CLASS_2D,
    }
}

/// `get_scan( txSz )` (5.11.41) for `PlaneTxType`.
fn get_scan(tx_sz: usize, plane_tx_type: usize) -> &'static [u16] {
    if tx_sz == TX_16X64 {
        return &DEFAULT_SCAN_16X32;
    }
    if tx_sz == TX_64X16 {
        return &DEFAULT_SCAN_32X16;
    }
    if usize::from(at(&TX_SIZE_SQR_UP, tx_sz)) == TX_64X64 {
        return &DEFAULT_SCAN_32X32;
    }
    let w = at(&TX_WIDTH, tx_sz);
    let h = at(&TX_HEIGHT, tx_sz);
    let default: &'static [u16] = match (w, h) {
        (4, 4) => &DEFAULT_SCAN_4X4,
        (4, 8) => &DEFAULT_SCAN_4X8,
        (8, 4) => &DEFAULT_SCAN_8X4,
        (8, 8) => &DEFAULT_SCAN_8X8,
        (8, 16) => &DEFAULT_SCAN_8X16,
        (16, 8) => &DEFAULT_SCAN_16X8,
        (16, 16) => &DEFAULT_SCAN_16X16,
        (16, 32) => &DEFAULT_SCAN_16X32,
        (32, 16) => &DEFAULT_SCAN_32X16,
        (4, 16) => &DEFAULT_SCAN_4X16,
        (16, 4) => &DEFAULT_SCAN_16X4,
        (8, 32) => &DEFAULT_SCAN_8X32,
        (32, 8) => &DEFAULT_SCAN_32X8,
        _ => &DEFAULT_SCAN_32X32,
    };
    if plane_tx_type == IDTX {
        return default;
    }
    let prefer_row = matches!(plane_tx_type, V_DCT | V_ADST | V_FLIPADST);
    let prefer_col = matches!(plane_tx_type, H_DCT | H_ADST | H_FLIPADST);
    if prefer_row {
        match (w, h) {
            (4, 4) => &MROW_SCAN_4X4,
            (4, 8) => &MROW_SCAN_4X8,
            (8, 4) => &MROW_SCAN_8X4,
            (8, 8) => &MROW_SCAN_8X8,
            (8, 16) => &MROW_SCAN_8X16,
            (16, 8) => &MROW_SCAN_16X8,
            (16, 16) => &MROW_SCAN_16X16,
            (4, 16) => &MROW_SCAN_4X16,
            _ => &MROW_SCAN_16X4,
        }
    } else if prefer_col {
        match (w, h) {
            (4, 4) => &MCOL_SCAN_4X4,
            (4, 8) => &MCOL_SCAN_4X8,
            (8, 4) => &MCOL_SCAN_8X4,
            (8, 8) => &MCOL_SCAN_8X8,
            (8, 16) => &MCOL_SCAN_8X16,
            (16, 8) => &MCOL_SCAN_16X8,
            (16, 16) => &MCOL_SCAN_16X16,
            (4, 16) => &MCOL_SCAN_4X16,
            _ => &MCOL_SCAN_16X4,
        }
    } else {
        default
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Chooses each symbol at random and keeps which array was read, by the
    /// mark in its first value.
    struct Marks {
        state: u64,
        high: bool,
        read: Vec<(u16, usize)>,
    }

    impl Marks {
        fn below(&mut self, n: usize) -> usize {
            self.state ^= self.state << 13;
            self.state ^= self.state >> 7;
            self.state ^= self.state << 17;
            (self.state % n as u64) as usize
        }
    }

    impl Symbols for Marks {
        fn read_symbol(&mut self, cdf: &mut [u16]) -> usize {
            let n = cdf.len() - 1;
            let value = if self.high && self.below(4) > 0 {
                n - 1
            } else {
                self.below(n)
            };
            self.read.push((cdf[0], value));
            value
        }
        fn exhausted(&self) -> bool {
            false
        }
    }

    const EOB: u16 = 1000;
    const BASE: u16 = 2000;
    const BR: u16 = 3000;

    /// The neighbours of `Sig_Ref_Diff_Offset` and
    /// `Mag_Ref_Offset_With_Tx_Class` inside a `w` by `h` block, added up.
    fn mag(quant: &[i32], (w, h): (usize, usize), pos: usize, by: &[[usize; 2]], most: i32) -> i32 {
        by.iter()
            .map(|&[r, c]| (pos / w + r, pos % w + c))
            .filter(|&(r, c)| r < h && c < w)
            .map(|(r, c)| quant[r * w + c].min(most))
            .sum()
    }

    /// Every array `read_levels` reads, against `get_coeff_base_ctx( )` and
    /// the context of `coeff_br` as 8.3.2 writes them.
    #[test]
    fn level_contexts_match_the_spec() {
        const SIG: [[[usize; 2]; 5]; 3] = [
            [[0, 1], [1, 0], [1, 1], [0, 2], [2, 0]],
            [[0, 1], [1, 0], [0, 2], [0, 3], [0, 4]],
            [[0, 1], [1, 0], [2, 0], [3, 0], [4, 0]],
        ];
        const MAG: [[[usize; 2]; 3]; 3] = [
            [[0, 1], [1, 0], [1, 1]],
            [[0, 1], [1, 0], [0, 2]],
            [[0, 1], [1, 0], [2, 0]],
        ];
        let mut sd = Marks {
            state: 0x9e37_79b9_7f4a_7c15,
            high: false,
            read: Vec::new(),
        };
        let mut base_eob: [[u16; 4]; SIG_COEF_CONTEXTS_EOB] =
            core::array::from_fn(|i| [EOB + i as u16, 0, 0, 0]);
        let mut base: [[u16; 5]; SIG_COEF_CONTEXTS] =
            core::array::from_fn(|i| [BASE + i as u16, 0, 0, 0, 0]);
        let mut br: [[u16; 5]; 21] = core::array::from_fn(|i| [BR + i as u16, 0, 0, 0, 0]);
        let mut grid = vec![0u16; QUANT_SIZE];
        for (tx_sz, offsets) in COEFF_BASE_CTX_OFFSET.iter().enumerate() {
            let w = usize::from(at(&TX_WIDTH, tx_sz)).min(32);
            let h = usize::from(at(&TX_HEIGHT, tx_sz)).min(32);
            let bwl = w.ilog2() as usize;
            for tx_type in 0..16 {
                let class = get_tx_class(tx_type);
                if w.max(h) == 32 && class != TX_CLASS_2D {
                    continue;
                }
                let scan = get_scan(tx_sz, tx_type);
                assert_eq!((scan.len(), scan[0]), (w * h, 0));
                let places = &PLACES[tx_sz][class];
                let positions = places.iter().map(|p| p.position() as u16);
                assert!(positions.eq(scan.iter().copied()), "{tx_sz} {tx_type}");
                for round in 0..60 {
                    let eob = if round == 0 {
                        w * h
                    } else {
                        1 + sd.below(w * h)
                    };
                    sd.high = round % 2 == 0;
                    sd.read.clear();
                    let cdfs = LevelCdfs {
                        base_eob: &mut base_eob,
                        base: &mut base,
                        br: &mut br,
                    };
                    let read = match class {
                        TX_CLASS_2D => read_levels::<Marks, TX_CLASS_2D>,
                        TX_CLASS_HORIZ => read_levels::<Marks, TX_CLASS_HORIZ>,
                        _ => read_levels::<Marks, TX_CLASS_VERT>,
                    };
                    let eob_ctx = coeff_base_eob_ctx(eob - 1, bwl, h);
                    let taken = &scan[..eob];
                    let mut levels = vec![Level::default(); eob];
                    let nonzero = read(
                        &mut sd,
                        cdfs,
                        &mut grid,
                        &mut levels,
                        &places[..eob],
                        eob_ctx,
                    )
                    .unwrap();
                    let mut quant = vec![0i32; w * h];
                    let mut reads = sd.read.iter();
                    for (c, &pos) in taken.iter().enumerate().rev() {
                        let pos = usize::from(pos);
                        let (row, col) = (pos / w, pos % w);
                        let (mark, value) = *reads.next().unwrap();
                        let mut level = value as i32;
                        if c == eob - 1 {
                            let ctx = match c {
                                0 => 0,
                                _ if c <= w * h / 8 => 1,
                                _ if c <= w * h / 4 => 2,
                                _ => 3,
                            };
                            assert_eq!(mark, EOB + ctx);
                            level += 1;
                        } else {
                            let ctx = (mag(&quant, (w, h), pos, &SIG[class], 3) + 1) / 2;
                            let ctx = ctx.min(4) as usize;
                            let ctx = match class {
                                TX_CLASS_2D if pos == 0 => 0,
                                TX_CLASS_2D => ctx + usize::from(offsets[row.min(4)][col.min(4)]),
                                TX_CLASS_VERT => ctx + 26 + 5 * row.min(2),
                                _ => ctx + 26 + 5 * col.min(2),
                            };
                            assert_eq!(mark, BASE + ctx as u16, "{tx_sz} {tx_type} {pos}");
                        }
                        if level > 2 {
                            let ctx = ((mag(&quant, (w, h), pos, &MAG[class], 15) + 1) / 2).min(6);
                            let near = match class {
                                TX_CLASS_2D => row < 2 && col < 2,
                                TX_CLASS_HORIZ => col == 0,
                                _ => row == 0,
                            };
                            let ctx = match pos {
                                0 => ctx,
                                _ if near => ctx + 7,
                                _ => ctx + 14,
                            };
                            for _ in 0..4 {
                                let (mark, value) = *reads.next().unwrap();
                                assert_eq!(mark, BR + ctx as u16, "{tx_sz} {tx_type} {pos}");
                                level += value as i32;
                                if value < 3 {
                                    break;
                                }
                            }
                        }
                        quant[pos] = level;
                    }
                    assert!(reads.next().is_none());
                    let levels = levels[..nonzero].iter().rev();
                    let levels: Vec<_> = levels.map(|l| (l.position(), l.magnitude())).collect();
                    let want = taken.iter().map(|&pos| usize::from(pos));
                    let want = want.map(|pos| (pos, quant[pos] as u32));
                    assert_eq!(levels, want.filter(|&(_, q)| q != 0).collect::<Vec<_>>());
                    for (pos, &level) in quant.iter().enumerate() {
                        let slot = &mut grid[quant_index(pos, bwl)];
                        assert_eq!(i32::from(*slot), level | level.min(3) << 8);
                        *slot = 0;
                    }
                    assert!(grid.iter().all(|&level| level == 0));
                }
            }
        }
    }

    /// Gives the bits it is made of, and keeps the first value of each array.
    struct Script {
        bits: Vec<u8>,
        read: Vec<u16>,
    }

    impl Symbols for Script {
        fn read_symbol(&mut self, cdf: &mut [u16]) -> usize {
            self.read.push(cdf[0]);
            usize::from(self.bits.remove(0))
        }
        fn exhausted(&self) -> bool {
            false
        }
    }

    /// Positions and levels, `culLevel`, `dcCategory` and the arrays read.
    type Signed = (Vec<(usize, i64)>, u32, u8, Vec<u16>);

    /// The levels at positions of a block 4 wide after their signs, with what
    /// `read_signs` returns.
    fn signed(bits: &[&[u8]], levels: &[(usize, u32)]) -> Result<Signed> {
        let mut sd = Script {
            bits: bits.concat(),
            read: Vec::new(),
        };
        let mut quant = vec![0; QUANT_SIZE];
        for &(pos, level) in levels {
            quant[quant_index(pos, 2)] = both_limits(level as usize);
        }
        let mut levels: Vec<_> = levels
            .iter()
            .map(|&(pos, level)| Level::new(pos, level, false))
            .collect();
        let mut dc_sign = [7, 1 << 15, 0];
        let (cul_level, dc_category) =
            read_signs(&mut sd, Some(&mut dc_sign), &mut quant, &mut levels, 2)?;
        assert!(sd.bits.is_empty() && quant.iter().all(|&q| q == 0));
        let value = |l: &Level| {
            let magnitude = i64::from(l.magnitude());
            (
                l.position(),
                if l.is_negative() {
                    -magnitude
                } else {
                    magnitude
                },
            )
        };
        let levels = levels.iter().map(value).collect();
        Ok((levels, cul_level, dc_category, sd.read))
    }

    /// The second loop over the coefficients in 5.11.39, by hand.
    #[test]
    fn signs_and_large_levels_by_hand() {
        const BOOL: u16 = 1 << 14;
        // The DC coefficient: its sign, a length of 3, and 0b10 after the one.
        let (levels, cul_level, dc_category, read) = signed(
            &[&[1], &[0, 0, 1, 1, 0], &[0], &[1], &[1]],
            &[(5, 15), (4, 3), (0, 15)],
        )
        .unwrap();
        assert_eq!(levels, [(5, -15), (4, 3), (0, -20)]);
        assert_eq!((cul_level, dc_category), (38, 1));
        assert_eq!(read[0], 7);
        assert!(read[1..].iter().all(|&mark| mark == BOOL));

        let (levels, cul_level, dc_category, _) = signed(&[&[0]], &[(0, 14)]).unwrap();
        assert_eq!((levels, cul_level, dc_category), (vec![(0, 14)], 14, 2));

        let (levels, _, dc_category, read) = signed(&[&[1]], &[(4, 1)]).unwrap();
        assert_eq!((levels, dc_category, read), (vec![(4, -1)], 0, vec![BOOL]));

        // The longest, with 20 bits kept: 2^20 - 1 + 14, and 2^19 + 14.
        let longest = [&[0][..], &[0; 19], &[1], &[1; 19]];
        let (levels, cul_level, ..) = signed(&longest, &[(1, 15)]).unwrap();
        assert_eq!((levels, cul_level), (vec![(1, 13)], 13));
        let long = [&[0][..], &[0; 19], &[1], &[0; 19]];
        let (levels, cul_level, ..) = signed(&long, &[(1, 15)]).unwrap();
        assert_eq!((levels, cul_level), (vec![(1, (1 << 19) + 14)], 63));
        // 2^20 - 14 + 14 keeps no bit: a level of 0, and still a `dcCategory`.
        let none = [&[0][..], &[0; 19], &[1], &[1; 15], &[0, 0, 1, 0]];
        let (levels, cul_level, dc_category, _) = signed(&none, &[(0, 15)]).unwrap();
        assert_eq!((levels, cul_level, dc_category), (vec![(0, 0)], 0, 2));
        assert!(signed(&[&[0], &[0; 20]], &[(1, 15)]).is_err());
    }
}
