//! Motion vectors: the reference motion vector stack (7.10.2), the motion
//! vector syntax (5.11.26, 5.11.31, 5.11.32) and its conformance
//! requirement (6.10.25). The stack is built for single and compound
//! prediction from the frame's per-4x4 mode info and, with
//! `use_ref_frame_mvs`, the motion field of the reference frames.

use crate::blocks::{ModeInfo, TileBlocks};
use crate::error::{Error, Result};
use crate::frame::FrameHeader;
use crate::mfmv::MotionField;
use crate::symbol::Symbols;
use crate::tables::{
    BLOCK_8X8, BLOCK_64X64, BLOCK_128X128, CLASS0_SIZE, GLOBAL_GLOBALMV, GLOBALMV, INTRA_FRAME,
    INTRABC_DELAY_PIXELS, INTRABC_DELAY_SB64, MAX_REF_MV_STACK_SIZE, MI_SIZE, MV_BORDER,
    MV_CLASS_0, MV_INTRABC_CONTEXT, NEAR_NEWMV, NEAREST_NEWMV, NEW_NEARESTMV, NEW_NEARMV,
    NEW_NEWMV, NEWMV, NUM_4X4_BLOCKS_HIGH, NUM_4X4_BLOCKS_WIDE, REF_CAT_LEVEL, TRANSLATION,
    WARPEDMODEL_PREC_BITS,
};
use crate::tile::{Block, Tile, at, block_height, block_width, symbol};

/// A motion vector: its row and column components, in eighths of a luma
/// sample.
pub(crate) type Mv = [i32; 2];

/// `NONE`, the value of `RefFrame[ 1 ]` for single prediction.
pub(crate) const NONE: i8 = -1;

/// `MV_JOINT_HNZVZ`, `MV_JOINT_HZVNZ` and `MV_JOINT_HNZVNZ` (6.10.29).
const MV_JOINT_HNZVZ: usize = 1;
const MV_JOINT_HZVNZ: usize = 2;
const MV_JOINT_HNZVNZ: usize = 3;

/// The block and tile the stack is built for, and the frame's arrays it
/// reads candidates from.
pub(crate) struct Search<'a> {
    pub(crate) blocks: &'a TileBlocks,
    pub(crate) hdr: &'a FrameHeader,
    pub(crate) mi_row: usize,
    pub(crate) mi_col: usize,
    pub(crate) mi_size: usize,
    pub(crate) mi_rows: usize,
    pub(crate) mi_cols: usize,
    pub(crate) mi_row_start: usize,
    pub(crate) mi_row_end: usize,
    pub(crate) mi_col_start: usize,
    pub(crate) mi_col_end: usize,
    /// `RefFrame`.
    pub(crate) ref_frame: [i8; 2],
    /// `MotionFieldMvs`, when the frame has `use_ref_frame_mvs`.
    pub(crate) motion_field: Option<&'a MotionField>,
}

/// One entry of the stack: `RefStackMv[ idx ]` and `WeightStack[ idx ]`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct Candidate {
    pub(crate) mv: [Mv; 2],
    pub(crate) weight: u32,
}

/// What the find MV stack process (7.10.2) gives: the candidates and the
/// contexts of the inter mode syntax.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct MvStack {
    /// `NumMvFound`.
    pub(crate) num_mv_found: usize,
    /// `RefStackMv` and `WeightStack`. Entries 0 and 1 are always
    /// written, the others up to `NumMvFound`.
    pub(crate) stack: [Candidate; MAX_REF_MV_STACK_SIZE],
    /// `GlobalMvs`.
    pub(crate) global_mvs: [Mv; 2],
    /// `DrlCtxStack`.
    pub(crate) drl_ctx_stack: [u8; MAX_REF_MV_STACK_SIZE],
    /// `NewMvContext`.
    pub(crate) new_mv_context: usize,
    /// `RefMvContext`.
    pub(crate) ref_mv_context: usize,
    /// `ZeroMvContext`.
    pub(crate) zero_mv_context: usize,
    new_mv_count: usize,
    found_match: bool,
}

impl MvStack {
    /// `RefStackMv[ idx ][ list ]`.
    pub(crate) fn ref_stack_mv(&self, idx: usize, list: usize) -> Mv {
        self.stack.get(idx).map_or([0, 0], |c| at(&c.mv, list))
    }

    fn weight(&self, idx: usize) -> u32 {
        self.stack.get(idx).map_or(0, |c| c.weight)
    }

    /// Adds `weight` to the found candidate whose first `lists` motion
    /// vectors equal `mv`'s, or else adds `mv` with `weight` while
    /// fewer than `MAX_REF_MV_STACK_SIZE` are found.
    fn add(&mut self, mv: [Mv; 2], lists: usize, weight: u32) {
        let same = |c: &Candidate| c.mv.iter().zip(&mv).take(lists).all(|(a, b)| a == b);
        if let Some(c) = self
            .stack
            .iter_mut()
            .take(self.num_mv_found)
            .find(|c| same(c))
        {
            c.weight += weight;
        } else {
            self.push(mv, weight);
        }
    }

    /// Writes entry `NumMvFound` and counts it, while there is room.
    fn push(&mut self, mv: [Mv; 2], weight: u32) {
        if let Some(c) = self.stack.get_mut(self.num_mv_found) {
            *c = Candidate { mv, weight };
            self.num_mv_found += 1;
        }
    }
}

/// `Clip3( x, y, z )` (4.7), narrowed to a motion vector component.
fn clip3(x: i64, y: i64, z: i64) -> i32 {
    let v = if z < x {
        x
    } else if z > y {
        y
    } else {
        z
    };
    v.clamp(i32::MIN.into(), i32::MAX.into()) as i32
}

/// `Round2Signed( x, n )` (4.7).
fn round2signed(x: i64, n: u32) -> i64 {
    let round2 = |x: i64| (x + ((1 << n) >> 1)) >> n;
    if x >= 0 { round2(x) } else { -round2(-x) }
}

/// `has_newmv( mode )` (7.10.2.9).
fn has_newmv(mode: usize) -> bool {
    matches!(
        mode,
        NEWMV | NEW_NEWMV | NEAR_NEWMV | NEW_NEARMV | NEAREST_NEWMV | NEW_NEARESTMV
    )
}

/// Up to two motion vectors: `RefIdMvs[ list ]` with `RefIdCount[ list ]`,
/// or `RefDiffMvs[ list ]` with `RefDiffCount[ list ]` (7.10.2.12).
#[derive(Clone, Copy, Default)]
struct Two {
    mvs: [Mv; 2],
    count: usize,
}

impl Two {
    fn push(&mut self, mv: Mv) {
        if let Some(slot) = self.mvs.get_mut(self.count) {
            *slot = mv;
            self.count += 1;
        }
    }

    fn iter(&self) -> impl Iterator<Item = Mv> + '_ {
        self.mvs.iter().copied().take(self.count)
    }
}

impl Search<'_> {
    /// `is_inside( candidateR, candidateC )` (5.11.51): the position, if
    /// it is in the tile.
    fn inside(&self, r: isize, c: isize) -> Option<(usize, usize)> {
        let r = usize::try_from(r).ok()?;
        let c = usize::try_from(c).ok()?;
        ((self.mi_row_start..self.mi_row_end).contains(&r)
            && (self.mi_col_start..self.mi_col_end).contains(&c))
        .then_some((r, c))
    }

    /// The mode info at `(MiRow + deltaRow, MiCol + deltaCol)`, if it is in
    /// the tile.
    fn candidate(&self, delta_row: isize, delta_col: isize) -> Option<ModeInfo> {
        let r = (self.mi_row as isize).checked_add(delta_row)?;
        let c = (self.mi_col as isize).checked_add(delta_col)?;
        self.inside(r, c).map(|(r, c)| *self.blocks.mi(r, c))
    }

    fn bw4(&self) -> usize {
        usize::from(at(&NUM_4X4_BLOCKS_WIDE, self.mi_size))
    }

    fn bh4(&self) -> usize {
        usize::from(at(&NUM_4X4_BLOCKS_HIGH, self.mi_size))
    }

    /// `RefFrame[ list ]`.
    fn ref_frame(&self, list: usize) -> i8 {
        at(&self.ref_frame, list)
    }

    /// `GmType[ refFrame ]`.
    fn gm_type(&self, ref_frame: i8) -> usize {
        usize::try_from(ref_frame).map_or(0, |r| usize::from(at(&self.hdr.gm_type, r)))
    }

    /// The find MV stack process (7.10.2).
    pub(crate) fn find_mv_stack(&self, is_compound: bool) -> MvStack {
        let mut s = MvStack::default();
        let (bw4, bh4) = (self.bw4() as isize, self.bh4() as isize);
        s.global_mvs[0] = self.setup_global_mv(0);
        if is_compound {
            s.global_mvs[1] = self.setup_global_mv(1);
        }
        self.scan_row(&mut s, -1, is_compound);
        let mut found_above_match = s.found_match;
        s.found_match = false;
        self.scan_col(&mut s, -1, is_compound);
        let mut found_left_match = s.found_match;
        s.found_match = false;
        if bw4.max(bh4) <= 16 {
            self.scan_point(&mut s, -1, bw4, is_compound);
        }
        found_above_match |= s.found_match;
        let close_matches = usize::from(found_above_match) + usize::from(found_left_match);
        let num_nearest = s.num_mv_found;
        let num_new = s.new_mv_count;
        for c in s.stack.iter_mut().take(num_nearest) {
            c.weight += REF_CAT_LEVEL as u32;
        }
        s.zero_mv_context = 0;
        if let Some(field) = self.motion_field.filter(|_| self.hdr.use_ref_frame_mvs) {
            self.temporal_scan(&mut s, field, is_compound);
        }
        self.scan_point(&mut s, -1, -1, is_compound);
        found_above_match |= s.found_match;
        s.found_match = false;
        self.scan_row(&mut s, -3, is_compound);
        found_above_match |= s.found_match;
        s.found_match = false;
        self.scan_col(&mut s, -3, is_compound);
        found_left_match |= s.found_match;
        s.found_match = false;
        if bh4 > 1 {
            self.scan_row(&mut s, -5, is_compound);
        }
        found_above_match |= s.found_match;
        s.found_match = false;
        if bw4 > 1 {
            self.scan_col(&mut s, -5, is_compound);
        }
        found_left_match |= s.found_match;
        let total_matches = usize::from(found_above_match) + usize::from(found_left_match);
        sort(&mut s, 0, num_nearest);
        let found = s.num_mv_found;
        sort(&mut s, num_nearest, found);
        if s.num_mv_found < 2 {
            self.extra_search(&mut s, is_compound);
        }
        self.context_and_clamping(&mut s, is_compound, num_new, close_matches, total_matches);
        s
    }

    /// The setup global mv process (7.10.2.1).
    fn setup_global_mv(&self, ref_list: usize) -> Mv {
        let r = self.ref_frame(ref_list);
        let gm = usize::try_from(r)
            .ok()
            .filter(|&r| r != INTRA_FRAME)
            .and_then(|r| self.hdr.gm_params.get(r));
        let typ = self.gm_type(r);
        let mut mv = match gm {
            None => [0, 0],
            Some(_) if typ == 0 => [0, 0],
            Some(gm) if typ == TRANSLATION => {
                let shift = WARPEDMODEL_PREC_BITS as u32 - 3;
                [at(gm, 0) >> shift, at(gm, 1) >> shift]
            }
            Some(gm) => {
                let prec = WARPEDMODEL_PREC_BITS as u32;
                let bw = block_width(self.mi_size) as i64;
                let bh = block_height(self.mi_size) as i64;
                let x = (self.mi_col * MI_SIZE) as i64 + bw / 2 - 1;
                let y = (self.mi_row * MI_SIZE) as i64 + bh / 2 - 1;
                let g = |i: usize| i64::from(at(gm, i));
                let xc = (g(2) - (1 << prec)) * x + g(3) * y + g(0);
                let yc = g(4) * x + (g(5) - (1 << prec)) * y + g(1);
                let narrow = |v: i64| clip3(i32::MIN.into(), i32::MAX.into(), v);
                if self.hdr.allow_high_precision_mv {
                    [
                        narrow(round2signed(yc, prec - 3)),
                        narrow(round2signed(xc, prec - 3)),
                    ]
                } else {
                    [
                        narrow(round2signed(yc, prec - 2) * 2),
                        narrow(round2signed(xc, prec - 2) * 2),
                    ]
                }
            }
        };
        self.lower_mv_precision(&mut mv);
        mv
    }

    /// The scan row process (7.10.2.2).
    fn scan_row(&self, s: &mut MvStack, delta_row: isize, is_compound: bool) {
        let bw4 = self.bw4();
        let end4 = bw4.min(self.mi_cols.saturating_sub(self.mi_col)).min(16);
        let mut delta_row = delta_row;
        let mut delta_col = 0;
        let use_step16 = bw4 >= 16;
        if delta_row.abs() > 1 {
            delta_row += (self.mi_row & 1) as isize;
            delta_col = 1 - (self.mi_col & 1) as isize;
        }
        let mut i = 0;
        while i < end4 {
            let Some(cand) = self.candidate(delta_row, delta_col + i as isize) else {
                break;
            };
            let wide = usize::from(at(&NUM_4X4_BLOCKS_WIDE, usize::from(cand.mi_size)));
            let mut len = bw4.min(wide).max(1);
            if delta_row.abs() > 1 {
                len = len.max(2);
            }
            if use_step16 {
                len = len.max(4);
            }
            self.add_ref_mv_candidate(s, cand, is_compound, len as u32 * 2);
            i += len;
        }
    }

    /// The scan col process (7.10.2.3).
    fn scan_col(&self, s: &mut MvStack, delta_col: isize, is_compound: bool) {
        let bh4 = self.bh4();
        let end4 = bh4.min(self.mi_rows.saturating_sub(self.mi_row)).min(16);
        let mut delta_row = 0;
        let mut delta_col = delta_col;
        let use_step16 = bh4 >= 16;
        if delta_col.abs() > 1 {
            delta_row = 1 - (self.mi_row & 1) as isize;
            delta_col += (self.mi_col & 1) as isize;
        }
        let mut i = 0;
        while i < end4 {
            let Some(cand) = self.candidate(delta_row + i as isize, delta_col) else {
                break;
            };
            let high = usize::from(at(&NUM_4X4_BLOCKS_HIGH, usize::from(cand.mi_size)));
            let mut len = bh4.min(high).max(1);
            if delta_col.abs() > 1 {
                len = len.max(2);
            }
            if use_step16 {
                len = len.max(4);
            }
            self.add_ref_mv_candidate(s, cand, is_compound, len as u32 * 2);
            i += len;
        }
    }

    /// The scan point process (7.10.2.4). Where this frame has not written
    /// `RefFrames[ mvRow ][ mvCol ][ 0 ]`, the frame's arrays hold [`NONE`].
    fn scan_point(&self, s: &mut MvStack, delta_row: isize, delta_col: isize, is_compound: bool) {
        let written = self
            .candidate(delta_row, delta_col)
            .filter(|cand| cand.ref_frame[0] != NONE);
        if let Some(cand) = written {
            self.add_ref_mv_candidate(s, cand, is_compound, 4);
        }
    }

    /// The temporal scan process (7.10.2.5).
    fn temporal_scan(&self, s: &mut MvStack, field: &MotionField, is_compound: bool) {
        let (bw4, bh4) = (self.bw4(), self.bh4());
        let step_w4 = if bw4 >= 16 { 4 } else { 2 };
        let step_h4 = if bh4 >= 16 { 4 } else { 2 };
        for delta_row in (0..bh4.min(16)).step_by(step_h4) {
            for delta_col in (0..bw4.min(16)).step_by(step_w4) {
                self.add_tpl_ref_mv(
                    s,
                    field,
                    delta_row as isize,
                    delta_col as isize,
                    is_compound,
                );
            }
        }
        let size8 = usize::from(at(&NUM_4X4_BLOCKS_HIGH, BLOCK_8X8));
        let size64 = usize::from(at(&NUM_4X4_BLOCKS_HIGH, BLOCK_64X64));
        let allow_extension = (size8..size64).contains(&bh4) && (size8..size64).contains(&bw4);
        if allow_extension {
            let (bw4, bh4) = (bw4 as isize, bh4 as isize);
            for (delta_row, delta_col) in [(bh4, -2), (bh4, bw4), (bh4 - 2, bw4)] {
                let row = (self.mi_row & 15) as isize + delta_row;
                let col = (self.mi_col & 15) as isize + delta_col;
                if (0..16).contains(&row) && (0..16).contains(&col) {
                    self.add_tpl_ref_mv(s, field, delta_row, delta_col, is_compound);
                }
            }
        }
    }

    /// The temporal sample process (7.10.2.6).
    fn add_tpl_ref_mv(
        &self,
        s: &mut MvStack,
        field: &MotionField,
        delta_row: isize,
        delta_col: isize,
        is_compound: bool,
    ) {
        let mv_row = (self.mi_row as isize + delta_row) | 1;
        let mv_col = (self.mi_col as isize + delta_col) | 1;
        let Some((row, col)) = self.inside(mv_row, mv_col) else {
            return;
        };
        let (y8, x8) = (row >> 1, col >> 1);
        let at_block = delta_row == 0 && delta_col == 0;
        if at_block {
            s.zero_mv_context = 1;
        }
        let lists = if is_compound { 2 } else { 1 };
        let mut cand = [[0; 2]; 2];
        for (list, mv) in cand.iter_mut().enumerate().take(lists) {
            let Some(found) = field.get(self.ref_frame(list), y8, x8) else {
                return;
            };
            *mv = found;
        }
        for mv in cand.iter_mut().take(lists) {
            self.lower_mv_precision(mv);
        }
        if at_block {
            let far = cand
                .iter()
                .zip(&s.global_mvs)
                .take(lists)
                .any(|(c, g)| (c[0] - g[0]).abs() >= 16 || (c[1] - g[1]).abs() >= 16);
            s.zero_mv_context = usize::from(far);
        }
        s.add(cand, lists, 2);
    }

    /// The add reference motion vector process (7.10.2.7).
    fn add_ref_mv_candidate(
        &self,
        s: &mut MvStack,
        cand: ModeInfo,
        is_compound: bool,
        weight: u32,
    ) {
        if !cand.is_inter {
            return;
        }
        if !is_compound {
            for cand_list in 0..2 {
                if at(&cand.ref_frame, cand_list) == self.ref_frame(0) {
                    self.search_stack(s, cand, cand_list, weight);
                }
            }
        } else if cand.ref_frame == self.ref_frame {
            self.compound_search_stack(s, cand, weight);
        }
    }

    /// The search stack process (7.10.2.8).
    fn search_stack(&self, s: &mut MvStack, cand: ModeInfo, cand_list: usize, weight: u32) {
        let cand_mode = usize::from(cand.y_mode);
        let cand_size = usize::from(cand.mi_size);
        let large = block_width(cand_size).min(block_height(cand_size)) >= 8;
        let mut cand_mv = if (cand_mode == GLOBALMV || cand_mode == GLOBAL_GLOBALMV)
            && self.gm_type(self.ref_frame(0)) > TRANSLATION
            && large
        {
            s.global_mvs[0]
        } else {
            cand.mv_at(cand_list)
        };
        self.lower_mv_precision(&mut cand_mv);
        if has_newmv(cand_mode) {
            s.new_mv_count += 1;
        }
        s.found_match = true;
        s.add([cand_mv, [0, 0]], 1, weight);
    }

    /// The compound search stack process (7.10.2.9).
    fn compound_search_stack(&self, s: &mut MvStack, cand: ModeInfo, weight: u32) {
        let mut cand_mvs = [cand.mv_at(0), cand.mv_at(1)];
        let cand_mode = usize::from(cand.y_mode);
        if cand_mode == GLOBAL_GLOBALMV {
            for (ref_list, mv) in cand_mvs.iter_mut().enumerate() {
                if self.gm_type(self.ref_frame(ref_list)) > TRANSLATION {
                    *mv = at(&s.global_mvs, ref_list);
                }
            }
        }
        for mv in &mut cand_mvs {
            self.lower_mv_precision(mv);
        }
        s.found_match = true;
        s.add(cand_mvs, 2, weight);
        if has_newmv(cand_mode) {
            s.new_mv_count += 1;
        }
    }

    /// The lower precision process (7.10.2.10).
    fn lower_mv_precision(&self, mv: &mut Mv) {
        if self.hdr.allow_high_precision_mv {
            return;
        }
        for v in mv.iter_mut() {
            if self.hdr.force_integer_mv {
                let a_int = (i64::from(*v).abs() + 3) >> 3;
                let a = (a_int << 3).min(i64::from(i32::MAX)) as i32;
                *v = if *v > 0 { a } else { -a };
            } else if *v & 1 == 1 {
                *v -= v.signum();
            }
        }
    }

    /// The extra search process (7.10.2.12).
    fn extra_search(&self, s: &mut MvStack, is_compound: bool) {
        let mut ref_id = [Two::default(); 2];
        let mut ref_diff = [Two::default(); 2];
        let w4 = self
            .bw4()
            .min(16)
            .min(self.mi_cols.saturating_sub(self.mi_col));
        let h4 = self
            .bh4()
            .min(16)
            .min(self.mi_rows.saturating_sub(self.mi_row));
        let num4x4 = w4.min(h4);
        for pass in 0..2 {
            let mut idx = 0;
            while idx < num4x4 && s.num_mv_found < 2 {
                let cand = if pass == 0 {
                    self.candidate(-1, idx as isize)
                } else {
                    self.candidate(idx as isize, -1)
                };
                let Some(cand) = cand else {
                    break;
                };
                self.add_extra_mv_candidate(s, cand, is_compound, &mut ref_id, &mut ref_diff);
                let size = usize::from(cand.mi_size);
                idx += if pass == 0 {
                    usize::from(at(&NUM_4X4_BLOCKS_WIDE, size))
                } else {
                    usize::from(at(&NUM_4X4_BLOCKS_HIGH, size))
                }
                .max(1);
            }
        }
        if is_compound {
            let mut combined_mvs = [[[0; 2]; 2]; 2];
            for (list, (id, diff)) in ref_id.iter().zip(&ref_diff).enumerate() {
                let global = at(&s.global_mvs, list);
                let mvs = id
                    .iter()
                    .chain(diff.iter())
                    .chain(core::iter::repeat(global));
                for (combined, mv) in combined_mvs.iter_mut().zip(mvs) {
                    if let Some(slot) = combined.get_mut(list) {
                        *slot = mv;
                    }
                }
            }
            if s.num_mv_found == 1 {
                let pick = if combined_mvs[0] == s.stack[0].mv {
                    combined_mvs[1]
                } else {
                    combined_mvs[0]
                };
                s.push(pick, 2);
            } else {
                for mvs in combined_mvs {
                    s.push(mvs, 2);
                }
            }
        } else {
            let global = s.global_mvs[0];
            for c in s.stack.iter_mut().take(2).skip(s.num_mv_found) {
                c.mv[0] = global;
            }
        }
    }

    /// The add extra mv candidate process (7.10.2.13).
    fn add_extra_mv_candidate(
        &self,
        s: &mut MvStack,
        cand: ModeInfo,
        is_compound: bool,
        ref_id: &mut [Two; 2],
        ref_diff: &mut [Two; 2],
    ) {
        let bias = |r: i8| usize::try_from(r).is_ok_and(|r| at(&self.hdr.ref_frame_sign_bias, r));
        let negate = |mv: Mv| [-mv[0], -mv[1]];
        for cand_list in 0..2 {
            let cand_ref = at(&cand.ref_frame, cand_list);
            if cand_ref <= INTRA_FRAME as i8 {
                continue;
            }
            let cand_mv = cand.mv_at(cand_list);
            if is_compound {
                for (list, (id, diff)) in ref_id.iter_mut().zip(ref_diff.iter_mut()).enumerate() {
                    if cand_ref == self.ref_frame(list) && id.count < 2 {
                        id.push(cand_mv);
                    } else if diff.count < 2 {
                        diff.push(if bias(cand_ref) != bias(self.ref_frame(list)) {
                            negate(cand_mv)
                        } else {
                            cand_mv
                        });
                    }
                }
            } else {
                let cand_mv = if bias(cand_ref) != bias(self.ref_frame(0)) {
                    negate(cand_mv)
                } else {
                    cand_mv
                };
                let known = s
                    .stack
                    .iter()
                    .take(s.num_mv_found)
                    .any(|c| c.mv[0] == cand_mv);
                if !known {
                    s.push([cand_mv, [0, 0]], 2);
                }
            }
        }
    }

    /// The context and clamping process (7.10.2.14).
    fn context_and_clamping(
        &self,
        s: &mut MvStack,
        is_compound: bool,
        num_new: usize,
        close_matches: usize,
        total_matches: usize,
    ) {
        let found = s.num_mv_found;
        let level = REF_CAT_LEVEL as u32;
        for idx in 0..found {
            let mut z = 0;
            if idx + 1 < found {
                let (w0, w1) = (s.weight(idx), s.weight(idx + 1));
                if w0 >= level {
                    if w1 < level {
                        z = 1;
                    }
                } else {
                    z = 2;
                }
            }
            if let Some(ctx) = s.drl_ctx_stack.get_mut(idx) {
                *ctx = z;
            }
        }
        let bw = block_width(self.mi_size) as i64;
        let bh = block_height(self.mi_size) as i64;
        let num_lists = if is_compound { 2 } else { 1 };
        for c in s.stack.iter_mut().take(found) {
            for mv in c.mv.iter_mut().take(num_lists) {
                mv[0] = self.clamp_mv_row(mv[0], MV_BORDER as i64 + bh * 8);
                mv[1] = self.clamp_mv_col(mv[1], MV_BORDER as i64 + bw * 8);
            }
        }
        (s.new_mv_context, s.ref_mv_context) = match close_matches {
            0 => (total_matches.min(1), total_matches),
            1 => (3 - num_new.min(1), 2 + total_matches),
            _ => (5 - num_new.min(1), 5),
        };
    }

    /// `clamp_mv_row( mvec, border )` (5.11.53).
    fn clamp_mv_row(&self, mvec: i32, border: i64) -> i32 {
        let mi = MI_SIZE as i64;
        let mi_row = self.mi_row as i64;
        let mb_to_top_edge = -((mi_row * mi) * 8);
        let mb_to_bottom_edge = ((self.mi_rows as i64 - self.bh4() as i64 - mi_row) * mi) * 8;
        clip3(
            mb_to_top_edge - border,
            mb_to_bottom_edge + border,
            i64::from(mvec),
        )
    }

    /// `clamp_mv_col( mvec, border )` (5.11.54).
    fn clamp_mv_col(&self, mvec: i32, border: i64) -> i32 {
        let mi = MI_SIZE as i64;
        let mi_col = self.mi_col as i64;
        let mb_to_left_edge = -((mi_col * mi) * 8);
        let mb_to_right_edge = ((self.mi_cols as i64 - self.bw4() as i64 - mi_col) * mi) * 8;
        clip3(
            mb_to_left_edge - border,
            mb_to_right_edge + border,
            i64::from(mvec),
        )
    }

    /// `is_mv_valid( 0 )` (6.10.25) for a block with `use_intrabc`, whose
    /// chroma subsampling is `chroma_sub` when it has chroma, with 128x128
    /// superblocks if `sb128`.
    pub(crate) fn is_mv_valid(
        &self,
        mv: Mv,
        chroma_sub: Option<(usize, usize)>,
        sb128: bool,
    ) -> bool {
        if mv.iter().any(|v| v.unsigned_abs() >= 1 << 14) {
            return false;
        }
        if mv[0] & 7 != 0 || mv[1] & 7 != 0 {
            return false;
        }
        let mi = MI_SIZE as i64;
        let bw = block_width(self.mi_size) as i64;
        let bh = block_height(self.mi_size) as i64;
        let delta_row = i64::from(mv[0] >> 3);
        let delta_col = i64::from(mv[1] >> 3);
        let mut src_top_edge = self.mi_row as i64 * mi + delta_row;
        let mut src_left_edge = self.mi_col as i64 * mi + delta_col;
        let src_bottom_edge = src_top_edge + bh;
        let src_right_edge = src_left_edge + bw;
        if let Some((sub_x, sub_y)) = chroma_sub {
            if bw < 8 && sub_x == 1 {
                src_left_edge -= 4;
            }
            if bh < 8 && sub_y == 1 {
                src_top_edge -= 4;
            }
        }
        if src_top_edge < self.mi_row_start as i64 * mi
            || src_left_edge < self.mi_col_start as i64 * mi
            || src_bottom_edge > self.mi_row_end as i64 * mi
            || src_right_edge > self.mi_col_end as i64 * mi
        {
            return false;
        }
        let sb_h = if sb128 { 128 } else { 64 };
        let active_sb_row = (self.mi_row as i64 * mi) / sb_h;
        let active_sb64_col = (self.mi_col as i64 * mi) >> 6;
        let src_sb_row = (src_bottom_edge - 1) / sb_h;
        let src_sb64_col = (src_right_edge - 1) >> 6;
        let total_sb64_per_row = ((self.mi_col_end as i64 - self.mi_col_start as i64 - 1) >> 4) + 1;
        let active_sb64 = active_sb_row * total_sb64_per_row + active_sb64_col;
        let src_sb64 = src_sb_row * total_sb64_per_row + src_sb64_col;
        let delay = INTRABC_DELAY_SB64 as i64;
        if src_sb64 >= active_sb64 - delay {
            return false;
        }
        let gradient = 1 + delay + i64::from(sb128);
        let wf_offset = gradient * (active_sb_row - src_sb_row);
        !(src_sb_row > active_sb_row || src_sb64_col >= active_sb64_col - delay + wf_offset)
    }
}

/// The sorting process (7.10.2.11) of the entries `start` to `end`.
fn sort(s: &mut MvStack, start: usize, end: usize) {
    let mut end = end.min(MAX_REF_MV_STACK_SIZE);
    while end > start {
        let mut new_end = start;
        for idx in start + 1..end {
            if s.weight(idx - 1) < s.weight(idx) {
                s.stack.swap(idx - 1, idx);
                new_end = idx;
            }
        }
        end = new_end;
    }
}

impl<S: Symbols> Tile<'_, S> {
    /// The search of the block's candidates in this tile.
    pub(crate) fn search<'b>(&'b self, b: &Block) -> Search<'b> {
        Search {
            blocks: self.blocks,
            hdr: self.hdr,
            mi_row: b.mi_row,
            mi_col: b.mi_col,
            mi_size: b.mi_size,
            mi_rows: self.mi_rows,
            mi_cols: self.mi_cols,
            mi_row_start: self.mi_row_start,
            mi_row_end: self.mi_row_end,
            mi_col_start: self.mi_col_start,
            mi_col_end: self.mi_col_end,
            ref_frame: b.ref_frame,
            motion_field: self.refs.motion_field.as_ref(),
        }
    }

    /// `find_mv_stack( 0 )` and `assign_mv( 0 )` (5.11.26) for a block
    /// with `use_intrabc`: its `Mv[ 0 ]`, which must satisfy
    /// `is_mv_valid( 0 )` (6.10.25).
    pub(crate) fn intrabc_mv(&mut self, b: &Block) -> Result<Mv> {
        let stack = self.search(b).find_mv_stack(false);
        let mut pred_mv = stack.ref_stack_mv(0, 0);
        if pred_mv == [0, 0] {
            pred_mv = stack.ref_stack_mv(1, 0);
        }
        if pred_mv == [0, 0] {
            let sb_size = if self.seq.use_128x128_superblock {
                BLOCK_128X128
            } else {
                BLOCK_64X64
            };
            let sb_size4 = usize::from(at(&NUM_4X4_BLOCKS_HIGH, sb_size));
            let sb = (sb_size4 * MI_SIZE) as i32;
            pred_mv = if b.mi_row < self.mi_row_start + sb_size4 {
                [0, -(sb + INTRABC_DELAY_PIXELS as i32) * 8]
            } else {
                [-(sb * 8), 0]
            };
        }
        let chroma_sub = b.has_chroma.then_some((self.sub_x, self.sub_y));
        let sb128 = self.seq.use_128x128_superblock;
        let mv = self.read_mv(pred_mv, MV_INTRABC_CONTEXT)?;
        if !self.search(b).is_mv_valid(mv, chroma_sub, sb128) {
            return Err(Error::Invalid(
                "an intra block copy motion vector is not valid (6.10.25)",
            ));
        }
        Ok(mv)
    }

    /// `read_mv( ref )` (5.11.31): `PredMv[ ref ]` plus the difference read
    /// with the CDFs of `MvCtx`.
    pub(crate) fn read_mv(&mut self, pred_mv: Mv, mv_ctx: usize) -> Result<Mv> {
        let mut diff_mv = [0, 0];
        let mv_joint = symbol(&mut self.sd, self.cdf.mv_joint.get_mut(mv_ctx))?;
        if mv_joint == MV_JOINT_HZVNZ || mv_joint == MV_JOINT_HNZVNZ {
            diff_mv[0] = self.read_mv_component(mv_ctx, 0)?;
        }
        if mv_joint == MV_JOINT_HNZVZ || mv_joint == MV_JOINT_HNZVNZ {
            diff_mv[1] = self.read_mv_component(mv_ctx, 1)?;
        }
        Ok([pred_mv[0] + diff_mv[0], pred_mv[1] + diff_mv[1]])
    }

    /// `read_mv_component( comp )` (5.11.32).
    fn read_mv_component(&mut self, ctx: usize, comp: usize) -> Result<i32> {
        let force_integer_mv = self.hdr.force_integer_mv;
        let allow_hp = self.hdr.allow_high_precision_mv;
        let (sd, cdf) = (&mut self.sd, &mut self.cdf);
        let mv_sign = symbol(sd, cdf.mv_sign.get_mut(ctx).and_then(|c| c.get_mut(comp)))? == 1;
        let mv_class = symbol(sd, cdf.mv_class.get_mut(ctx).and_then(|c| c.get_mut(comp)))?;
        let mag = if mv_class == MV_CLASS_0 {
            let mv_class0_bit = symbol(
                sd,
                cdf.mv_class0_bit.get_mut(ctx).and_then(|c| c.get_mut(comp)),
            )?;
            let mv_class0_fr = if force_integer_mv {
                3
            } else {
                symbol(
                    sd,
                    cdf.mv_class0_fr
                        .get_mut(ctx)
                        .and_then(|c| c.get_mut(comp))
                        .and_then(|c| c.get_mut(mv_class0_bit)),
                )?
            };
            let mv_class0_hp = if allow_hp {
                symbol(
                    sd,
                    cdf.mv_class0_hp.get_mut(ctx).and_then(|c| c.get_mut(comp)),
                )?
            } else {
                1
            };
            ((mv_class0_bit << 3) | (mv_class0_fr << 1) | mv_class0_hp) + 1
        } else {
            let mut d = 0;
            for i in 0..mv_class {
                let mv_bit = symbol(
                    sd,
                    cdf.mv_bit
                        .get_mut(ctx)
                        .and_then(|c| c.get_mut(comp))
                        .and_then(|c| c.get_mut(i)),
                )?;
                d |= mv_bit << i;
            }
            let mv_fr = if force_integer_mv {
                3
            } else {
                symbol(sd, cdf.mv_fr.get_mut(ctx).and_then(|c| c.get_mut(comp)))?
            };
            let mv_hp = if allow_hp {
                symbol(sd, cdf.mv_hp.get_mut(ctx).and_then(|c| c.get_mut(comp)))?
            } else {
                1
            };
            (CLASS0_SIZE << (mv_class + 2)) + ((d << 3) | (mv_fr << 1) | mv_hp) + 1
        };
        let mag = mag as i32;
        Ok(if mv_sign { -mag } else { mag })
    }
}

#[cfg(test)]
mod tests;
