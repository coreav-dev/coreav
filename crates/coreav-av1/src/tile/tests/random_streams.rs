//! Random intra frames over every bit depth, subsampling, quantizer delta,
//! quantizer matrix, segment quantizer, loop filter level, loop filter,
//! CDEF, superres, loop restoration and film grain setting and tool the
//! sequence header enables, with and without screen content tools and
//! intra block copy,
//! written as whole streams whose every tile is encoded from random symbols
//! the tile decoder asks for. Each stream that meets the
//! range requirements of section 7.13.2 must read back through the parser
//! to the samples its encoding reconstructed, and damaged tiles must fail
//! with a symbol error, never a reconstruction one. With
//! `COREAV_AV1_RANDOM_OUT` set, an ignored test writes such streams as IVF
//! files for the oracle comparison of `.github/workflows/av1-conformance.yml`.

use super::decode_tile;
use super::{Rng, bits, coverage, inter_streams, parse_frame};
use crate::Limits;
use crate::bits::BitReader;
use crate::blocks::{FrameBlocks, TileBlocks};
use crate::cdf::DEFAULT_INTRABC_CDF;
use crate::error::Error;
use crate::filter::{add_film_grain, postfilter};
use crate::frame::{FilmGrain, FrameHeader};
use crate::parser::{Obu, Parser};
use crate::picture::Picture;
use crate::recon::Samples;
use crate::sequence::SequenceHeader;
use crate::stored::Stored;
use crate::symbol::tests::Encoder;
use crate::symbol::{SymbolDecoder, Symbols};
use coreav_kernels_av1::conformance_broken;

/// The `loop_filter_ref_deltas` and `loop_filter_mode_deltas` a frame
/// updates, by index.
type LfDeltas = ([Option<i32>; 8], [Option<i32>; 2]);

#[derive(Clone, Debug)]
pub(super) struct Cfg {
    pub(super) w: u32,
    pub(super) h: u32,
    pub(super) sb128: bool,
    pub(super) filter_intra: bool,
    pub(super) edge: bool,
    pub(super) profile: u32,
    pub(super) high: bool,
    pub(super) twelve: bool,
    pub(super) mono: bool,
    pub(super) ss: (bool, bool),
    pub(super) sep_uv: bool,
    pub(super) base_q: u32,
    pub(super) dq: [i32; 5],
    pub(super) qm: Option<(u32, u32, u32)>,
    pub(super) tiles: (u32, u32),
    pub(super) tx_mode_select: bool,
    pub(super) reduced_tx_set: bool,
    pub(super) disable_cdf_update: bool,
    pub(super) segments: Vec<(usize, usize, i32)>,
    pub(super) delta_q_res: Option<u32>,
    pub(super) screen_content: bool,
    pub(super) intrabc: bool,
    /// `delta_lf_res` and `delta_lf_multi`.
    pub(super) delta_lf: Option<(u32, bool)>,
    /// `loop_filter_level`.
    pub(super) lf_level: [u32; 4],
    pub(super) lf_sharpness: u32,
    /// `loop_filter_delta_enabled`, with the reference and mode deltas
    /// it updates when `loop_filter_delta_update`.
    pub(super) lf_deltas: Option<Option<LfDeltas>>,
    pub(super) enable_cdef: bool,
    pub(super) cdef_damping_minus_3: u32,
    pub(super) cdef_bits: u32,
    /// `cdef_y_pri_strength`, `cdef_y_sec_strength`,
    /// `cdef_uv_pri_strength` and `cdef_uv_sec_strength` as read.
    pub(super) cdef_strengths: [[u32; 4]; 8],
    /// `coded_denom` when the frame is upscaled.
    pub(super) superres: Option<u32>,
    pub(super) enable_restoration: bool,
    /// `lr_type` per plane, `lr_unit_shift` with `lr_unit_extra_shift`,
    /// and `lr_uv_shift`.
    pub(super) lr_type: [u32; 3],
    pub(super) lr_unit_shift: (u32, u32),
    pub(super) lr_uv_shift: u32,
    /// `matrix_coefficients` `MC_IDENTITY`, in a color description.
    pub(super) mc_identity: bool,
    /// `film_grain_params()` when `film_grain_params_present`.
    pub(super) film_grain: Option<FilmGrain>,
}

pub(super) fn rand_cfg(rng: &mut Rng) -> Cfg {
    let (profile, high, twelve, mono, ss) = match rng.below(9) {
        0 => (0, false, false, false, (true, true)),
        1 => (0, true, false, false, (true, true)),
        2 => (0, rng.chance(2), false, true, (true, true)),
        3 => (1, false, false, false, (false, false)),
        4 => (1, true, false, false, (false, false)),
        5 => (2, true, true, false, (true, true)),
        6 => (2, true, true, false, (true, false)),
        7 => (2, true, true, false, (false, false)),
        _ => (2, rng.chance(2), false, false, (true, false)),
    };
    let mono = mono || (profile == 2 && twelve && rng.chance(8));
    let base_q = match rng.below(5) {
        0 => 0,
        1 => 255,
        _ => rng.below(80) as u32,
    };
    let mut dq = [0i32; 5];
    if rng.chance(2) {
        for d in dq.iter_mut() {
            *d = match rng.below(4) {
                0 => -64,
                1 => 63,
                2 => 0,
                _ => rng.below(128) as i32 - 64,
            };
        }
    }
    let (max_w, max_h, max_tiles_log2) = match rng.below(25) {
        0 => (1100, 700, 5),
        1..=5 => (300, 200, 3),
        _ => (90, 90, 3),
    };
    let mut c = Cfg {
        w: 1 + rng.below(max_w) as u32,
        h: 1 + rng.below(max_h) as u32,
        sb128: rng.chance(2),
        filter_intra: rng.chance(3) || !rng.chance(3),
        edge: !rng.chance(4),
        profile,
        high,
        twelve,
        mono,
        ss,
        sep_uv: rng.chance(2),
        base_q,
        dq,
        qm: rng.chance(2).then(|| {
            let mut q = || [0, 14, 15, rng.below(16) as u32][rng.below(4) as usize];
            (q(), q(), q())
        }),
        tiles: (
            rng.below(max_tiles_log2) as u32,
            rng.below(max_tiles_log2) as u32,
        ),
        tx_mode_select: !rng.chance(3),
        reduced_tx_set: rng.chance(4),
        disable_cdf_update: rng.chance(4),
        segments: if rng.chance(2) {
            let mut v = vec![(7, 6, 0)];
            v.retain(|_| rng.chance(3));
            for s in 0..8 {
                if rng.chance(2) {
                    let val = match rng.below(4) {
                        0 => -255,
                        1 => 255,
                        2 => -(base_q as i32),
                        _ => rng.below(511) as i32 - 255,
                    };
                    v.push((s, 0, val));
                }
            }
            v.push((7, 0, rng.below(60) as i32 - 30));
            for s in 0..8 {
                for feature in 1..5 {
                    if rng.chance(3) {
                        let val = [-63, 63, rng.below(127) as i32 - 63][rng.below(3) as usize];
                        v.push((s, feature, val));
                    }
                }
            }
            v
        } else {
            Vec::new()
        },
        delta_q_res: rng.chance(3).then(|| rng.below(4) as u32),
        delta_lf: rng.chance(2).then(|| (rng.below(4) as u32, rng.chance(2))),
        lf_level: if rng.chance(5) {
            [0; 4]
        } else {
            let mut level = || [0, 63, 1 + rng.below(62) as u32][rng.below(3) as usize];
            [level(), level(), level(), level()]
        },
        lf_sharpness: rng.below(8) as u32,
        lf_deltas: rng.chance(2).then(|| {
            rng.chance(2).then(|| {
                let mut delta = || {
                    rng.chance(2)
                        .then(|| [-64, 63, rng.below(128) as i32 - 64][rng.below(3) as usize])
                };
                (
                    [
                        delta(),
                        delta(),
                        delta(),
                        delta(),
                        delta(),
                        delta(),
                        delta(),
                        delta(),
                    ],
                    [delta(), delta()],
                )
            })
        }),
        enable_cdef: !rng.chance(5),
        cdef_damping_minus_3: rng.below(4) as u32,
        cdef_bits: rng.below(4) as u32,
        superres: rng.chance(3).then(|| rng.below(8) as u32),
        enable_restoration: !rng.chance(4),
        lr_type: std::array::from_fn(|_| rng.below(4) as u32),
        lr_unit_shift: (rng.below(2) as u32, rng.below(2) as u32),
        lr_uv_shift: rng.below(2) as u32,
        cdef_strengths: std::array::from_fn(|_| {
            [
                rng.below(16) as u32,
                rng.below(4) as u32,
                rng.below(16) as u32,
                rng.below(4) as u32,
            ]
        }),
        screen_content: rng.chance(2),
        intrabc: !rng.chance(3),
        mc_identity: false,
        film_grain: None,
    };
    draw_format_grain(rng, &mut c);
    if c.screen_content && c.intrabc {
        c.superres = None;
        c.w = c.w.max(321 + rng.below(400) as u32);
        c.h = c.h.max(65 + rng.below(200) as u32);
        if !rng.chance(4) {
            c.tiles.0 = 0;
        }
    }
    c
}

/// `matrix_coefficients` and `film_grain_params()` for the format of `c`:
/// `MC_IDENTITY` only for 4:4:4, as section 6.4.2 requires.
fn draw_format_grain(rng: &mut Rng, c: &mut Cfg) {
    c.mc_identity = !c.mono && c.ss == (false, false) && rng.chance(3);
    c.film_grain = (!rng.chance(3)).then(|| rand_grain(rng, c.mono, c.ss));
}

/// Up to `max` points of a piecewise linear scaling function: increasing
/// values and any scalings. Returns their count.
fn rand_points(rng: &mut Rng, max: usize, values: &mut [u8], scalings: &mut [u8]) -> u8 {
    let n = match rng.below(4) {
        0 => 0,
        1 => 1,
        2 => max,
        _ => rng.below(max as u64 + 1) as usize,
    };
    let mut picked = [false; 256];
    let mut chosen = 0;
    while chosen < n {
        let v = match rng.below(4) {
            0 => 0,
            1 => 255,
            _ => rng.below(256) as usize,
        };
        if !picked[v] {
            picked[v] = true;
            chosen += 1;
        }
    }
    let sorted = (0..256).filter(|&v| picked[v]);
    for (i, v) in sorted.enumerate() {
        values[i] = v as u8;
        scalings[i] = [0, 255, rng.below(256) as u8][rng.below(3) as usize];
    }
    n as u8
}

/// Random `film_grain_params()` of a shown key frame, holding to what
/// their semantics require: increasing points, and in 4:2:0 points for
/// both chroma planes or neither.
pub(super) fn rand_grain(rng: &mut Rng, mono: bool, ss: (bool, bool)) -> FilmGrain {
    let mut g = FilmGrain::NONE;
    if rng.chance(5) {
        return g;
    }
    g.apply_grain = true;
    g.update_grain = true;
    g.grain_seed = rng.below(1 << 16) as u16;
    g.num_y_points = rand_points(rng, 14, &mut g.point_y_value, &mut g.point_y_scaling);
    g.chroma_scaling_from_luma = !mono && rng.chance(4);
    if !(mono || g.chroma_scaling_from_luma || (ss.0 && ss.1 && g.num_y_points == 0)) {
        g.num_cb_points = rand_points(rng, 10, &mut g.point_cb_value, &mut g.point_cb_scaling);
        g.num_cr_points = rand_points(rng, 10, &mut g.point_cr_value, &mut g.point_cr_scaling);
        if ss.0 && ss.1 && (g.num_cb_points == 0) != (g.num_cr_points == 0) {
            let none = FilmGrain::NONE;
            (g.num_cb_points, g.point_cb_value, g.point_cb_scaling) =
                (0, none.point_cb_value, none.point_cb_scaling);
            (g.num_cr_points, g.point_cr_value, g.point_cr_scaling) =
                (0, none.point_cr_value, none.point_cr_scaling);
        }
    }
    g.grain_scaling_minus_8 = rng.below(4) as u8;
    g.ar_coeff_lag = rng.below(4) as u8;
    let lag = usize::from(g.ar_coeff_lag);
    let num_pos_luma = 2 * lag * (lag + 1);
    let coeff = |rng: &mut Rng| [0, 255, 128, rng.below(256) as u8][rng.below(4) as usize];
    let num_pos_chroma = if g.num_y_points > 0 {
        g.ar_coeffs_y_plus_128[..num_pos_luma].fill_with(|| coeff(rng));
        num_pos_luma + 1
    } else {
        num_pos_luma
    };
    if g.chroma_scaling_from_luma || g.num_cb_points > 0 {
        g.ar_coeffs_cb_plus_128[..num_pos_chroma].fill_with(|| coeff(rng));
    }
    if g.chroma_scaling_from_luma || g.num_cr_points > 0 {
        g.ar_coeffs_cr_plus_128[..num_pos_chroma].fill_with(|| coeff(rng));
    }
    g.ar_coeff_shift_minus_6 = rng.below(4) as u8;
    g.grain_scale_shift = rng.below(4) as u8;
    if g.num_cb_points > 0 {
        (g.cb_mult, g.cb_luma_mult) = (coeff(rng), coeff(rng));
        g.cb_offset = rng.below(512) as u16;
    }
    if g.num_cr_points > 0 {
        (g.cr_mult, g.cr_luma_mult) = (coeff(rng), coeff(rng));
        g.cr_offset = rng.below(512) as u16;
    }
    g.overlap_flag = rng.chance(2);
    g.clip_to_restricted_range = rng.chance(2);
    g
}

/// The fields of `film_grain_params()` (5.9.30) for `g`, of a frame of a
/// sequence with `film_grain_params_present` that reads them, with
/// `update_grain` 1 when the frame is an inter frame.
pub(super) fn grain_fields(
    f: &mut Vec<(u32, u32)>,
    g: &FilmGrain,
    mono: bool,
    ss: (bool, bool),
    inter: bool,
) {
    f.push((u32::from(g.apply_grain), 1));
    if !g.apply_grain {
        return;
    }
    f.push((u32::from(g.grain_seed), 16));
    if inter {
        f.push((1, 1));
    }
    let mut points = |n: u8, values: &[u8], scalings: &[u8], bits: u32| {
        f.push((u32::from(n), bits));
        for (&v, &s) in values.iter().zip(scalings).take(usize::from(n)) {
            f.extend([(u32::from(v), 8), (u32::from(s), 8)]);
        }
    };
    points(g.num_y_points, &g.point_y_value, &g.point_y_scaling, 4);
    if !mono {
        f.push((u32::from(g.chroma_scaling_from_luma), 1));
    }
    if !(mono || g.chroma_scaling_from_luma || (ss.0 && ss.1 && g.num_y_points == 0)) {
        let mut points = |n: u8, values: &[u8], scalings: &[u8]| {
            f.push((u32::from(n), 4));
            for (&v, &s) in values.iter().zip(scalings).take(usize::from(n)) {
                f.extend([(u32::from(v), 8), (u32::from(s), 8)]);
            }
        };
        points(g.num_cb_points, &g.point_cb_value, &g.point_cb_scaling);
        points(g.num_cr_points, &g.point_cr_value, &g.point_cr_scaling);
    }
    f.extend([
        (u32::from(g.grain_scaling_minus_8), 2),
        (u32::from(g.ar_coeff_lag), 2),
    ]);
    let lag = usize::from(g.ar_coeff_lag);
    let num_pos_luma = 2 * lag * (lag + 1);
    let num_pos_chroma = num_pos_luma + usize::from(g.num_y_points > 0);
    let mut coeffs = |c: &[u8], n: usize| f.extend(c.iter().take(n).map(|&c| (u32::from(c), 8)));
    if g.num_y_points > 0 {
        coeffs(&g.ar_coeffs_y_plus_128, num_pos_luma);
    }
    if g.chroma_scaling_from_luma || g.num_cb_points > 0 {
        coeffs(&g.ar_coeffs_cb_plus_128, num_pos_chroma);
    }
    if g.chroma_scaling_from_luma || g.num_cr_points > 0 {
        coeffs(&g.ar_coeffs_cr_plus_128, num_pos_chroma);
    }
    f.extend([
        (u32::from(g.ar_coeff_shift_minus_6), 2),
        (u32::from(g.grain_scale_shift), 2),
    ]);
    if g.num_cb_points > 0 {
        f.extend([
            (u32::from(g.cb_mult), 8),
            (u32::from(g.cb_luma_mult), 8),
            (u32::from(g.cb_offset), 9),
        ]);
    }
    if g.num_cr_points > 0 {
        f.extend([
            (u32::from(g.cr_mult), 8),
            (u32::from(g.cr_luma_mult), 8),
            (u32::from(g.cr_offset), 9),
        ]);
    }
    f.extend([
        (u32::from(g.overlap_flag), 1),
        (u32::from(g.clip_to_restricted_range), 1),
    ]);
}

fn seq_fields(c: &Cfg) -> Vec<(u32, u32)> {
    let mut f = vec![
        (c.profile, 3),
        (1, 1),
        (1, 1),
        (0, 5),
        (15, 4),
        (15, 4),
        (c.w - 1, 16),
        (c.h - 1, 16),
        (u32::from(c.sb128), 1),
        (u32::from(c.filter_intra), 1),
        (u32::from(c.edge), 1),
        (u32::from(c.superres.is_some()), 1),
        (u32::from(c.enable_cdef), 1),
        (u32::from(c.enable_restoration), 1),
    ];
    color_config(c, &mut f);
    f.push((u32::from(c.film_grain.is_some()), 1));
    f
}

/// `color_config( )` (5.5.2) of `c`, with no color description and the
/// studio swing.
pub(super) fn color_config(c: &Cfg, f: &mut Vec<(u32, u32)>) {
    f.push((u32::from(c.high), 1));
    if c.profile == 2 && c.high {
        f.push((u32::from(c.twelve), 1));
    }
    if c.profile != 1 {
        f.push((u32::from(c.mono), 1));
    }
    if c.mc_identity {
        f.extend([(1, 1), (2, 8), (2, 8), (0, 8)]);
    } else {
        f.push((0, 1));
    }
    if c.mono {
        f.push((0, 1));
    } else {
        f.push((0, 1));
        if c.profile == 2 && c.twelve {
            f.push((u32::from(c.ss.0), 1));
            if c.ss.0 {
                f.push((u32::from(c.ss.1), 1));
            }
        }
        if c.ss.0 && c.ss.1 {
            f.push((0, 2));
        }
        f.push((u32::from(c.sep_uv), 1));
    }
}

pub(super) fn delta(f: &mut Vec<(u32, u32)>, d: i32) {
    if d == 0 {
        f.push((0, 1));
    } else {
        f.push((1, 1));
        f.push(((d as u32) & 0x7f, 7));
    }
}

fn frame_fields(
    c: &Cfg,
    seq: &SequenceHeader,
    planes: usize,
    sep_uv: bool,
) -> (Vec<(u32, u32)>, [i32; 5]) {
    let intrabc = c.screen_content && c.intrabc;
    let mut f = vec![
        (u32::from(c.disable_cdf_update), 1),
        (u32::from(c.screen_content), 1),
    ];
    if c.screen_content {
        f.push((0, 1));
    }
    let mut width = c.w;
    if let Some(coded_denom) = c.superres {
        f.extend([(1, 1), (coded_denom, 3)]);
        let denom = coded_denom + 9;
        width = (c.w * 8 + denom / 2) / denom;
    }
    f.push((0, 1));
    if c.screen_content && width == c.w {
        f.push((u32::from(intrabc), 1));
    }
    f.push((1, 1));
    let tile_log2 = |blk: u32, target: u32| (0..).find(|&k| (blk << k) >= target).unwrap_or(0);
    let mi = |v: u32| 2 * ((v + 7) >> 3);
    let sh = if c.sb128 { 5 } else { 4 };
    let sb_cols = (mi(width) + (1 << sh) - 1) >> sh;
    let sb_rows = (mi(c.h) + (1 << sh) - 1) >> sh;
    let max_cols = tile_log2(1, sb_cols.min(64));
    let max_rows = tile_log2(1, sb_rows.min(64));
    let tc = c.tiles.0.min(max_cols);
    let tr = c.tiles.1.min(max_rows);
    f.extend(std::iter::repeat_n((1, 1), tc as usize));
    if tc < max_cols {
        f.push((0, 1));
    }
    f.extend(std::iter::repeat_n((1, 1), tr as usize));
    if tr < max_rows {
        f.push((0, 1));
    }
    if tc + tr > 0 {
        f.extend([(0, tc + tr), (1, 2)]);
    }
    f.push((c.base_q, 8));
    let mut dq = c.dq;
    delta(&mut f, dq[0]);
    if planes > 1 {
        let diff = sep_uv && (dq[3] != dq[1] || dq[4] != dq[2]);
        if sep_uv {
            f.push((u32::from(diff), 1));
        }
        delta(&mut f, dq[1]);
        delta(&mut f, dq[2]);
        if diff {
            delta(&mut f, dq[3]);
            delta(&mut f, dq[4]);
        } else {
            dq[3] = dq[1];
            dq[4] = dq[2];
        }
    } else {
        dq[1..].iter_mut().for_each(|d| *d = 0);
    }
    if let Some((y, u, v)) = c.qm {
        f.extend([(1, 1), (y, 4), (u, 4)]);
        if sep_uv {
            f.push((v, 4));
        }
    } else {
        f.push((0, 1));
    }
    f.push((u32::from(!c.segments.is_empty()), 1));
    if !c.segments.is_empty() {
        const FEATURE_BITS: [(u32, bool); 8] = [
            (8, true),
            (6, true),
            (6, true),
            (6, true),
            (6, true),
            (3, false),
            (0, false),
            (0, false),
        ];
        for i in 0..8 {
            for (j, (width, signed)) in FEATURE_BITS.iter().enumerate() {
                match c
                    .segments
                    .iter()
                    .rev()
                    .find(|&&(s, feature, _)| s == i && feature == j)
                {
                    Some(&(_, _, value)) => {
                        f.push((1, 1));
                        if *signed {
                            f.push(((value as u32) & ((1 << (width + 1)) - 1), width + 1));
                        } else {
                            f.push((value as u32, *width));
                        }
                    }
                    None => f.push((0, 1)),
                }
            }
        }
    }
    if c.base_q > 0 {
        f.push((u32::from(c.delta_q_res.is_some()), 1));
        if let Some(res) = c.delta_q_res {
            f.push((res, 2));
            if !intrabc {
                f.push((u32::from(c.delta_lf.is_some()), 1));
                if let Some((lf_res, multi)) = c.delta_lf {
                    f.extend([(lf_res, 2), (u32::from(multi), 1)]);
                }
            }
        }
    }
    let lossless = parse_frame(seq, &f)
        .map(|h| h.coded_lossless)
        .unwrap_or(true);
    if !lossless && !intrabc {
        let [l0, l1, l2, l3] = c.lf_level;
        f.extend([(l0, 6), (l1, 6)]);
        if planes > 1 && (l0 != 0 || l1 != 0) {
            f.extend([(l2, 6), (l3, 6)]);
        }
        f.extend([(c.lf_sharpness, 3), (u32::from(c.lf_deltas.is_some()), 1)]);
        if let Some(update) = c.lf_deltas {
            f.push((u32::from(update.is_some()), 1));
            if let Some((refs, modes)) = update {
                for delta in refs.iter().chain(&modes) {
                    f.push((u32::from(delta.is_some()), 1));
                    if let Some(d) = delta {
                        f.push(((*d as u32) & 0x7f, 7));
                    }
                }
            }
        }
        if c.enable_cdef {
            f.extend([(c.cdef_damping_minus_3, 2), (c.cdef_bits, 2)]);
            for s in c.cdef_strengths.iter().take(1 << c.cdef_bits) {
                f.extend([(s[0], 4), (s[1], 2)]);
                if planes > 1 {
                    f.extend([(s[2], 4), (s[3], 2)]);
                }
            }
        }
    }
    let all_lossless = lossless && width == c.w;
    if !all_lossless && !intrabc && c.enable_restoration {
        let types = &c.lr_type[..planes];
        f.extend(types.iter().map(|&t| (t, 2)));
        if types.iter().any(|&t| t != 0) {
            let (shift, extra) = c.lr_unit_shift;
            f.push((shift, 1));
            if !c.sb128 && shift == 1 {
                f.push((extra, 1));
            }
            if seq.color.subsampling_x
                && seq.color.subsampling_y
                && types[1..].iter().any(|&t| t != 0)
            {
                f.push((c.lr_uv_shift, 1));
            }
        }
    }
    if !lossless {
        f.push((u32::from(c.tx_mode_select), 1));
    }
    f.push((u32::from(c.reduced_tx_set), 1));
    if let Some(g) = &c.film_grain {
        grain_fields(&mut f, g, c.mono, c.ss, false);
    }
    (f, dq)
}

/// An encoder that chooses a random symbol among those it can code,
/// symbol 0 more often by `zero_bias` in 8, after replaying `forced`.
/// It records the symbols it chose and where `use_intrabc` was read (found
/// by its CDF's address), chooses `use_intrabc` 1 three times in four, and
/// makes the `mv_joint` after it mostly 0, so that the vector is its
/// prediction. Intra frames that allow intra block copy are made at least
/// 321 samples wide, mostly in one tile column, so that a prediction can
/// meet the decode delay of `is_mv_valid` (6.10.25).
struct Picky {
    encoder: Encoder,
    rng: Rng,
    adapting: bool,
    zero_bias: u64,
    forced: Vec<usize>,
    log: Vec<usize>,
    intrabc_cdf: Option<*const u16>,
    intrabc_at: Vec<usize>,
}

impl Symbols for &mut Picky {
    fn read_symbol(&mut self, cdf: &mut [u16]) -> usize {
        let n = cdf.len() - 1;
        if self.intrabc_cdf.is_none() && cdf == DEFAULT_INTRABC_CDF {
            self.intrabc_cdf = Some(cdf.as_ptr());
        }
        let joint = self
            .intrabc_at
            .last()
            .is_some_and(|&i| i + 1 == self.log.len() && self.log.get(i) == Some(&1));
        let intrabc = self.intrabc_cdf == Some(cdf.as_ptr());
        if intrabc {
            self.intrabc_at.push(self.log.len());
        }
        let codable: Vec<usize> = (0..n).filter(|&s| self.encoder.codable(cdf, s)).collect();
        let symbol = if let Some(&s) = self.forced.get(self.log.len()) {
            s
        } else if intrabc && codable.contains(&1) && !self.rng.chance(4) {
            1
        } else if codable[0] == 0
            && (joint && !self.rng.chance(8) || self.rng.below(8) < self.zero_bias)
        {
            0
        } else {
            codable[self.rng.below(codable.len() as u64) as usize]
        };
        self.encoder.symbol(cdf, symbol, self.adapting);
        self.log.push(symbol);
        symbol
    }

    fn exhausted(&self) -> bool {
        false
    }
}

fn leb128(mut v: usize, out: &mut Vec<u8>) {
    loop {
        let b = (v & 0x7f) as u8;
        v >>= 7;
        if v == 0 {
            out.push(b);
            break;
        }
        out.push(b | 0x80);
    }
}

pub(super) fn obu(kind: u8, payload: &[u8], out: &mut Vec<u8>) {
    out.push((kind << 3) | 2);
    leb128(payload.len(), out);
    out.extend_from_slice(payload);
}

pub(super) fn with_trailing(fields: &[(u32, u32)]) -> Vec<u8> {
    let mut f = fields.to_vec();
    f.push((1, 1));
    bits(&f)
}

/// A random frame that meets the range requirements of section 7.13.2:
/// its headers, its stream (temporal delimiter, sequence header and frame
/// OBUs), its encoded tiles and the samples their encoding reconstructed.
/// `None` when the configuration is one the stream cannot carry or its
/// samples break a range requirement.
pub(crate) struct Frame {
    pub(crate) seq: SequenceHeader,
    pub(crate) hdr: FrameHeader,
    stream: Vec<u8>,
    tiles: Vec<Vec<u8>>,
    samples: Samples,
}

/// The narrowest upscaled `FrameWidth` whose output the oracle gives as
/// sections 5.9.8 and 7.16 specify. Below it, its output is that of a
/// `FrameWidth` of `Min(16, UpscaledWidth)`, so the random frames stay at
/// or above it. Annex A.3 requires it of every stream at a defined level.
pub(super) const MIN_ORACLE_DOWNSCALED_WIDTH: u32 = 16;

fn build(rng: &mut Rng) -> Option<Frame> {
    let c = rand_cfg(rng);
    build_from(rng, c)
}

/// A random frame of the configuration `c`, as [`build`] makes it.
fn build_from(rng: &mut Rng, c: Cfg) -> Option<Frame> {
    let sf = seq_fields(&c);
    let seq_bytes = with_trailing(&sf);
    let seq = SequenceHeader::parse(&mut BitReader::new(&seq_bytes, None)).ok()?;
    let planes = seq.color.num_planes();
    let (ff, _) = frame_fields(&c, &seq, planes, seq.color.separate_uv_delta_q);
    let hdr = parse_frame(&seq, &ff).ok()?;
    let q = &hdr.quantization;
    assert_eq!(q.using_qmatrix, c.qm.is_some(), "{c:?}");
    assert_eq!(i32::from(q.delta_q_y_dc), c.dq[0], "{c:?}");
    assert_eq!(hdr.segmentation.enabled, !c.segments.is_empty(), "{c:?}");
    assert_eq!(hdr.allow_screen_content_tools, c.screen_content, "{c:?}");
    assert_eq!(hdr.allow_intrabc, c.screen_content && c.intrabc, "{c:?}");
    assert_eq!(
        hdr.film_grain,
        c.film_grain.unwrap_or(FilmGrain::NONE),
        "{c:?}"
    );
    assert_eq!(seq.color.matrix_coefficients == 0, c.mc_identity, "{c:?}");
    let ssx = seq.color.subsampling_x;
    let s = &hdr.size;
    let upscales = |sub: bool| {
        let r = |v: u32| (v + u32::from(sub)) >> u8::from(sub);
        r(s.upscaled_width) > r(s.frame_width)
    };
    if s.use_superres
        && (s.frame_width < MIN_ORACLE_DOWNSCALED_WIDTH
            || !(upscales(false) && (planes == 1 || upscales(ssx))))
    {
        return None;
    }
    let (rows, cols) = (hdr.size.mi_rows as usize, hdr.size.mi_cols as usize);
    let c = &seq.color;
    let sub = (usize::from(c.subsampling_x), usize::from(c.subsampling_y));
    let mut written = TileBlocks::new(0..rows, 0..cols, sub).ok()?;
    let mut samples = Samples::new(&seq, &hdr).ok()?;
    let mut tiles = Vec::new();
    let zero_bias = rng.below(8);
    let mut broken = false;
    for tile_num in 0..hdr.tile_info.num_tiles() {
        let tile = encode_tile(
            rng,
            zero_bias,
            &seq,
            &hdr,
            &mut written,
            &mut samples,
            tile_num,
        )?;
        broken |= conformance_broken();
        tiles.push(tile);
    }
    if broken {
        return None;
    }
    let mut samples = postfilter(&seq, &hdr, &FrameBlocks::of_one(written), samples)
        .expect("the in-loop filters refuse a frame its tiles reconstructed");
    add_film_grain(&seq, &hdr, &mut samples)
        .expect("film grain synthesis refuses a frame the in-loop filters gave");
    let mut frame = bits(&ff);
    let n = tiles.len();
    if n > 1 {
        frame.push(0);
    }
    let tsb = hdr.tile_info.tile_size_bytes as usize;
    for (i, t) in tiles.iter().enumerate() {
        if i + 1 < n {
            let s = t.len() - 1;
            frame.extend((0..tsb).map(|k| (s >> (8 * k)) as u8));
        }
        frame.extend_from_slice(t);
    }
    let mut stream = Vec::new();
    obu(2, &[], &mut stream);
    obu(1, &seq_bytes, &mut stream);
    obu(6, &frame, &mut stream);
    Some(Frame {
        seq,
        hdr,
        stream,
        tiles,
        samples,
    })
}

/// Encodes tile `tile_num` from random symbols, then again with
/// `use_intrabc` 0 for each intra block copy whose vector `is_mv_valid`
/// (6.10.25) rejects, up to 200 times. Range breaks recorded before the
/// encoding that is kept are cleared.
fn encode_tile(
    rng: &mut Rng,
    zero_bias: u64,
    seq: &SequenceHeader,
    hdr: &FrameHeader,
    written: &mut TileBlocks,
    samples: &mut Samples,
    tile_num: u32,
) -> Option<Vec<u8>> {
    let (blocks, pixels) = (written.clone(), samples.clone());
    let mut forced = Vec::new();
    for _ in 0..200 {
        conformance_broken();
        let mut enc = Picky {
            encoder: Encoder::new(),
            rng: Rng(rng.next() | 1),
            adapting: !hdr.disable_cdf_update,
            zero_bias,
            forced: std::mem::take(&mut forced),
            log: Vec::new(),
            intrabc_cdf: None,
            intrabc_at: Vec::new(),
        };
        match decode_tile(&mut enc, seq, hdr, written, samples, tile_num) {
            Ok(_) => return Some(enc.encoder.finish(0)),
            Err(Error::Invalid(why)) if why.contains("6.10.25") => {
                let i = *enc.intrabc_at.last()?;
                forced = enc.log.get(..i)?.to_vec();
                forced.push(0);
                *written = blocks.clone();
                *samples = pixels.clone();
            }
            Err(_) => return None,
        }
    }
    None
}

/// `count` random frames from `seed`.
pub(crate) fn frames(seed: u64, count: usize) -> Vec<Frame> {
    let mut rng = Rng(0x5eed_0000_0000_0001 ^ seed.wrapping_mul(0x9e37_79b9));
    let mut made = Vec::new();
    let mut tries = 0;
    while made.len() < count {
        tries += 1;
        assert!(
            tries < count * 20,
            "{} of {count} frames in {tries} tries",
            made.len()
        );
        made.extend(build(&mut rng));
    }
    made
}

/// A configuration that allows intra block copy, at the edges mode `mode`
/// (0 to 5) chooses: several tile columns, several tile rows, monochrome,
/// 4:2:2, 4:4:4, and odd sizes whose decoded area is wider and taller than
/// the frame.
fn intrabc_cfg(rng: &mut Rng, mode: u64) -> Cfg {
    let mut c = rand_cfg(rng);
    c.screen_content = true;
    c.intrabc = true;
    c.superres = None;
    c.w = c.w.max(321 + rng.below(400) as u32);
    c.h = c.h.max(65 + rng.below(200) as u32);
    match mode {
        0 => {
            c.tiles.0 = 1 + rng.below(2) as u32;
            c.w = 640 + rng.below(700) as u32;
        }
        1 => {
            c.tiles = (0, 1 + rng.below(2) as u32);
            c.h = 130 + rng.below(300) as u32;
        }
        2 => {
            (c.profile, c.high, c.twelve, c.mono, c.ss) =
                (0, rng.chance(2), false, true, (true, true));
            c.tiles.0 = 0;
        }
        3 => {
            (c.profile, c.high, c.twelve, c.mono, c.ss) =
                (2, true, rng.chance(2), false, (true, false));
            c.tiles.0 = 0;
        }
        4 => {
            (c.profile, c.high, c.twelve, c.mono, c.ss) =
                (1, rng.chance(2), false, false, (false, false));
            c.tiles.0 = 0;
        }
        _ => {
            c.w = (321 + rng.below(20) as u32) | 1;
            c.h = (65 + rng.below(20) as u32) | 1;
            c.tiles = (0, 0);
        }
    }
    draw_format_grain(rng, &mut c);
    c
}

/// `count` random frames from `seed` that allow intra block copy, the
/// modes of [`intrabc_cfg`] in turn.
fn intrabc_frames(seed: u64, count: usize) -> Vec<Frame> {
    let mut rng = Rng(0x1bc0_0000_0000_0001 ^ seed.wrapping_mul(0x9e37_79b9));
    let mut made = Vec::new();
    let mut tries = 0;
    while made.len() < count {
        tries += 1;
        assert!(
            tries < count * 30,
            "{} of {count} frames in {tries} tries",
            made.len()
        );
        let c = intrabc_cfg(&mut rng, tries as u64 % 6);
        made.extend(build_from(&mut rng, c));
    }
    made
}

/// `frame`'s stream as a one-frame IVF file.
fn ivf(frame: &Frame) -> Vec<u8> {
    let (width, height) = (
        frame.hdr.size.upscaled_width as u16,
        frame.hdr.size.frame_height as u16,
    );
    let mut ivf = Vec::new();
    ivf.extend(b"DKIF");
    ivf.extend(0u16.to_le_bytes());
    ivf.extend(32u16.to_le_bytes());
    ivf.extend(b"AV01");
    ivf.extend(width.to_le_bytes());
    ivf.extend(height.to_le_bytes());
    ivf.extend(30u32.to_le_bytes());
    ivf.extend(1u32.to_le_bytes());
    ivf.extend(1u32.to_le_bytes());
    ivf.extend(0u32.to_le_bytes());
    ivf.extend((frame.stream.len() as u32).to_le_bytes());
    ivf.extend(0u64.to_le_bytes());
    ivf.extend(&frame.stream);
    ivf
}

/// The rows of every plane of `picture`.
pub(super) fn rows(picture: &Picture) -> Vec<String> {
    (0..picture.planes())
        .flat_map(|plane| {
            let height = picture.size(plane).unwrap().1;
            (0..height).map(move |y| format!("{:?}", picture.row(plane, y).unwrap()))
        })
        .collect()
}

/// The parser after reading `stream`, whose one frame it must complete.
fn read(stream: &[u8]) -> Parser {
    let mut parser = Parser::new(Limits::default());
    let mut rest = stream;
    let mut complete = false;
    while !rest.is_empty() {
        let (obu, used) = parser.read_obu(rest).unwrap();
        if let Obu::TileGroup { frame_complete, .. } = obu {
            complete = frame_complete;
        }
        rest = &rest[used..];
    }
    assert!(complete);
    parser
}

#[test]
fn random_frames_read_back_to_the_samples_their_encoding_reconstructed() {
    let frames = frames(1, 100);
    coverage::take();
    for (i, frame) in frames.into_iter().enumerate() {
        let parser = read(&frame.stream);
        let c = &frame.seq.color;
        let expected = Picture::new(
            Stored::of(frame.samples),
            None,
            frame.hdr.size.upscaled_width as usize,
            frame.hdr.size.frame_height as usize,
            (c.subsampling_x, c.subsampling_y),
            c.num_planes(),
            c.bit_depth,
        );
        assert!(
            rows(parser.picture().unwrap()) == rows(&expected),
            "frame {i}"
        );
    }
    let seen = coverage::take();
    assert!(seen.palettes > 0 && seen.intrabc_blocks > 0, "{seen:?}");
}

#[test]
fn intrabc_frames_at_tile_and_format_edges_read_back_and_damaged_ones_never_panic() {
    let mut rng = Rng(0x1bc0_0000_0000_0005);
    let frames = intrabc_frames(5, 12);
    coverage::take();
    for (i, frame) in frames.into_iter().enumerate() {
        let parser = read(&frame.stream);
        let c = &frame.seq.color;
        let expected = Picture::new(
            Stored::of(frame.samples),
            None,
            frame.hdr.size.upscaled_width as usize,
            frame.hdr.size.frame_height as usize,
            (c.subsampling_x, c.subsampling_y),
            c.num_planes(),
            c.bit_depth,
        );
        assert!(
            rows(parser.picture().unwrap()) == rows(&expected),
            "frame {i}"
        );
        for kind in 0..8 {
            let mut s = frame.stream.clone();
            let at = s.len() - 1 - rng.below((s.len() / 2) as u64) as usize;
            match kind % 3 {
                0 => s[at] ^= 1 << rng.below(8),
                1 => s[at..].iter_mut().for_each(|b| *b = rng.next() as u8),
                _ => s[at..].iter_mut().for_each(|b| *b = 0xff),
            }
            let mut parser = Parser::new(Limits::default());
            let mut rest = s.as_slice();
            while !rest.is_empty() {
                match parser.read_obu(rest) {
                    Ok((_, used)) => rest = &rest[used..],
                    Err(Error::Invalid(why)) => {
                        assert!(
                            !why.contains("outside the frame") && !why.contains("out of range"),
                            "frame {i}: {why}"
                        );
                        break;
                    }
                    Err(_) => break,
                }
            }
        }
    }
    assert!(coverage::take().intrabc_blocks > 0);
}

#[test]
fn damaged_tiles_fail_with_symbol_errors_never_reconstruction_ones() {
    let mut rng = Rng(0xbad0_0000_0000_0003);
    for frame in frames(3, 40) {
        let (seq, hdr) = (&frame.seq, &frame.hdr);
        for (tile_num, tile) in frame.tiles.iter().enumerate() {
            for kind in 0..12 {
                let mut t = tile.clone();
                let at = rng.below(t.len() as u64) as usize;
                match kind % 4 {
                    0 => t.truncate(at),
                    1 => t[at] ^= 1 << rng.below(8),
                    2 => t[at..].iter_mut().for_each(|b| *b = rng.next() as u8),
                    _ => t[at..].iter_mut().for_each(|b| *b = 0xff),
                }
                let mut blocks =
                    TileBlocks::whole(hdr.size.mi_rows as usize, hdr.size.mi_cols as usize)
                        .unwrap();
                let mut samples = Samples::new(seq, hdr).unwrap();
                let decoder = SymbolDecoder::init_symbol(&t, hdr.disable_cdf_update);
                let result = decode_tile(
                    decoder,
                    seq,
                    hdr,
                    &mut blocks,
                    &mut samples,
                    tile_num as u32,
                )
                .and_then(|s| s.exit_symbol());
                if let Err(Error::Invalid(why)) = result {
                    assert!(
                        !why.contains("outside the frame") && !why.contains("out of range"),
                        "{why}"
                    );
                }
            }
        }
    }
}

#[test]
fn streams_with_flipped_bits_decode_or_fail_without_panicking() {
    let mut rng = Rng(0xf11b_0000_0000_0004);
    for frame in frames(4, 30) {
        for _ in 0..20 {
            let mut stream = frame.stream.clone();
            for _ in 0..1 + rng.below(6) {
                let at = rng.below(stream.len() as u64) as usize;
                stream[at] ^= 1 << rng.below(8);
            }
            let mut parser = Parser::new(Limits::default());
            let mut rest = stream.as_slice();
            while let Some(Ok((_, used))) = (!rest.is_empty()).then(|| parser.read_obu(rest)) {
                rest = rest.get(used.max(1)..).unwrap_or_default();
            }
        }
    }
}

/// Writes `COREAV_AV1_RANDOM_COUNT` random frames (default 200) from
/// `COREAV_AV1_RANDOM_SEED` (default 1) into the directory
/// `COREAV_AV1_RANDOM_OUT`, each as a one-frame IVF file named
/// `filtered-random-<seed>-<n>.ivf`. With them it writes
/// `COREAV_AV1_INTRABC_COUNT` frames (default 60) that allow intra block
/// copy at tile and format edges ([`intrabc_cfg`]), named
/// `filters-off-intrabc-<seed>-<n>.ivf`. It fails unless reading the
/// random frames back predicts palettes and intra block copies, and
/// reading both sets back inverse transforms coefficients of every
/// transform type in intra block copy blocks, the only blocks of intra
/// frames with flipped and one-dimensional ADSTs.
#[test]
#[ignore = "writes streams for the oracle comparison when COREAV_AV1_RANDOM_OUT is set"]
#[expect(
    clippy::disallowed_methods,
    reason = "the decoder reads no environment; this test tool takes its output directory there"
)]
fn write_random_streams() {
    let dir = std::path::PathBuf::from(std::env::var_os("COREAV_AV1_RANDOM_OUT").unwrap());
    let var =
        |name: &str, default: u64| std::env::var(name).map_or(default, |v| v.parse().unwrap());
    let count = var("COREAV_AV1_RANDOM_COUNT", 200) as usize;
    let seed = var("COREAV_AV1_RANDOM_SEED", 1);
    let inter_count = var("COREAV_AV1_INTER_COUNT", 100) as usize;
    let (inter, inter_seen) = covering(
        seed,
        |s| inter_streams::streams(s, inter_count),
        |inter| {
            coverage::take();
            for stream in inter {
                assert!(inter_streams::read_back(stream) == stream.outputs);
            }
            coverage::take()
        },
        |seen| {
            seen.scaled_predictions > 0
                && seen.backward_projections > 0
                && seen.upscaled_inter_frames > 0
                && seen.grain_outputs > 0
                && seen
                    .inter_filters
                    .iter()
                    .flatten()
                    .filter(|&&n| n > 0)
                    .count()
                    == 10
                && seen.blends.iter().all(|&n| n > 0)
                && seen.inter_intra_modes.iter().all(|&n| n > 0)
                && seen.skip_mode_blocks > 0
                && seen.warps.iter().all(|&n| n > 0)
                && seen.unwarped_chroma > 0
                && seen.overlaps.iter().flatten().all(|&n| n > 0)
                && seen.masked_422_chroma > 0
                && seen.distance_ties > 0
        },
    );
    println!("{inter_seen:?}");
    for (n, stream) in inter.iter().enumerate() {
        std::fs::write(
            dir.join(format!(
                "{}-inter-random-{seed}-{n:04}.ivf",
                if stream.filtered {
                    "filtered"
                } else {
                    "filters-off"
                }
            )),
            inter_streams::ivf(stream),
        )
        .unwrap();
    }
    let intrabc_count = var("COREAV_AV1_INTRABC_COUNT", 60) as usize;
    let ((frames, edges), (seen, edge_seen)) = covering(
        seed,
        |s| (frames(s, count), intrabc_frames(s, intrabc_count)),
        |(frames, edges)| {
            coverage::take();
            for frame in frames {
                read(&frame.stream);
            }
            let seen = coverage::take();
            for frame in edges {
                read(&frame.stream);
            }
            (seen, coverage::take())
        },
        |(seen, edge_seen)| {
            seen.palettes > 0
                && seen.intrabc_blocks > 0
                && edge_seen.intrabc_blocks > 0
                && (0..16).all(|t| seen.inter_tx_types[t] + edge_seen.inter_tx_types[t] > 0)
        },
    );
    println!("{seen:?}");
    println!("{edge_seen:?}");
    for (n, frame) in edges.iter().enumerate() {
        std::fs::write(
            dir.join(format!("filters-off-intrabc-{seed}-{n:04}.ivf")),
            ivf(frame),
        )
        .unwrap();
    }
    for (n, frame) in frames.iter().enumerate() {
        std::fs::write(
            dir.join(format!("filtered-random-{seed}-{n:04}.ivf")),
            ivf(frame),
        )
        .unwrap();
    }
}

/// The first batch `make` draws from `seed`, then from seeds derived from
/// it, whose coverage (`cover`) `covered` accepts, with that coverage: a
/// seed whose batch misses a rarely drawn case still gives a batch that
/// covers it. Panics after sixteen batches.
fn covering<T, C: std::fmt::Debug>(
    seed: u64,
    make: impl Fn(u64) -> T,
    cover: impl Fn(&T) -> C,
    covered: impl Fn(&C) -> bool,
) -> (T, C) {
    for attempt in 0..16u64 {
        let batch = make(seed ^ (attempt << 40));
        let seen = cover(&batch);
        if covered(&seen) {
            return (batch, seen);
        }
        println!("batch {attempt} of seed {seed} misses a case: {seen:?}");
    }
    panic!("no batch of seed {seed} covers every case");
}
