//! Screen content tools at their edges: `is_mv_valid` against a second
//! reading of 6.10.25 and against what intra block copy needs (a source in
//! the tile, in superblocks decoded before the block's), the motion vector
//! stack at frame and tile edges with extreme neighbours, and whole tiles
//! with palettes and intra block copy steered to decode, at every bit
//! depth, then truncated, bit-flipped and overwritten.

use super::decode_tile;
use super::{Config, Rng, headers};
use crate::blocks::{FrameBlocks, TileBlocks};
use crate::cdf::DEFAULT_INTRABC_CDF;
use crate::error::{Error, Result};
use crate::frame::{FrameHeader, get_relative_dist};
use crate::mfmv::stored_mvs;
use crate::mv::{NONE, Search};
use crate::recon::Samples;
use crate::sequence::SequenceHeader;
use crate::symbol::tests::Encoder;
use crate::symbol::{SymbolDecoder, Symbols};
use crate::tile::{ModeInfo, block_height, block_width};

const SIZES: usize = 22;
const ITERATIONS: usize = 80;

/// `is_mv_valid( 0 )` (6.10.25) for a block with `use_intrabc`, read
/// again with Euclidean division.
fn spec_is_mv_valid(
    mv: [i32; 2],
    (mi_row, mi_col, bs): (i64, i64, usize),
    chroma: Option<(i64, i64)>,
    (rs, re, cs, ce): (i64, i64, i64, i64),
    sb128: bool,
) -> bool {
    if mv[0].unsigned_abs() >= 16384 || mv[1].unsigned_abs() >= 16384 {
        return false;
    }
    if mv[0] % 8 != 0 || mv[1] % 8 != 0 {
        return false;
    }
    let bw = block_width(bs) as i64;
    let bh = block_height(bs) as i64;
    let dr = (mv[0] as i64).div_euclid(8);
    let dc = (mv[1] as i64).div_euclid(8);
    let mut top = mi_row * 4 + dr;
    let mut left = mi_col * 4 + dc;
    let bottom = top + bh;
    let right = left + bw;
    if let Some((sx, sy)) = chroma {
        if bw < 8 && sx == 1 {
            left -= 4;
        }
        if bh < 8 && sy == 1 {
            top -= 4;
        }
    }
    if top < rs * 4 || left < cs * 4 || bottom > re * 4 || right > ce * 4 {
        return false;
    }
    let sbh = if sb128 { 128 } else { 64 };
    let a_row = (mi_row * 4).div_euclid(sbh);
    let a_col = (mi_col * 4).div_euclid(64);
    let s_row = (bottom - 1).div_euclid(sbh);
    let s_col = (right - 1).div_euclid(64);
    let per_row = (ce - cs - 1).div_euclid(16) + 1;
    if s_row * per_row + s_col >= a_row * per_row + a_col - 4 {
        return false;
    }
    let wf = (1 + 4 + i64::from(sb128)) * (a_row - s_row);
    !(s_row > a_row || s_col >= a_col - 4 + wf)
}

/// What intra block copy needs whatever the delay rules: a source in the
/// tile and in superblocks decoded before the block's.
fn decoded_before(
    mv: [i32; 2],
    (mi_row, mi_col, bs): (i64, i64, usize),
    chroma: Option<(i64, i64)>,
    (rs, re, cs, ce): (i64, i64, i64, i64),
    sb128: bool,
) -> std::result::Result<(), String> {
    let bw = block_width(bs) as i64;
    let bh = block_height(bs) as i64;
    let mut top = mi_row * 4 + (mv[0] as i64 >> 3);
    let mut left = mi_col * 4 + (mv[1] as i64 >> 3);
    let bottom = top + bh;
    let right = left + bw;
    if let Some((sx, sy)) = chroma {
        if bw < 8 && sx == 1 {
            left -= 4;
        }
        if bh < 8 && sy == 1 {
            top -= 4;
        }
    }
    if top < rs * 4 || left < cs * 4 || bottom > re * 4 || right > ce * 4 {
        return Err(format!("source outside tile {top} {left} {bottom} {right}"));
    }
    if mv[0] & 7 != 0 || mv[1] & 7 != 0 {
        return Err("fractional".into());
    }
    let sb = if sb128 { 128 } else { 64 };
    let order = |y: i64, x: i64| ((y - rs * 4) / sb, (x - cs * 4) / sb);
    let cur = order(mi_row * 4, mi_col * 4);
    for (y, x) in [
        (top, left),
        (top, right - 1),
        (bottom - 1, left),
        (bottom - 1, right - 1),
    ] {
        if order(y, x) >= cur {
            return Err(format!("source sb {:?} not before {:?}", order(y, x), cur));
        }
    }
    Ok(())
}

fn hdr() -> (SequenceHeader, FrameHeader) {
    let c = Config {
        width: 64,
        height: 64,
        subsampling: (true, true),
        base_q_idx: 1,
        ..Config::default()
    };
    headers(&c).unwrap()
}

fn search<'a>(
    blocks: &'a TileBlocks,
    hdr: &'a FrameHeader,
    (mi_row, mi_col, mi_size): (usize, usize, usize),
    (mi_rows, mi_cols): (usize, usize),
    (rs, re, cs, ce): (usize, usize, usize, usize),
    ref_frame: [i8; 2],
) -> Search<'a> {
    Search {
        blocks,
        hdr,
        mi_row,
        mi_col,
        mi_size,
        mi_rows,
        mi_cols,
        mi_row_start: rs,
        mi_row_end: re,
        mi_col_start: cs,
        mi_col_end: ce,
        ref_frame,
        motion_field: None,
    }
}

#[test]
fn is_mv_valid_matches_the_spec_and_never_points_ahead() {
    let (_, hdr) = hdr();
    let blocks = TileBlocks::whole(1, 1).unwrap();
    let mut rng = Rng(0x5c_0000_0001);
    let (mut accepted, mut checked) = (0u64, 0u64);
    for g in 0..100 {
        let sb128 = rng.chance(2);
        let sb4 = if sb128 { 32 } else { 16 };
        let mi_rows = 1 + rng.below(160) as usize;
        let mi_cols = 1 + rng.below(160) as usize;
        let rs = sb4 * rng.below((mi_rows as u64).div_ceil(sb4 as u64)) as usize;
        let cs = sb4 * rng.below((mi_cols as u64).div_ceil(sb4 as u64)) as usize;
        let re = (rs + sb4 * (1 + rng.below(4) as usize)).min(mi_rows);
        let ce = (cs + sb4 * (1 + rng.below(6) as usize)).min(mi_cols);
        let bs = rng.below(SIZES as u64) as usize;
        if !sb128 && (block_width(bs) > 64 || block_height(bs) > 64) {
            continue;
        }
        let bw4 = block_width(bs) / 4;
        let bh4 = block_height(bs) / 4;
        let mi_row = rs + bh4 * rng.below(((re - rs) as u64).div_ceil(bh4 as u64)) as usize;
        let mi_col = cs + bw4 * rng.below(((ce - cs) as u64).div_ceil(bw4 as u64)) as usize;
        let chroma = match rng.below(4) {
            0 => None,
            1 => Some((0, 0)),
            2 => Some((1, 0)),
            _ => Some((1, 1)),
        };
        let s = search(
            &blocks,
            &hdr,
            (mi_row, mi_col, bs),
            (mi_rows, mi_cols),
            (rs, re, cs, ce),
            [0, NONE],
        );
        let geo = (mi_row as i64, mi_col as i64, bs);
        let tile = (rs as i64, re as i64, cs as i64, ce as i64);
        let ch = chroma.map(|(x, y)| (x as i64, y as i64));
        let span_r = (
            mi_row as i64 * 4 + 140,
            (re as i64 * 4) - mi_row as i64 * 4 + 140,
        );
        let span_c = (
            mi_col as i64 * 4 + 140,
            (ce as i64 * 4) - mi_col as i64 * 4 + 140,
        );
        let step = 4 + g % 5;
        let mut dy = -span_r.0;
        while dy <= span_r.1 {
            let mut dx = -span_c.0;
            while dx <= span_c.1 {
                let mut mv = [(dy * 8) as i32, (dx * 8) as i32];
                if rng.chance(50) {
                    mv[rng.below(2) as usize] += 1 + rng.below(7) as i32;
                }
                if rng.chance(200) {
                    mv[rng.below(2) as usize] =
                        [16384, -16384, 16376, -16376, 16392][rng.below(5) as usize];
                }
                let got = s.is_mv_valid(mv, chroma, sb128);
                let want = spec_is_mv_valid(mv, geo, ch, tile, sb128);
                assert_eq!(
                    got, want,
                    "mv {mv:?} geo {geo:?} chroma {ch:?} tile {tile:?} sb128 {sb128}"
                );
                if got {
                    accepted += 1;
                    if let Err(e) = decoded_before(mv, geo, ch, tile, sb128) {
                        panic!(
                            "{e}: mv {mv:?} geo {geo:?} chroma {ch:?} tile {tile:?} sb128 {sb128}"
                        );
                    }
                }
                checked += 1;
                dx += step;
            }
            dy += step;
        }
    }
    eprintln!("is_mv_valid: {checked} checked, {accepted} accepted");
    assert!(accepted > 1000, "{accepted} accepted");
}

fn random_mi(rng: &mut Rng) -> ModeInfo {
    let r = |rng: &mut Rng| [NONE, 0, 1, 2, 3, 4, 5, 6, 7][rng.below(9) as usize];
    let v = |rng: &mut Rng| match rng.below(4) {
        0 => i16::MAX - rng.below(9) as i16,
        1 => i16::MIN + rng.below(9) as i16,
        _ => rng.next() as i16,
    };
    ModeInfo {
        mi_size: rng.below(SIZES as u64) as u8,
        y_mode: rng.below(25) as u8,
        is_inter: rng.chance(2),
        skip: rng.chance(2),
        ref_frame: [r(rng), r(rng)],
        mv: [[v(rng), v(rng)], [v(rng), v(rng)]],
        ..ModeInfo::default()
    }
}

/// The motion field motion vector storage process (7.19), read again at each
/// position alone.
#[test]
fn the_saved_vectors_are_those_of_each_odd_row_and_column() {
    let (mut seq, mut h) = hdr();
    seq.enable_order_hint = true;
    seq.order_hint_bits = 7;
    let mut rng = Rng(0x5c_0000_0005);
    let (mut first, mut second, mut none) = (0, 0, 0);
    for _ in 0..200 {
        let (rows, cols) = (
            2 + 2 * rng.below(20) as usize,
            2 + 2 * rng.below(20) as usize,
        );
        (h.size.mi_rows, h.size.mi_cols) = (rows as u32, cols as u32);
        h.order_hint = rng.below(128) as u32;
        h.order_hints = std::array::from_fn(|_| rng.below(128) as u32);
        let mut blocks = TileBlocks::whole(rows, cols).unwrap();
        for r in 0..rows {
            for c in 0..cols {
                let mut mi = random_mi(&mut rng);
                for v in mi.mv.iter_mut().flatten() {
                    if rng.chance(2) {
                        *v = [-4096, -4095, 4095, 4096, 0, 9][rng.below(6) as usize];
                    }
                }
                blocks.fill(r, c, 1, 1, |x| *x = mi);
            }
        }
        let blocks = FrameBlocks::of_one(blocks);
        let saved = stored_mvs(&seq, &h, &blocks).unwrap();
        assert_eq!(saved.len(), rows / 2 * (cols / 2));
        for (i, saved) in saved.into_iter().enumerate() {
            let mi = blocks.mi(i / (cols / 2) * 2 + 1, i % (cols / 2) * 2 + 1);
            let usable = |list: usize| {
                let r = mi.ref_frame[list];
                r > 0
                    && get_relative_dist(&seq, h.order_hints[r as usize], h.order_hint) < 0
                    && mi.mv[list].iter().all(|v| (-4095..=4095).contains(v))
            };
            let list = [1, 0].into_iter().find(|&list| usable(list));
            let expected = list.map_or((NONE, [0; 2]), |l| (mi.ref_frame[l], mi.mv[l]));
            assert_eq!((saved.ref_frame, saved.mv), expected);
            *match list {
                Some(0) => &mut first,
                Some(_) => &mut second,
                None => &mut none,
            } += 1;
        }
    }
    assert!(
        first > 100 && second > 100 && none > 100,
        "{first} {second} {none}"
    );
}

#[test]
fn mv_stack_reads_only_the_tile_and_stays_bounded() {
    let (_, base) = hdr();
    let mut rng = Rng(0x5c_0000_0002);
    let mut found = [0u64; 9];
    for _ in 0..2000 {
        let mut h = base;
        h.use_ref_frame_mvs = false;
        h.allow_high_precision_mv = rng.chance(2);
        h.force_integer_mv = rng.chance(3);
        for r in 0..8 {
            h.gm_type[r] = rng.below(4) as u8;
            h.ref_frame_sign_bias[r] = rng.chance(2);
            for p in &mut h.gm_params[r] {
                *p = match rng.below(4) {
                    0 => i32::MAX - rng.below(4) as i32,
                    1 => i32::MIN + rng.below(4) as i32,
                    _ => rng.next() as i32 >> rng.below(31),
                };
            }
        }
        let mi_rows = 1 + rng.below(48) as usize;
        let mi_cols = 1 + rng.below(48) as usize;
        let sb4 = if rng.chance(2) { 32 } else { 16 };
        let rs = sb4 * rng.below((mi_rows as u64).div_ceil(sb4 as u64)) as usize;
        let cs = sb4 * rng.below((mi_cols as u64).div_ceil(sb4 as u64)) as usize;
        let re = (rs + sb4 * (1 + rng.below(3) as usize)).min(mi_rows);
        let ce = (cs + sb4 * (1 + rng.below(3) as usize)).min(mi_cols);
        let bs = rng.below(SIZES as u64) as usize;
        let mi_row = rs + rng.below((re - rs) as u64) as usize;
        let mi_col = cs + rng.below((ce - cs) as u64) as usize;
        let seed = rng.next();
        let fill = |outside_seed: u64| {
            let mut b = TileBlocks::whole(mi_rows, mi_cols).unwrap();
            let mut inner = Rng(seed | 1);
            let mut outer = Rng(outside_seed | 1);
            for r in 0..mi_rows {
                for c in 0..mi_cols {
                    let inside = (rs..re).contains(&r) && (cs..ce).contains(&c);
                    let m = if inside {
                        random_mi(&mut inner)
                    } else {
                        random_mi(&mut outer)
                    };
                    b.fill(r, c, 1, 1, |x| *x = m);
                }
            }
            b
        };
        let a = fill(rng.next());
        let b = fill(rng.next());
        let refs = [
            rng.below(8) as i8,
            if rng.chance(2) {
                NONE
            } else {
                1 + rng.below(7) as i8
            },
        ];
        for compound in [false, true] {
            let refs = if compound && refs[1] == NONE {
                [refs[0], 2]
            } else {
                refs
            };
            let sa = search(
                &a,
                &h,
                (mi_row, mi_col, bs),
                (mi_rows, mi_cols),
                (rs, re, cs, ce),
                refs,
            )
            .find_mv_stack(compound);
            let sbk = search(
                &b,
                &h,
                (mi_row, mi_col, bs),
                (mi_rows, mi_cols),
                (rs, re, cs, ce),
                refs,
            )
            .find_mv_stack(compound);
            assert_eq!(sa, sbk, "stack depends on blocks outside the tile");
            assert!(sa.num_mv_found <= 8);
            found[sa.num_mv_found] += 1;
            let bw = block_width(bs) as i64;
            let bh = block_height(bs) as i64;
            for c in sa.stack.iter().take(sa.num_mv_found) {
                for mv in c.mv.iter().take(1 + usize::from(compound)) {
                    let top = -(mi_row as i64 * 32) - 128 - bh * 8;
                    let bottom =
                        (mi_rows as i64 - (bh / 4).max(1) - mi_row as i64) * 32 + 128 + bh * 8;
                    let left = -(mi_col as i64 * 32) - 128 - bw * 8;
                    let right =
                        (mi_cols as i64 - (bw / 4).max(1) - mi_col as i64) * 32 + 128 + bw * 8;
                    assert!((top..=bottom).contains(&(mv[0] as i64)), "{mv:?}");
                    assert!((left..=right).contains(&(mv[1] as i64)), "{mv:?}");
                }
            }
        }
    }
    eprintln!("mv stack NumMvFound histogram: {found:?}");
    assert!(found[3..].iter().sum::<u64>() > 100, "{found:?}");
}

/// Picks symbols for whole tiles: random, except that 4-symbol CDFs (the
/// MV joint among them) mostly pick 0 so that intra block copy vectors
/// equal their prediction, and replays `forced` first. Records where
/// `use_intrabc` was read, found by its CDF's address, so that a vector
/// `is_mv_valid` rejects can be backtracked.
struct Steer {
    encoder: Option<Encoder>,
    rng: Rng,
    adapting: bool,
    budget: usize,
    forced: Vec<usize>,
    log: Vec<usize>,
    ibc_ptr: Option<*const u16>,
    ibc_at: Vec<usize>,
}

impl Steer {
    fn new(encode: bool, seed: u64, adapting: bool, budget: usize, forced: Vec<usize>) -> Self {
        Steer {
            encoder: encode.then(Encoder::new),
            rng: Rng(seed | 1),
            adapting,
            budget,
            forced,
            log: Vec::new(),
            ibc_ptr: None,
            ibc_at: Vec::new(),
        }
    }
}

impl Symbols for &mut Steer {
    fn read_symbol(&mut self, cdf: &mut [u16]) -> usize {
        self.budget = self.budget.saturating_sub(1);
        let n = cdf.len() - 1;
        if self.ibc_ptr.is_none() && cdf == DEFAULT_INTRABC_CDF {
            self.ibc_ptr = Some(cdf.as_ptr());
        }
        let is_ibc = self.ibc_ptr == Some(cdf.as_ptr());
        if is_ibc {
            self.ibc_at.push(self.log.len());
        }
        let codable: Vec<usize> = match &self.encoder {
            Some(e) => (0..n).filter(|&s| e.codable(cdf, s)).collect(),
            None => (0..n).collect(),
        };
        let s = if let Some(&f) = self.forced.get(self.log.len()) {
            f
        } else if is_ibc && codable.contains(&1) && self.rng.below(100) < 60 {
            1
        } else if n == 4 && codable.contains(&0) && self.rng.below(100) < 92 {
            0
        } else {
            codable[self.rng.below(codable.len() as u64) as usize]
        };
        if let Some(e) = self.encoder.as_mut() {
            e.symbol(cdf, s, self.adapting);
        }
        self.log.push(s);
        s
    }

    fn exhausted(&self) -> bool {
        self.budget == 0
    }
}

/// Decodes tile `n` with steered symbols, backtracking every intra block
/// copy whose vector fails to `use_intrabc` 0.
fn steered_tile(
    seq: &SequenceHeader,
    hdr: &FrameHeader,
    blocks: &mut TileBlocks,
    n: u32,
    encode: bool,
    rng: &mut Rng,
) -> (Result<Option<Vec<u8>>>, u32) {
    let before = blocks.clone();
    let mut forced = Vec::new();
    for attempt in 0..3000 {
        *blocks = before.clone();
        let mut st = Steer::new(
            encode,
            rng.next(),
            !hdr.disable_cdf_update,
            300_000,
            forced.clone(),
        );
        let mut samples = Samples::new(seq, hdr).unwrap();
        let res = decode_tile(&mut st, seq, hdr, blocks, &mut samples, n).map(|_| ());
        match res {
            Ok(()) if st.budget > 0 => return (Ok(st.encoder.map(|e| e.finish(0))), attempt),
            Ok(()) => return (Ok(None), attempt),
            Err(Error::Invalid(m)) if m.contains("6.10.25") => {
                let i = *st.ibc_at.last().unwrap();
                assert_eq!(st.log[i], 1);
                forced = st.log[..i].to_vec();
                forced.push(0);
            }
            Err(e) => return (Err(e), attempt),
        }
    }
    (Ok(None), 3000)
}

fn screen_config(rng: &mut Rng) -> Config {
    let big = rng.chance(3);
    let (mw, mh) = if big { (1400, 600) } else { (300, 200) };
    Config {
        width: 1 + rng.below(mw) as u32,
        height: 1 + rng.below(mh) as u32,
        sb128: rng.chance(2),
        filter_intra: rng.chance(2),
        superres_code: None,
        cdef_bits: None,
        restoration: None,
        mono: rng.chance(8),
        subsampling: [(true, true), (true, false), (false, false)][rng.below(3) as usize],
        disable_cdf_update: rng.chance(4),
        tile_increments: (rng.below(4) as u32, rng.below(3) as u32),
        base_q_idx: [0, 1, 255, rng.below(256) as u32][rng.below(4) as usize],
        segments: Vec::new(),
        delta_q: None,
        tx_mode_select: rng.chance(2),
        reduced_tx_set: rng.chance(3),
        screen_content: true,
        intrabc: !rng.chance(4),
    }
}

/// Every intra block copy block the frame holds, with its vector checked
/// against the decode-order invariant.
fn check_intrabc(
    seq: &SequenceHeader,
    hdr: &FrameHeader,
    blocks: &TileBlocks,
    rows: usize,
    cols: usize,
) -> usize {
    let t = &hdr.tile_info;
    let mut n = 0;
    let sb128 = seq.use_128x128_superblock;
    let sx = i64::from(seq.color.subsampling_x);
    let sy = i64::from(seq.color.subsampling_y);
    for tr in 0..t.tile_rows.max(1) as usize {
        for tc in 0..t.tile_cols.max(1) as usize {
            let rs = t.mi_row_starts[tr] as usize;
            let re = (t.mi_row_starts[tr + 1] as usize).min(rows);
            let cs = t.mi_col_starts[tc] as usize;
            let ce = (t.mi_col_starts[tc + 1] as usize).min(cols);
            for r in rs..re {
                for c in cs..ce {
                    let m = blocks.mi(r, c);
                    if !m.is_inter {
                        continue;
                    }
                    let bs = usize::from(m.mi_size);
                    let (bw4, bh4) = (block_width(bs) / 4, block_height(bs) / 4);
                    if r % bh4 != 0 || c % bw4 != 0 {
                        continue;
                    }
                    let has_chroma = !seq.color.mono_chrome
                        && (bw4 > 1 || sx == 0 || c & 1 == 1)
                        && (bh4 > 1 || sy == 0 || r & 1 == 1);
                    let mv = m.mv_at(0);
                    let geo = (r as i64, c as i64, bs);
                    let tile = (rs as i64, re as i64, cs as i64, ce as i64);
                    let ch = has_chroma.then_some((sx, sy));
                    if let Err(e) = decoded_before(mv, geo, ch, tile, sb128) {
                        panic!(
                            "accepted intrabc vector breaks decode order: {e} mv {mv:?} geo {geo:?} tile {tile:?}"
                        );
                    }
                    assert_eq!(m.ref_frame, [0, NONE]);
                    n += 1;
                }
            }
        }
    }
    n
}

fn decode_bytes(
    seq: &SequenceHeader,
    hdr: &FrameHeader,
    tile: &[u8],
    n: u32,
    blocks: &mut TileBlocks,
) -> Result<()> {
    let sd = SymbolDecoder::init_symbol(tile, hdr.disable_cdf_update);
    let mut samples = Samples::new(seq, hdr)?;
    decode_tile(sd, seq, hdr, blocks, &mut samples, n)?.exit_symbol()
}

#[test]
fn screen_content_tiles_steered_then_damaged() {
    let mut rng = Rng(0x5c_0000_0003);
    let mut retries = 0;
    let (mut tiles, mut ibc, mut errs) = (0, 0, std::collections::BTreeMap::<String, u32>::new());
    for i in 0..ITERATIONS {
        let c = screen_config(&mut rng);
        let Ok((mut seq, hdr)) = headers(&c) else {
            continue;
        };
        seq.color.bit_depth = [8, 10, 12][i % 3];
        let (rows, cols) = (hdr.size.mi_rows as usize, hdr.size.mi_cols as usize);
        let mut written = TileBlocks::whole(rows, cols).unwrap();
        let mut good = Vec::new();
        for n in 0..hdr.tile_info.num_tiles() {
            let before = written.clone();
            let (r, tries) = steered_tile(&seq, &hdr, &mut written, n, true, &mut rng);
            retries += tries;
            match r {
                Ok(Some(bytes)) => {
                    let mut again = before.clone();
                    assert_eq!(
                        decode_bytes(&seq, &hdr, &bytes, n, &mut again),
                        Ok(()),
                        "{c:?}"
                    );
                    assert_eq!(again, written, "re-decode differs {c:?}");
                    good.push((n, bytes, before));
                    tiles += 1;
                }
                Ok(None) => break,
                Err(e) => {
                    *errs.entry(format!("{e:?}")).or_default() += 1;
                    break;
                }
            }
        }
        ibc += check_intrabc(&seq, &hdr, &written, rows, cols);
        for (n, bytes, before) in &good {
            for kind in 0..12 {
                let mut t = bytes.clone();
                match kind % 4 {
                    0 => t.truncate(rng.below(t.len() as u64 + 1) as usize),
                    1 => {
                        for _ in 0..1 + rng.below(4) {
                            if t.is_empty() {
                                break;
                            }
                            let k = rng.below(t.len() as u64) as usize;
                            t[k] ^= 1 << rng.below(8);
                        }
                    }
                    2 => {
                        let k = rng.below(t.len() as u64 + 1) as usize;
                        t.truncate(k);
                        t.extend((0..rng.below(40)).map(|_| rng.next() as u8));
                    }
                    _ => {
                        let k = rng.below(t.len() as u64 + 1) as usize;
                        t.iter_mut().skip(k).for_each(|b| *b = rng.next() as u8)
                    }
                }
                let mut blocks = before.clone();
                let _ = decode_bytes(&seq, &hdr, &t, *n, &mut blocks);
                ibc += check_intrabc(&seq, &hdr, &blocks, rows, cols);
            }
        }
        let mut blocks = TileBlocks::whole(rows, cols).unwrap();
        for n in 0..hdr.tile_info.num_tiles() {
            let (r, _) = steered_tile(&seq, &hdr, &mut blocks, n, false, &mut rng);
            if !matches!(r, Ok(Some(_)) | Ok(None)) {
                break;
            }
        }
        ibc += check_intrabc(&seq, &hdr, &blocks, rows, cols);
    }
    eprintln!(
        "retries {retries}, tiles {tiles}, intra block copy blocks checked {ibc}, errors {errs:#?}"
    );
    assert!(
        tiles > 100 && ibc > 2000,
        "{tiles} tiles, {ibc} intra block copy blocks"
    );
}
