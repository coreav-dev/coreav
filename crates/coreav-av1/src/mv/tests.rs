#![allow(clippy::unwrap_used, clippy::indexing_slicing)]

//! The reference motion vector stack (7.10.2) and `is_mv_valid` (6.10.25)
//! on block layouts worked through by hand from the specification.

use super::{Mv, NONE, Search};
use crate::frame::FrameHeader;
use crate::tables::{BLOCK_4X4, BLOCK_8X8, INTRA_FRAME};
use crate::tile::tests::{Config, headers};
use crate::tile::{FrameBlocks, ModeInfo};

const INTRA: i8 = INTRA_FRAME as i8;

/// The header of a 64x64 intra frame with intra block copy.
fn header() -> FrameHeader {
    let (_, hdr) = headers(&Config {
        width: 64,
        height: 64,
        subsampling: (true, true),
        base_q_idx: 100,
        screen_content: true,
        intrabc: true,
        ..Config::default()
    })
    .unwrap();
    assert!(hdr.allow_intrabc && hdr.force_integer_mv && !hdr.allow_high_precision_mv);
    hdr
}

/// Writes a block of `size` at `(row, col)` predicted from `refs` with
/// `mvs`.
fn block(
    blocks: &mut FrameBlocks,
    row: usize,
    col: usize,
    size: usize,
    refs: [i8; 2],
    mvs: [Mv; 2],
) {
    let (h, w) = match size {
        BLOCK_4X4 => (1, 1),
        BLOCK_8X8 => (2, 2),
        _ => unreachable!(),
    };
    let info = ModeInfo {
        mi_size: size as u8,
        is_inter: true,
        ref_frame: refs,
        mv: mvs.map(|mv| mv.map(|v| v as i16)),
        ..ModeInfo::default()
    };
    blocks.fill(row, col, h, w, |mi| *mi = info);
}

/// The search for an 8x8 block at `(4, 4)` of a 64x64 frame in one tile.
fn search<'a>(blocks: &'a FrameBlocks, hdr: &'a FrameHeader, ref_frame: [i8; 2]) -> Search<'a> {
    Search {
        blocks,
        hdr,
        mi_row: 4,
        mi_col: 4,
        mi_size: BLOCK_8X8,
        mi_rows: 16,
        mi_cols: 16,
        mi_row_start: 0,
        mi_row_end: 16,
        mi_col_start: 0,
        mi_col_end: 16,
        ref_frame,
    }
}

#[test]
fn a_block_without_candidates_gets_the_global_motion_vector_twice() {
    let hdr = header();
    let blocks = FrameBlocks::new(16, 16).unwrap();
    let s = search(&blocks, &hdr, [INTRA, NONE])
        .find_mv_stack(false)
        .unwrap();
    assert_eq!(s.num_mv_found, 0);
    assert_eq!(
        (s.ref_stack_mv(0, 0), s.ref_stack_mv(1, 0)),
        ([0, 0], [0, 0])
    );
    assert_eq!((s.new_mv_context, s.ref_mv_context), (0, 0));
}

#[test]
fn a_left_neighbour_is_weighted_rounded_and_clamped() {
    let hdr = header();
    let mut blocks = FrameBlocks::new(16, 16).unwrap();
    block(
        &mut blocks,
        4,
        2,
        BLOCK_8X8,
        [INTRA, NONE],
        [[-61, -2560], [0, 0]],
    );
    let s = search(&blocks, &hdr, [INTRA, NONE])
        .find_mv_stack(false)
        .unwrap();
    assert_eq!(s.num_mv_found, 1);
    // Weight 2 * 2 from the column to the left, plus REF_CAT_LEVEL; the
    // row rounds to whole samples (force_integer_mv) and the column is
    // clamped to 16 samples left of the frame plus MV_BORDER + 8 * 8.
    assert_eq!(s.stack[0].weight, 644);
    assert_eq!(s.ref_stack_mv(0, 0), [-64, -320]);
    assert_eq!(s.ref_stack_mv(1, 0), [0, 0]);
    assert_eq!((s.new_mv_context, s.ref_mv_context), (3, 3));
    assert_eq!(s.drl_ctx_stack[0], 0);
}

#[test]
fn a_heavier_candidate_is_sorted_first() {
    let hdr = header();
    let mut blocks = FrameBlocks::new(16, 16).unwrap();
    let a = [-128, 0];
    let b = [0, -256];
    block(&mut blocks, 2, 4, BLOCK_8X8, [INTRA, NONE], [a, [0, 0]]);
    block(&mut blocks, 4, 2, BLOCK_8X8, [INTRA, NONE], [b, [0, 0]]);
    let s = search(&blocks, &hdr, [INTRA, NONE])
        .find_mv_stack(false)
        .unwrap();
    assert_eq!(s.num_mv_found, 2);
    assert_eq!((s.stack[0].mv[0], s.stack[0].weight), (a, 644));
    assert_eq!((s.stack[1].mv[0], s.stack[1].weight), (b, 644));
    assert_eq!((s.new_mv_context, s.ref_mv_context), (5, 5));
    // The top-left 4x4 block adds 4 to b, which then sorts first.
    block(&mut blocks, 3, 3, BLOCK_4X4, [INTRA, NONE], [b, [0, 0]]);
    let s = search(&blocks, &hdr, [INTRA, NONE])
        .find_mv_stack(false)
        .unwrap();
    assert_eq!((s.stack[0].mv[0], s.stack[0].weight), (b, 648));
    assert_eq!((s.stack[1].mv[0], s.stack[1].weight), (a, 644));
    assert_eq!(s.drl_ctx_stack[..2], [0, 0]);
}

#[test]
fn intra_blocks_and_unwritten_positions_are_not_candidates() {
    let hdr = header();
    let mut blocks = FrameBlocks::new(16, 16).unwrap();
    block(
        &mut blocks,
        4,
        2,
        BLOCK_8X8,
        [INTRA, NONE],
        [[-64, -64], [0, 0]],
    );
    blocks.fill(4, 2, 2, 2, |mi| mi.is_inter = false);
    block(
        &mut blocks,
        2,
        6,
        BLOCK_8X8,
        [INTRA, NONE],
        [[-64, 0], [0, 0]],
    );
    blocks.fill(2, 6, 2, 2, |mi| mi.ref_frame = [NONE; 2]);
    let s = search(&blocks, &hdr, [INTRA, NONE])
        .find_mv_stack(false)
        .unwrap();
    assert_eq!(s.num_mv_found, 0);
}

#[test]
fn compound_extra_search_takes_partial_matches_with_sign_bias() {
    let mut hdr = header();
    hdr.force_integer_mv = false;
    hdr.allow_high_precision_mv = true;
    hdr.ref_frame_sign_bias[5] = true;
    let mut blocks = FrameBlocks::new(16, 16).unwrap();
    let x = [8, -24];
    let y = [-40, 16];
    block(&mut blocks, 4, 2, BLOCK_8X8, [1, NONE], [x, [0, 0]]);
    block(&mut blocks, 2, 4, BLOCK_8X8, [5, NONE], [y, [0, 0]]);
    let s = search(&blocks, &hdr, [1, 5]).find_mv_stack(true).unwrap();
    // Above: list 1 takes y, list 0 its negation; left: list 0 takes x,
    // list 1 its negation.
    assert_eq!(s.num_mv_found, 2);
    assert_eq!(s.stack[0].mv, [x, y]);
    assert_eq!(s.stack[1].mv, [[40, -16], [-8, 24]]);
    assert_eq!((s.stack[0].weight, s.stack[1].weight), (2, 2));
}

#[test]
fn single_prediction_lowers_odd_motion_vectors_without_high_precision() {
    let mut hdr = header();
    hdr.force_integer_mv = false;
    let mut blocks = FrameBlocks::new(16, 16).unwrap();
    block(&mut blocks, 2, 4, BLOCK_8X8, [2, NONE], [[-41, 17], [0, 0]]);
    let s = search(&blocks, &hdr, [2, NONE])
        .find_mv_stack(false)
        .unwrap();
    assert_eq!(s.ref_stack_mv(0, 0), [-40, 16]);
    hdr.use_ref_frame_mvs = true;
    assert!(
        search(&blocks, &hdr, [2, NONE])
            .find_mv_stack(false)
            .is_err()
    );
}

/// An 8x8 or 4x4 block at luma sample `(y, x)` of a 1024x256 frame in one
/// tile.
fn at(blocks: &FrameBlocks, hdr: &FrameHeader, y: usize, x: usize, size: usize) -> bool {
    let s = Search {
        mi_row: y / 4,
        mi_col: x / 4,
        mi_size: size,
        mi_rows: 64,
        mi_cols: 256,
        mi_row_end: 64,
        mi_col_end: 256,
        ..search(blocks, hdr, [INTRA, NONE])
    };
    let mv = |dy: i32, dx: i32| [dy * 8, dx * 8];
    let valid = |dy, dx| s.is_mv_valid(mv(dy, dx), Some((1, 1)), false);
    if size == BLOCK_4X4 {
        return valid(-60, -8) && !valid(-60, -12) && !valid(-64, -8);
    }
    assert!(valid(-64, 0) && valid(-64, 56));
    assert!(!valid(-64, 64), "one superblock past the wavefront");
    assert!(
        valid(0, -264) && !valid(0, -256),
        "the delay of INTRABC_DELAY_SB64"
    );
    assert!(!valid(-72, 0), "above the tile");
    assert!(!s.is_mv_valid([-511, 0], None, false), "not whole samples");
    assert!(!s.is_mv_valid([-(1 << 14), 0], None, false), "too long");
    true
}

#[test]
fn intra_block_copy_motion_vectors_keep_their_distance() {
    let hdr = header();
    let blocks = FrameBlocks::new(1, 1).unwrap();
    assert!(at(&blocks, &hdr, 64, 512, BLOCK_8X8));
    // A 4x4 block with chroma reads 4 more rows and columns above and to
    // its left.
    assert!(at(&blocks, &hdr, 64, 12, BLOCK_4X4));
}
