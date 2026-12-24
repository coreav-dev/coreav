//! Random streams of a key frame followed by inter, intra-only and hidden
//! frames and frames shown again, written from random symbols the tile
//! decoder asks for against the reference frames the parser keeps:
//! single-reference prediction with every interpolation filter, from
//! references of the frame's size and of other sizes, with and without
//! the motion field of `use_ref_frame_mvs`, segment reference features,
//! primary reference frames and frame-end CDF updates. The in-loop filters
//! are off. Each stream must read back to the frames its encoding
//! reconstructed, and `write_random_streams` writes them for the oracle
//! comparison.

use super::random_streams::{
    Cfg, MIN_ORACLE_DOWNSCALED_WIDTH, color_config, delta, grain_fields, obu, rand_cfg, rand_grain,
    rows, with_trailing,
};
use super::{Rng, bits, coverage};
use crate::Limits;
use crate::cdf::Cdfs;
use crate::error::{Error, Result};
use crate::parser::{Obu, Parser};
use crate::symbol::Symbols;
use crate::symbol::tests::Encoder;
use crate::tables::SUPERRES_NUM;
use crate::tile::{TileFrame, decode_tile};
use coreav_kernels_av1::conformance_broken;

/// An encoder that chooses a random codable symbol, symbol 0 more often by
/// `zero_bias` in 8.
struct Chooser {
    encoder: Encoder,
    rng: Rng,
    adapting: bool,
    zero_bias: u64,
}

impl Symbols for &mut Chooser {
    fn read_symbol(&mut self, cdf: &mut [u16]) -> usize {
        let n = cdf.len() - 1;
        let codable: Vec<usize> = (0..n).filter(|&s| self.encoder.codable(cdf, s)).collect();
        let symbol = if codable[0] == 0 && self.rng.below(8) < self.zero_bias {
            0
        } else {
            codable[self.rng.below(codable.len() as u64) as usize]
        };
        self.encoder.symbol(cdf, symbol, self.adapting);
        symbol
    }

    fn exhausted(&self) -> bool {
        false
    }
}

/// What the stream writer knows of a reference frame slot.
#[derive(Clone, Copy, Debug, Default)]
struct Slot {
    hint: u32,
    width: u32,
    height: u32,
    showable: bool,
    key: bool,
}

const KEY_FRAME: u32 = 0;
const INTER_FRAME: u32 = 1;
const INTRA_ONLY_FRAME: u32 = 2;
const PRIMARY_REF_NONE: u32 = 7;

/// A random stream and the rows of each frame it outputs, as its encoding
/// reconstructed them.
pub(super) struct Stream {
    /// Whether its frames use the in-loop filters and superres.
    pub(super) filtered: bool,
    pub(super) units: Vec<Vec<u8>>,
    pub(super) width: u32,
    pub(super) height: u32,
    pub(super) outputs: Vec<Vec<String>>,
}

/// Writes a stream's frames, keeping the parser that decodes each frame as
/// its tiles are encoded.
struct Writer {
    rng: Rng,
    c: Cfg,
    parser: Parser,
    order_bits: u32,
    ref_mvs: bool,
    hint: u32,
    slots: [Slot; 8],
    zero_bias: u64,
    unit: Vec<u8>,
    outputs: Vec<Vec<String>>,
    m: Mode,
    hp_now: bool,
    seg_keep_now: bool,
    /// `error_resilient_mode` of the current frame.
    error_resilient_now: bool,
    /// `enable_warped_motion`.
    warped_motion: bool,
    /// The current frame's `coded_denom` when it is upscaled.
    superres: Option<u32>,
}

/// What a stream may use beyond the defaults, chosen per stream.
#[derive(Clone, Copy, Debug, Default)]
struct Mode {
    /// Screen content tools forced on, with `force_integer_mv` chosen per
    /// frame and palettes in inter frames.
    sct: bool,
    /// Global motion parameters of every type, read against those of the
    /// primary reference frame.
    gm: bool,
    /// `frame_refs_short_signaling`.
    short: bool,
    /// Frame and reference sizes up to the scaling limits, from 1/16 to 2
    /// times each other.
    wide: bool,
    /// `segmentation_update_data` 0, which loads the primary reference
    /// frame's segment features.
    seg_keep: bool,
    /// Order hints that move back and forth, so that references follow the
    /// frame and motion field estimation projects backward.
    future: bool,
    /// Random deblocking, CDEF, loop restoration and superres settings in
    /// every frame.
    filtered: bool,
    /// `film_grain_params_present`, with random film grain in every frame,
    /// loaded from a reference frame in some inter frames; only with
    /// `filtered`.
    grain: bool,
    /// `reference_select` in most inter frames, with `skip_mode_present`
    /// where skip mode is allowed, and some of `enable_interintra_compound`,
    /// `enable_masked_compound` and `enable_jnt_comp`.
    compound: bool,
    /// `is_motion_mode_switchable` in most inter frames, with
    /// `enable_warped_motion` and then `allow_warped_motion` in most of
    /// them, so that blocks use OBMC and local warp.
    motion: bool,
}

impl Mode {
    fn random(rng: &mut Rng) -> Mode {
        let mut m = Mode {
            sct: rng.chance(5),
            gm: rng.chance(2),
            short: rng.chance(4),
            wide: rng.chance(5),
            seg_keep: rng.chance(4),
            future: !rng.chance(4),
            filtered: rng.chance(2),
            grain: false,
            compound: !rng.chance(3),
            motion: !rng.chance(5),
        };
        m.grain = m.filtered && rng.chance(2);
        m
    }
}

const TRANSLATION: u32 = 1;
/// The index of `BWDREF_FRAME` in `ref_frame_idx`, the first of the
/// references a frame may have after it.
const BWDREF_INDEX: usize = 4;
const ROTZOOM: u32 = 2;

/// `SUPERRES_DENOM_MIN`.
const SUPERRES_DENOM_MIN: u32 = 9;

/// `FrameWidth` after `superres_params( )` (5.9.8) of a frame `up` samples
/// wide with `coded_denom` `d`.
fn downscaled(up: u32, d: u32) -> u32 {
    let denom = d + SUPERRES_DENOM_MIN;
    (up * SUPERRES_NUM as u32 + denom / 2) / denom
}

/// `get_relative_dist( a, b )` with `bits` order hint bits.
fn rel(bits: u32, a: u32, b: u32) -> i32 {
    let m = 1i32 << (bits - 1);
    let d = a as i32 - b as i32;
    (d & (m - 1)) - (d & m)
}

/// Whether a frame of `(w, h)` may predict from `s` (7.11.3.3).
fn fits(s: &Slot, (w, h): (u32, u32)) -> bool {
    2 * w >= s.width && 2 * h >= s.height && w <= 16 * s.width && h <= 16 * s.height
}

/// `tile_log2( blkSize, target )` (5.9.15).
fn tile_log2(blk: u32, target: u32) -> u32 {
    (0..).find(|&k| (blk << k) >= target).unwrap_or(0)
}

impl Writer {
    fn planes(&self) -> usize {
        if self.c.mono { 1 } else { 3 }
    }

    /// A size for a frame whose references all hold sizes from half the
    /// largest to the largest, which keeps every reference within the
    /// scaling limits of any such frame.
    fn random_size(&mut self) -> (u32, u32) {
        let w = self.c.w.div_ceil(2) + self.rng.below(u64::from(self.c.w / 2 + 1)) as u32;
        let h = self.c.h.div_ceil(2) + self.rng.below(u64::from(self.c.h / 2 + 1)) as u32;
        (w.min(self.c.w), h.min(self.c.h))
    }

    /// A size for a frame whose references are chosen among the slots
    /// within the scaling limits of it.
    fn wide_size(&mut self) -> (u32, u32) {
        let d = |full: u32, rng: &mut Rng| match rng.below(4) {
            0 => 1 + rng.below(u64::from((full / 16).max(1))) as u32,
            1 => full,
            2 => (full / 16).max(1),
            _ => 1 + rng.below(u64::from(full)) as u32,
        };
        let w = d(self.c.w, &mut self.rng);
        let h = d(self.c.h, &mut self.rng);
        (w, h)
    }

    /// `frame_size( )` and `render_size( )`, with `frame_size_override_flag`.
    fn frame_size(&mut self, f: &mut Vec<(u32, u32)>, overridden: bool, (w, h): (u32, u32)) {
        if overridden {
            f.extend([(w - 1, 16), (h - 1, 16)]);
        }
        let up = if overridden { w } else { self.c.w };
        self.superres(f, up);
        f.push((0, 1));
    }

    /// Random `film_grain_params( )` (5.9.30) of a frame of type
    /// `frame_type`, every frame being shown or showable. An inter frame
    /// whose references `refs` are known may load its parameters from one
    /// of them instead (`update_grain` 0).
    fn film_grain(&mut self, f: &mut Vec<(u32, u32)>, frame_type: u32, refs: Option<&[usize]>) {
        let g = rand_grain(&mut self.rng, self.c.mono, self.c.ss);
        let inter = frame_type == INTER_FRAME;
        if let Some(refs) = refs.filter(|_| inter && g.apply_grain && self.rng.chance(3)) {
            let idx = refs[self.rng.below(refs.len() as u64) as usize];
            f.extend([
                (1, 1),
                (u32::from(g.grain_seed), 16),
                (0, 1),
                (idx as u32, 3),
            ]);
            return;
        }
        grain_fields(f, &g, self.c.mono, self.c.ss, inter);
    }

    /// `superres_params( )` (5.9.8) of a frame `up` samples wide. A frame
    /// is upscaled only when every plane widens and its downscaled width is
    /// one the oracle outputs as the specification does, and never with
    /// screen content tools, whose intra frames read `allow_intrabc`.
    fn superres(&mut self, f: &mut Vec<(u32, u32)>, up: u32) {
        self.superres = None;
        if !self.m.filtered {
            return;
        }
        let d = self.rng.below(8) as u32;
        let down = downscaled(up, d);
        let sub = u32::from(self.c.ss.0 && !self.c.mono);
        let widens = up > down && ((up + sub) >> sub) > ((down + sub) >> sub);
        if !self.m.sct && widens && down >= MIN_ORACLE_DOWNSCALED_WIDTH && self.rng.chance(3) {
            f.extend([(1, 1), (d, 3)]);
            self.superres = Some(d);
        } else {
            f.push((0, 1));
        }
    }

    /// `tile_info( )` (5.9.15) with uniform spacing for a frame of
    /// `width` by `height`.
    fn tile_info(&mut self, f: &mut Vec<(u32, u32)>, (width, height): (u32, u32)) {
        let mi = |v: u32| 2 * v.div_ceil(8);
        let sh = if self.c.sb128 { 5 } else { 4 };
        let sb_cols = (mi(width) + (1 << sh) - 1) >> sh;
        let sb_rows = (mi(height) + (1 << sh) - 1) >> sh;
        let max_cols = tile_log2(1, sb_cols.min(64));
        let max_rows = tile_log2(1, sb_rows.min(64));
        let tc = (self.rng.below(3) as u32).min(max_cols);
        let tr = (self.rng.below(3) as u32).min(max_rows);
        f.push((1, 1));
        f.extend(std::iter::repeat_n((1, 1), tc as usize));
        if tc < max_cols {
            f.push((0, 1));
        }
        f.extend(std::iter::repeat_n((1, 1), tr as usize));
        if tr < max_rows {
            f.push((0, 1));
        }
        if tc + tr > 0 {
            let cols = sb_cols.div_ceil((sb_cols + (1 << tc) - 1) >> tc);
            let rows = sb_rows.div_ceil((sb_rows + (1 << tr) - 1) >> tr);
            let id = self.rng.below(u64::from(cols * rows)) as u32;
            f.extend([(id, tc + tr), (3, 2)]);
        }
    }

    /// Whether skip mode is allowed (5.9.22) in a frame of order hint
    /// `hint` that predicts from the slots `refs`.
    fn skip_mode_allowed(&self, refs: &[usize], hint: u32) -> bool {
        let rel = |a: u32, b: u32| rel(self.order_bits, a, b);
        let hints = refs.iter().map(|&r| self.slots[r].hint);
        let forward = hints
            .clone()
            .filter(|&h| rel(h, hint) < 0)
            .reduce(|a, h| if rel(h, a) > 0 { h } else { a });
        let backward = hints.clone().any(|h| rel(h, hint) > 0);
        match forward {
            None => false,
            Some(_) if backward => true,
            Some(f) => hints.into_iter().any(|h| rel(h, f) < 0),
        }
    }

    /// From `quantization_params( )` to `global_motion_params( )`, with
    /// random in-loop filters in a filtered stream and none otherwise,
    /// `reference_select` and `skip_mode_present` in most inter frames of
    /// a stream with compound prediction when it knows `refs`, the slots
    /// the frame of order hint `hint` predicts from, and `allow_warped_motion`
    /// in most frames that may set it.
    #[allow(clippy::too_many_arguments)]
    fn frame_tail(
        &mut self,
        f: &mut Vec<(u32, u32)>,
        intra: bool,
        primary: u32,
        size: (u32, u32),
        refs: Option<&[usize]>,
        hint: u32,
    ) {
        let upscaled = self.superres.is_some();
        let size = match self.superres {
            Some(d) => (downscaled(size.0, d), size.1),
            None => size,
        };
        self.tile_info(f, size);
        let seg_keep = primary != PRIMARY_REF_NONE && self.m.seg_keep && self.rng.chance(2);
        self.seg_keep_now = seg_keep;
        let base_q = match self.rng.below(8) {
            0 => 0,
            1 => 255,
            _ => 1 + self.rng.below(120) as u32,
        };
        f.push((base_q, 8));
        let mut dq = if self.rng.chance(2) {
            [0; 5]
        } else {
            self.c.dq
        };
        if seg_keep && dq[0] == 0 {
            dq[0] = 1;
        }
        delta(f, dq[0]);
        if self.planes() > 1 {
            let diff = self.c.sep_uv && (dq[3] != dq[1] || dq[4] != dq[2]);
            if self.c.sep_uv {
                f.push((u32::from(diff), 1));
            }
            delta(f, dq[1]);
            delta(f, dq[2]);
            if diff {
                delta(f, dq[3]);
                delta(f, dq[4]);
            } else {
                dq[3] = dq[1];
                dq[4] = dq[2];
            }
        } else {
            dq[1..].iter_mut().for_each(|d| *d = 0);
        }
        if self.rng.chance(3) {
            let mut q = || self.rng.below(16) as u32;
            let (y, u, v) = (q(), q(), q());
            f.extend([(1, 1), (y, 4), (u, 4)]);
            if self.c.sep_uv && !self.c.mono {
                f.push((v, 4));
            }
        } else {
            f.push((0, 1));
        }
        let mut alt_q = [None; 8];
        let segmentation = self.rng.chance(3);
        f.push((u32::from(segmentation), 1));
        if segmentation {
            if primary != PRIMARY_REF_NONE {
                let update_map = !self.rng.chance(3);
                f.push((u32::from(update_map), 1));
                if update_map {
                    f.push((u32::from(self.rng.chance(2)), 1));
                }
                f.push((u32::from(!seg_keep), 1));
            }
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
            for q in alt_q.iter_mut().filter(|_| !seg_keep) {
                for (j, &(width, signed)) in FEATURE_BITS.iter().enumerate() {
                    let enabled = self.rng.chance(if j < 5 { 4 } else { 8 });
                    f.push((u32::from(enabled), 1));
                    if !enabled {
                        continue;
                    }
                    if signed {
                        let limit = (1i32 << width) - 1;
                        let value = self.rng.below(2 * limit as u64 + 1) as i32 - limit;
                        if j == 0 {
                            *q = Some(value);
                        }
                        f.push(((value as u32) & ((1 << (width + 1)) - 1), width + 1));
                    } else if width > 0 {
                        f.push((self.rng.below(1 << width) as u32, width));
                    }
                }
            }
        }
        let segments = if segmentation { 8 } else { 1 };
        let coded_lossless = dq.iter().all(|&d| d == 0)
            && alt_q.iter().take(segments).all(|q| {
                let q = q.map_or(base_q as i32, |d| (base_q as i32 + d).clamp(0, 255));
                q == 0
            });
        if base_q > 0 {
            let delta_q = self.rng.chance(3);
            f.push((u32::from(delta_q), 1));
            if delta_q {
                f.push((self.rng.below(4) as u32, 2));
                let delta_lf = self.rng.chance(2);
                f.push((u32::from(delta_lf), 1));
                if delta_lf {
                    f.extend([
                        (self.rng.below(4) as u32, 2),
                        (u32::from(self.rng.chance(2)), 1),
                    ]);
                }
            }
        }
        if !coded_lossless && !self.m.filtered {
            f.extend([(0, 6), (0, 6), (0, 3), (0, 1)]);
        }
        if !coded_lossless && self.m.filtered {
            let np = self.planes();
            let mut lvl = || {
                if self.rng.chance(4) {
                    0
                } else {
                    self.rng.below(64) as u32
                }
            };
            let (l0, l1) = (lvl(), lvl());
            f.extend([(l0, 6), (l1, 6)]);
            if np > 1 && (l0 > 0 || l1 > 0) {
                let (l2, l3) = (lvl(), lvl());
                f.extend([(l2, 6), (l3, 6)]);
            }
            f.push((self.rng.below(8) as u32, 3));
            let enabled = !self.rng.chance(3);
            f.push((u32::from(enabled), 1));
            if enabled {
                let update = self.rng.chance(2);
                f.push((u32::from(update), 1));
                if update {
                    for _ in 0..10 {
                        let u = self.rng.chance(3);
                        f.push((u32::from(u), 1));
                        if u {
                            f.push((self.rng.below(128) as u32, 7));
                        }
                    }
                }
            }
            let planes = self.planes();
            f.extend([(self.rng.below(4) as u32, 2)]);
            let bits = self.rng.below(4) as u32;
            f.push((bits, 2));
            for _ in 0..1 << bits {
                f.extend([
                    (self.rng.below(16) as u32, 4),
                    (self.rng.below(4) as u32, 2),
                ]);
                if planes > 1 {
                    f.extend([
                        (self.rng.below(16) as u32, 4),
                        (self.rng.below(4) as u32, 2),
                    ]);
                }
            }
        }
        if self.m.filtered && !(coded_lossless && !upscaled) {
            let planes = self.planes();
            let types: Vec<u32> = (0..planes).map(|_| self.rng.below(4) as u32).collect();
            f.extend(types.iter().map(|&t| (t, 2)));
            if types.iter().any(|&t| t != 0) {
                let shift = self.rng.below(2) as u32;
                f.push((shift, 1));
                if !self.c.sb128 && shift == 1 {
                    f.push((self.rng.below(2) as u32, 1));
                }
                if planes > 1 && self.c.ss.0 && self.c.ss.1 && types[1..].iter().any(|&t| t != 0) {
                    f.push((self.rng.below(2) as u32, 1));
                }
            }
        }
        if !coded_lossless {
            f.push((u32::from(!self.rng.chance(3)), 1));
        }
        if !intra {
            let select = self.m.compound && refs.is_some() && !self.rng.chance(5);
            f.push((u32::from(select), 1));
            if select && refs.is_some_and(|refs| self.skip_mode_allowed(refs, hint)) {
                f.push((u32::from(!self.rng.chance(3)), 1));
            }
        }
        if !intra && !self.error_resilient_now && self.warped_motion {
            f.push((u32::from(!self.rng.chance(8)), 1));
        }
        f.push((u32::from(self.rng.chance(4)), 1));
        if !intra {
            if self.m.gm {
                self.gm_params(f);
            } else {
                f.extend(std::iter::repeat_n((0, 1), 7));
            }
        }
    }

    /// A random `decode_subexp( numSyms )`, or with `extreme` one of the
    /// two ends of its last range.
    fn subexp(&mut self, f: &mut Vec<(u32, u32)>, num_syms: u32, extreme: bool) {
        let (mut i, mut mk, k) = (0u32, 0u32, 3u32);
        loop {
            let b2 = if i > 0 { k + i - 1 } else { k };
            let a = 1u32 << b2;
            if num_syms <= mk + 3 * a {
                let n = num_syms - mk;
                let w = 32 - n.leading_zeros();
                let m = (1u32 << w) - n;
                let v = match (extreme, self.rng.chance(2)) {
                    (false, _) => self.rng.below(1 << (w - 1)) as u32,
                    (true, low) => {
                        if low {
                            0
                        } else {
                            (1 << (w - 1)) - 1
                        }
                    }
                };
                f.push((v, w - 1));
                if v >= m {
                    f.push((u32::from(extreme) | self.rng.below(2) as u32, 1));
                }
                return;
            }
            let more = extreme || self.rng.chance(3);
            f.push((u32::from(more), 1));
            if more {
                i += 1;
                mk += a;
            } else {
                f.push((self.rng.below(u64::from(a)) as u32, b2));
                return;
            }
        }
    }

    /// Random `global_motion_params( )`, translation a quarter of the time,
    /// a quarter of the parameters coded at an end of the last bucket of
    /// their subexponential code.
    fn gm_params(&mut self, f: &mut Vec<(u32, u32)>) {
        let hp = self.hp_now;
        for _ in 0..7 {
            let is_global = !self.rng.chance(3);
            f.push((u32::from(is_global), 1));
            if !is_global {
                continue;
            }
            let t = if self.rng.chance(4) {
                TRANSLATION
            } else {
                ROTZOOM + self.rng.below(2) as u32
            };
            let rot = t == ROTZOOM;
            f.push((u32::from(rot), 1));
            if !rot {
                f.push((u32::from(t == TRANSLATION), 1));
            }
            let params: &[usize] = match t {
                1 => &[0, 1],
                2 => &[2, 3, 0, 1],
                _ => &[2, 3, 4, 5, 0, 1],
            };
            for &idx in params {
                let abs_bits = if idx < 2 && t == TRANSLATION {
                    9 - u32::from(!hp)
                } else {
                    12
                };
                let extreme = self.rng.chance(4);
                self.subexp(f, 2 * (1 << abs_bits) + 1, extreme);
            }
        }
    }

    /// Encodes the tiles of the frame whose header the parser read last,
    /// each again from other symbols while a motion vector it chooses is
    /// not valid (6.10.25). `None` when a tile chooses a `segment_id` above
    /// `LastActiveSegId` or a coefficient's Golomb code longer than 20 bits,
    /// or a transform breaks a range requirement of section 7.13.2. Panics
    /// on any other error of a tile, and when the frame fails after all its
    /// tiles were encoded.
    fn encode_tiles(&mut self) -> Option<Vec<Vec<u8>>> {
        let mut tiles = Vec::new();
        let mut tile_failed = false;
        let rng = &mut self.rng;
        let zero_bias = self.zero_bias;
        conformance_broken();
        let mut tile_fn = |seq: &crate::sequence::SequenceHeader,
                           hdr: &crate::frame::FrameHeader,
                           frame: TileFrame<'_>,
                           tile_num: u32|
         -> Result<Box<Cdfs>> {
            let TileFrame {
                blocks,
                samples,
                cdfs,
                refs,
            } = frame;
            let (kept_blocks, kept_samples) = (blocks.clone(), samples.clone());
            for _ in 0..100 {
                let mut chooser = Chooser {
                    encoder: Encoder::new(),
                    rng: Rng(rng.next() | 1),
                    adapting: !hdr.disable_cdf_update,
                    zero_bias,
                };
                let frame = TileFrame {
                    blocks: &mut *blocks,
                    samples: &mut *samples,
                    cdfs,
                    refs,
                };
                match decode_tile(&mut chooser, seq, hdr, frame, tile_num) {
                    Ok((_, cdfs)) => {
                        tiles.push(chooser.encoder.finish(0));
                        return Ok(cdfs);
                    }
                    Err(Error::Invalid(why))
                        if why.contains("6.10.25")
                            || why == "a partition gives chroma blocks of an invalid size" =>
                    {
                        *blocks = kept_blocks.clone();
                        *samples = kept_samples.clone();
                    }
                    Err(e) => {
                        assert!(
                            matches!(e, Error::Invalid(why) if why == "segment_id is above LastActiveSegId"
                                || why.starts_with("a coefficient's golomb_length_bit is 0")),
                            "a tile of a random stream failed: {e:?}"
                        );
                        tile_failed = true;
                        return Err(e);
                    }
                }
            }
            tile_failed = true;
            Err(Error::Invalid("no valid motion vectors in 100 tries"))
        };
        match self.parser.encode_frame(&mut tile_fn) {
            Ok(_) => {}
            Err(_) if tile_failed => return None,
            Err(e) => panic!("the frame failed after its tiles: {e:?}"),
        }
        (!conformance_broken()).then_some(tiles)
    }

    /// Writes one frame: a key frame, an inter or intra-only frame, shown
    /// or not, or a frame header that shows a frame again. `None` when the
    /// frame cannot be written.
    fn frame(&mut self, frame_type: u32, show_frame: bool) -> Option<()> {
        let mut f = vec![(0, 1), (frame_type, 2), (u32::from(show_frame), 1)];
        if !show_frame {
            f.push((1, 1));
        }
        let shown_key = frame_type == KEY_FRAME && show_frame;
        let intra = frame_type != INTER_FRAME;
        let error_resilient = shown_key || self.rng.chance(6);
        self.error_resilient_now = error_resilient;
        if !shown_key {
            f.push((u32::from(error_resilient), 1));
        }
        let disable_cdf_update = self.rng.chance(5);
        f.push((u32::from(disable_cdf_update), 1));
        let mut fim = intra;
        if self.m.sct {
            let v = self.rng.chance(2);
            f.push((u32::from(v), 1));
            fim |= v;
        }
        let overridden = if self.m.motion {
            self.rng.chance(3)
        } else {
            !self.rng.chance(4)
        };
        f.push((u32::from(overridden), 1));
        let mask = (1 << self.order_bits) - 1;
        let mut frame_hint = if self.m.future && !show_frame && frame_type == INTER_FRAME {
            (self.hint + 2 + self.rng.below(3) as u32) & mask
        } else if self.m.future && frame_type != KEY_FRAME {
            (self.hint + 64 + self.rng.below(7) as u32 - 3) & mask
        } else {
            self.hint & mask
        };
        if self.m.compound && frame_type == INTER_FRAME && self.rng.chance(2) {
            let bits = self.order_bits;
            let tied: Vec<u32> = self
                .slots
                .iter()
                .flat_map(|a| self.slots.iter().map(move |b| (a.hint, b.hint)))
                .filter_map(|(a, b)| {
                    let near = match rel(bits, b, a) {
                        1 | 3 | 5 => 2,
                        2 => 4,
                        _ => return None,
                    };
                    Some((b + near) & mask)
                })
                .collect();
            if !tied.is_empty() {
                frame_hint = tied[self.rng.below(tied.len() as u64) as usize];
            }
        }
        f.push((frame_hint, self.order_bits));
        let primary = if intra || error_resilient || self.rng.chance(4) {
            PRIMARY_REF_NONE
        } else {
            self.rng.below(7) as u32
        };
        if !(intra || error_resilient) {
            f.push((primary, 3));
        }
        let refresh = if shown_key {
            0xff
        } else if frame_type == INTRA_ONLY_FRAME {
            self.rng.below(0xff) as u32
        } else {
            self.rng.below(0x100) as u32
        };
        if !shown_key {
            f.push((refresh, 8));
        }
        if (!intra || refresh != 0xff) && error_resilient {
            for slot in &self.slots {
                f.push((slot.hint & mask, self.order_bits));
            }
        }
        let size;
        let mut frame_refs = None;
        if intra {
            size = if overridden {
                if self.m.wide {
                    self.wide_size()
                } else {
                    self.random_size()
                }
            } else {
                (self.c.w, self.c.h)
            };
            self.frame_size(&mut f, overridden, size);
            if self.m.sct {
                f.push((0, 1));
            }
        } else if self.m.wide {
            let mut sz = if !overridden {
                (self.c.w, self.c.h)
            } else if self.rng.chance(3) {
                let s = self.slots[self.rng.below(8) as usize];
                (s.width, s.height)
            } else {
                self.wide_size()
            };
            let mut valid: Vec<usize> = (0..8).filter(|&i| fits(&self.slots[i], sz)).collect();
            if valid.is_empty() {
                if !overridden {
                    return None;
                }
                let s = self.slots[self.rng.below(8) as usize];
                sz = (s.width, s.height);
                valid = (0..8).filter(|&i| fits(&self.slots[i], sz)).collect();
            }
            size = sz;
            f.push((0, 1));
            let refs: Vec<usize> = (0..7)
                .map(|_| valid[self.rng.below(valid.len() as u64) as usize])
                .collect();
            frame_refs = Some(refs.clone());
            for &r in &refs {
                f.push((r as u32, 3));
            }
            if overridden && !error_resilient {
                let found = (0..7)
                    .find(|&i| {
                        let s = self.slots[refs[i]];
                        (s.width, s.height) == size
                    })
                    .filter(|_| self.rng.chance(2));
                for i in 0..7 {
                    f.push((u32::from(found == Some(i)), 1));
                    if found == Some(i) {
                        break;
                    }
                }
                if found.is_none() {
                    self.frame_size(&mut f, true, size);
                } else {
                    self.superres(&mut f, size.0);
                }
            } else {
                self.frame_size(&mut f, overridden, size);
            }
            self.hp_now = !fim && self.rng.chance(2);
            if !fim {
                f.push((u32::from(self.hp_now), 1));
            }
            let switchable = self.rng.chance(2);
            f.push((u32::from(switchable), 1));
            if !switchable {
                f.push((self.rng.below(4) as u32, 2));
            }
            f.push((u32::from(self.m.motion && !self.rng.chance(8)), 1));
            if !error_resilient && self.ref_mvs {
                f.push((u32::from(!self.rng.chance(3)), 1));
            }
        } else {
            let cur = frame_hint;
            let past: Vec<usize> = (0..8)
                .filter(|&i| rel(self.order_bits, self.slots[i].hint, cur) < 0)
                .collect();
            let short = self.m.short && !past.is_empty() && self.rng.chance(2);
            let mut refs: Vec<usize> = (0..7).map(|_| self.rng.below(8) as usize).collect();
            let ahead: Vec<usize> = (0..8)
                .filter(|&i| rel(self.order_bits, self.slots[i].hint, cur) > 0)
                .collect();
            if self.m.future && !ahead.is_empty() {
                for r in refs.iter_mut().skip(BWDREF_INDEX) {
                    if !self.rng.chance(4) {
                        *r = ahead[self.rng.below(ahead.len() as u64) as usize];
                    }
                }
            }
            if self.m.compound && !self.rng.chance(3) {
                let dist = |i: usize| {
                    rel(self.order_bits, self.slots[i].hint, cur)
                        .unsigned_abs()
                        .min(31)
                };
                let ties: Vec<(usize, usize)> = (0..8)
                    .flat_map(|far| (0..8).map(move |near| (far, near)))
                    .filter(|&(far, near)| {
                        let (d0, d1) = (dist(near), dist(far));
                        d0 != 0 && d0 <= d1 && [3, 5, 7].iter().any(|c| d0 * c == d1 * 2)
                    })
                    .collect();
                if !ties.is_empty() {
                    let (far, near) = ties[self.rng.below(ties.len() as u64) as usize];
                    refs[..4].copy_from_slice(&[far, near, near, far]);
                    if self.rng.chance(2) {
                        refs[BWDREF_INDEX..].fill(near);
                    }
                }
            }
            if short {
                f.push((1, 1));
                for _ in 0..2 {
                    f.push((past[self.rng.below(past.len() as u64) as usize] as u32, 3));
                }
            } else {
                f.push((0, 1));
                for &r in &refs {
                    f.push((r as u32, 3));
                }
                frame_refs = Some(refs.clone());
            }
            if overridden && !error_resilient && !short {
                let found = self.rng.chance(2).then(|| self.rng.below(7) as usize);
                for i in 0..7 {
                    f.push((u32::from(found == Some(i)), 1));
                    if found == Some(i) {
                        break;
                    }
                }
                size = match found {
                    Some(i) => {
                        let s = self.slots[refs[i]];
                        self.superres(&mut f, s.width);
                        (s.width, s.height)
                    }
                    None => {
                        let size = if self.rng.chance(3) {
                            self.random_size()
                        } else {
                            let s = self.slots[refs[if self.m.future { BWDREF_INDEX } else { 0 }]];
                            (s.width, s.height)
                        };
                        self.frame_size(&mut f, true, size);
                        size
                    }
                };
            } else {
                size = if overridden {
                    self.random_size()
                } else {
                    (self.c.w, self.c.h)
                };
                if overridden && !error_resilient {
                    f.extend(std::iter::repeat_n((0, 1), 7));
                    self.frame_size(&mut f, true, size);
                } else {
                    self.frame_size(&mut f, overridden, size);
                }
            }
            self.hp_now = !fim && self.rng.chance(2);
            if !fim {
                f.push((u32::from(self.hp_now), 1));
            }
            let switchable = self.rng.chance(2);
            f.push((u32::from(switchable), 1));
            if !switchable {
                f.push((self.rng.below(4) as u32, 2));
            }
            f.push((u32::from(self.m.motion && !self.rng.chance(8)), 1));
            if !error_resilient && self.ref_mvs {
                f.push((u32::from(!self.rng.chance(3)), 1));
            }
        }
        if !disable_cdf_update {
            f.push((u32::from(self.rng.chance(3)), 1));
        }
        self.frame_tail(
            &mut f,
            intra,
            primary,
            size,
            frame_refs.as_deref(),
            frame_hint,
        );
        if self.m.grain {
            self.film_grain(&mut f, frame_type, frame_refs.as_deref());
        }
        let mut header = Vec::new();
        obu(3, &with_trailing(&f), &mut header);
        let (obu_read, _) = match self.parser.read_obu(&header) {
            Err(Error::Invalid("a reference frame of an unscalable size")) => return None,
            read => read.unwrap(),
        };
        assert!(matches!(obu_read, Obu::FrameHeader { .. }));
        let tiles = self.encode_tiles()?;
        if show_frame {
            self.outputs.push(rows(
                self.parser.picture().expect("a shown frame has samples"),
            ));
        }
        let hdr = self.parser.frame_header()?;
        let tile_size_bytes = hdr.tile_info.tile_size_bytes as usize;
        let mut payload = bits(&f);
        if tiles.len() > 1 {
            payload.push(0);
        }
        for (i, t) in tiles.iter().enumerate() {
            if i + 1 < tiles.len() {
                let s = t.len() - 1;
                if s >> (8 * tile_size_bytes) != 0 {
                    return None;
                }
                payload.extend((0..tile_size_bytes).map(|k| (s >> (8 * k)) as u8));
            }
            payload.extend_from_slice(t);
        }
        obu(6, &payload, &mut self.unit);
        for (i, slot) in self.slots.iter_mut().enumerate() {
            if (refresh >> i) & 1 == 1 {
                *slot = Slot {
                    hint: frame_hint,
                    width: size.0,
                    height: size.1,
                    showable: !shown_key,
                    key: frame_type == KEY_FRAME,
                };
            }
        }
        self.hint += 1;
        Some(())
    }

    /// A frame header that shows the frame in a showable slot again.
    fn show_existing(&mut self) -> Option<()> {
        let showable: Vec<usize> = (0..8).filter(|&i| self.slots[i].showable).collect();
        let idx = *showable.get(self.rng.below(showable.len().max(1) as u64) as usize)?;
        let mut header = Vec::new();
        obu(3, &with_trailing(&[(1, 1), (idx as u32, 3)]), &mut header);
        let (obu_read, _) = self.parser.read_obu(&header).unwrap();
        let Obu::FrameHeader { shown: Some(_) } = obu_read else {
            panic!("{obu_read:?}");
        };
        self.outputs.push(rows(
            self.parser.picture().expect("a shown frame has samples"),
        ));
        self.unit.extend(header);
        let slot = self.slots[idx];
        if slot.key {
            self.slots = [Slot {
                showable: false,
                ..slot
            }; 8];
        } else {
            self.slots[idx].showable = false;
        }
        Some(())
    }

    fn end_unit(&mut self, units: &mut Vec<Vec<u8>>) {
        units.push(std::mem::take(&mut self.unit));
        obu(2, &[], &mut self.unit);
    }
}

/// A random stream of `units` temporal units from `rng`, or `None` when a
/// frame of it cannot be written.
pub(super) fn build_stream(rng: &mut Rng, units: usize) -> Option<Stream> {
    let m = Mode::random(rng);
    let mut c = rand_cfg(rng);
    if m.compound && rng.chance(3) {
        while c.mono || c.ss != (true, false) {
            c = rand_cfg(rng);
        }
    }
    let big = rng.chance(6) || m.wide || m.motion && rng.chance(3);
    c.w = 1 + rng.below(if big { 300 } else { 100 }) as u32;
    c.h = 1 + rng.below(if big { 200 } else { 100 }) as u32;
    if m.wide {
        c.w += 16;
        c.h += 16;
    }
    let order_bits = 2 + rng.below(7) as u32;
    let dual_filter = rng.chance(3) || !rng.chance(3);
    let ref_mvs = !rng.chance(4);
    let [interintra, masked, jnt] = std::array::from_fn(|_| m.compound && !rng.chance(4));
    let warped_motion = m.motion && !rng.chance(8);
    let mut sf = vec![
        (c.profile, 3),
        (0, 1),
        (0, 1),
        (0, 1),
        (0, 1),
        (0, 5),
        (0, 12),
        (0, 5),
        (15, 4),
        (15, 4),
        (c.w - 1, 16),
        (c.h - 1, 16),
        (0, 1),
        (u32::from(c.sb128), 1),
        (u32::from(c.filter_intra), 1),
        (u32::from(c.edge), 1),
        (u32::from(interintra), 1),
        (u32::from(masked), 1),
        (u32::from(warped_motion), 1),
        (u32::from(dual_filter), 1),
        (1, 1),
        (u32::from(jnt), 1),
        (u32::from(ref_mvs), 1),
    ];
    if m.sct {
        sf.extend([(0, 1), (1, 1), (1, 1)]);
    } else {
        sf.extend([(0, 1), (0, 1)]);
    }
    let filters = u32::from(m.filtered);
    sf.extend([
        (order_bits - 1, 3),
        (filters, 1),
        (filters, 1),
        (filters, 1),
    ]);
    color_config(&c, &mut sf);
    sf.push((u32::from(m.grain), 1));
    let mut w = Writer {
        rng: Rng(rng.next() | 1),
        zero_bias: rng.below(8),
        c,
        parser: Parser::new(Limits::default()),
        order_bits,
        ref_mvs,
        hint: 0,
        slots: [Slot::default(); 8],
        unit: Vec::new(),
        outputs: Vec::new(),
        m,
        hp_now: false,
        seg_keep_now: false,
        error_resilient_now: false,
        warped_motion,
        superres: None,
    };
    obu(2, &[], &mut w.unit);
    obu(1, &with_trailing(&sf), &mut w.unit);
    let mut read = w.unit.as_slice();
    while !read.is_empty() {
        let (_, used) = w.parser.read_obu(read).ok()?;
        read = &read[used..];
    }
    let mut out = Vec::new();
    w.frame(KEY_FRAME, true)?;
    w.end_unit(&mut out);
    while out.len() < units {
        match w.rng.below(12) {
            0 if w.slots.iter().any(|s| s.showable) => w.show_existing()?,
            1 => {
                w.frame(INTER_FRAME, false)?;
                w.frame(INTER_FRAME, true)?;
            }
            2 => {
                let shown = w.rng.chance(2);
                w.frame(INTRA_ONLY_FRAME, shown)?;
            }
            3 => w.frame(KEY_FRAME, false)?,
            _ => w.frame(INTER_FRAME, true)?,
        }
        if w.outputs.len() > out.len() {
            w.end_unit(&mut out);
        }
    }
    Some(Stream {
        filtered: w.m.filtered,
        units: out,
        width: w.c.w,
        height: w.c.h,
        outputs: w.outputs,
    })
}

/// `count` random streams from `seed`.
pub(super) fn streams(seed: u64, count: usize) -> Vec<Stream> {
    let mut rng = Rng(0x1e7e_0000_0000_0001 ^ seed.wrapping_mul(0x9e37_79b9));
    let mut made = Vec::new();
    let mut tries = 0;
    while made.len() < count {
        tries += 1;
        assert!(
            tries < count * 20,
            "{} of {count} streams in {tries} tries",
            made.len()
        );
        let units = 3 + rng.below(6) as usize;
        made.extend(build_stream(&mut rng, units));
    }
    made
}

/// The rows of each frame `stream` outputs, read back by a new parser,
/// which must give out every frame it shows.
pub(super) fn read_back(stream: &Stream) -> Vec<Vec<String>> {
    let mut parser = Parser::new(Limits::default());
    let mut outputs = Vec::new();
    for unit in &stream.units {
        let mut rest = unit.as_slice();
        while !rest.is_empty() {
            let (obu, used) = parser.read_obu(rest).unwrap();
            if let Obu::FrameHeader { shown: Some(_) } | Obu::TileGroup { shown: Some(_), .. } = obu
            {
                outputs.push(rows(parser.picture().unwrap()));
            }
            rest = &rest[used..];
        }
    }
    outputs
}

/// `stream` as an IVF file, one temporal unit per frame.
pub(super) fn ivf(stream: &Stream) -> Vec<u8> {
    let mut ivf = Vec::new();
    ivf.extend(b"DKIF");
    ivf.extend(0u16.to_le_bytes());
    ivf.extend(32u16.to_le_bytes());
    ivf.extend(b"AV01");
    ivf.extend((stream.width as u16).to_le_bytes());
    ivf.extend((stream.height as u16).to_le_bytes());
    ivf.extend(30u32.to_le_bytes());
    ivf.extend(1u32.to_le_bytes());
    ivf.extend((stream.units.len() as u32).to_le_bytes());
    ivf.extend(0u32.to_le_bytes());
    for (pts, unit) in stream.units.iter().enumerate() {
        ivf.extend((unit.len() as u32).to_le_bytes());
        ivf.extend((pts as u64).to_le_bytes());
        ivf.extend(unit);
    }
    ivf
}

#[test]
fn random_inter_streams_read_back_to_the_frames_their_encoding_reconstructed() {
    let streams = streams(1, 40);
    coverage::take();
    for (i, stream) in streams.iter().enumerate() {
        assert!(read_back(stream) == stream.outputs, "stream {i}");
    }
    let seen = coverage::take();
    assert!(
        seen.scaled_predictions > 0 && seen.backward_projections > 0,
        "{seen:?}"
    );
}

/// The frames of `stream`, up to `until`, a parser whose memory budget is
/// `budget` reads before its first error, and that error.
fn frames_within(stream: &Stream, budget: u64, until: usize) -> (usize, Option<Error>) {
    let mut parser = Parser::new(Limits {
        max_memory_bytes: budget,
        ..Limits::default()
    });
    let mut frames = 0;
    for unit in &stream.units {
        let mut rest = unit.as_slice();
        while !rest.is_empty() && frames < until {
            match parser.read_obu(rest) {
                Ok((obu, used)) => {
                    if let Obu::FrameHeader { shown: Some(_) }
                    | Obu::TileGroup {
                        frame_complete: true,
                        ..
                    } = obu
                    {
                        frames += 1;
                    }
                    rest = &rest[used..];
                }
                Err(e) => return (frames, Some(e)),
            }
        }
    }
    (frames, None)
}

/// The smallest budget up to 4 GiB with which `stream` reads `frames`
/// frames.
fn budget_for(stream: &Stream, frames: usize) -> u64 {
    let (mut low, mut high) = (0u64, 1 << 32);
    while low < high {
        let mid = low + (high - low) / 2;
        if frames_within(stream, mid, frames).0 >= frames {
            high = mid;
        } else {
            low = mid + 1;
        }
    }
    low
}

/// The largest charge of a frame header of `stream` that decodes a frame:
/// the bytes the reference slots hold when it is read, with those of the
/// frame it starts.
fn largest_charge(stream: &Stream) -> u64 {
    let mut parser = Parser::new(Limits::default());
    let mut largest = 0;
    for unit in &stream.units {
        let mut rest = unit.as_slice();
        while let Some(&first) = rest.first() {
            let retained = parser.retained_bytes();
            let (_, used) = parser.read_obu(rest).unwrap();
            let obu_type = (first >> 3) & 15;
            if let (3 | 6, Some(seq), Some(hdr)) =
                (obu_type, parser.sequence_header(), parser.frame_header())
            {
                if !hdr.show_existing_frame {
                    largest = largest.max(retained + crate::parser::frame_bytes(seq, hdr));
                }
            }
            rest = &rest[used..];
        }
    }
    largest
}

#[test]
fn the_memory_budget_counts_the_frames_the_reference_slots_keep() {
    let memory = Some(Error::Limit(crate::error::LimitKind::Memory));
    for stream in streams(3, 3) {
        let (all, error) = frames_within(&stream, Limits::default().max_memory_bytes, usize::MAX);
        assert_eq!(error, None);
        assert_eq!(frames_within(&stream, 0, all), (0, memory));
        let whole = budget_for(&stream, all);
        assert!(whole >= largest_charge(&stream), "{whole}");
        assert_eq!(frames_within(&stream, whole - 1, all).1, memory);
    }
}

#[test]
fn the_held_bytes_count_the_picture_no_slot_holds() {
    let mut grained = 0;
    for stream in streams(1, 40) {
        let mut parser = Parser::new(Limits::default());
        for unit in &stream.units {
            let mut rest = unit.as_slice();
            while !rest.is_empty() {
                let (_, used) = parser.read_obu(rest).unwrap();
                rest = &rest[used..];
                let (held, retained) = (parser.held_bytes(), parser.retained_bytes());
                let Some(picture) = parser.picture() else {
                    assert_eq!(held, retained);
                    continue;
                };
                let own = retained + picture.samples().bytes();
                let grain = parser.sequence_header().unwrap().film_grain_params_present
                    && parser.frame_header().unwrap().film_grain.apply_grain;
                if grain {
                    grained += 1;
                    assert_eq!(held, own);
                } else {
                    assert!(held == retained || held == own, "{held} {retained} {own}");
                }
            }
        }
    }
    assert!(grained > 0);
}

/// Flips a bit, cuts, overwrites, repeats or drops a temporal unit of
/// `units`.
pub(super) fn damage(rng: &mut Rng, units: &mut Vec<Vec<u8>>) {
    if units.is_empty() {
        return;
    }
    let i = rng.below(units.len() as u64) as usize;
    let len = units[i].len();
    let at = rng.below(len as u64 + 1) as usize;
    match rng.below(5) {
        0 if at < len => units[i][at] ^= 1 << rng.below(8),
        1 => units[i].truncate(at),
        2 => {
            let n = (rng.below(16) as usize).min(len - at);
            for b in &mut units[i][at..at + n] {
                *b = rng.next() as u8;
            }
        }
        3 => {
            let unit = units[rng.below(units.len() as u64) as usize].clone();
            units.insert(i, unit);
        }
        _ => {
            units.remove(i);
        }
    }
}

/// The bytes of the OBU `rest` starts with, and those of its header.
fn obu_bytes(rest: &[u8]) -> (usize, usize) {
    let mut size = 0;
    let mut header = 1 + usize::from(rest[0] >> 2 & 1);
    for i in 0.. {
        let byte = rest[header];
        header += 1;
        size |= usize::from(byte & 0x7f) << (7 * i);
        if byte & 0x80 == 0 {
            break;
        }
    }
    (header + size, header)
}

/// A frame whose tile fails leaves nothing behind: the parser holds no more
/// than before it, and the undamaged frame after it is the stream's.
#[test]
fn a_frame_sent_again_after_a_failed_tile_decodes_as_if_sent_once() {
    let mut rng = Rng(0x5e4d_a6a1_0000_0001);
    let mut frames = 0;
    'streams: for stream in streams(9, 40) {
        let mut parser = Parser::new(Limits::default());
        let mut outputs = Vec::new();
        for unit in &stream.units {
            let mut at = 0;
            let mut failed = false;
            while at < unit.len() {
                let kind = unit[at] >> 3 & 15;
                let (len, header) = obu_bytes(&unit[at..]);
                let good = &unit[at..at + len];
                if kind == 6 && !failed {
                    let held = parser.held_bytes();
                    let mut bad = good.to_vec();
                    let from = header + (len - header) / 2;
                    bad[from..].iter_mut().for_each(|b| *b = rng.next() as u8);
                    if parser.read_obu(&bad).is_ok() {
                        continue 'streams;
                    }
                    failed = true;
                    frames += 1;
                    assert!(parser.held_bytes() <= held);
                }
                let (obu, used) = parser.read_obu(good).unwrap();
                assert_eq!(used, len);
                if let Obu::FrameHeader { shown: Some(_) } | Obu::TileGroup { shown: Some(_), .. } =
                    obu
                {
                    outputs.push(rows(parser.picture().unwrap()));
                }
                at += len;
            }
        }
        assert!(outputs == stream.outputs);
    }
    assert!(frames > 100, "{frames}");
}

#[test]
fn damaged_inter_streams_never_panic() {
    let mut rng = Rng(0xda3a_9ed0_0000_0001);
    for stream in streams(7, 24) {
        for _ in 0..6 {
            let mut units = stream.units.clone();
            for _ in 0..1 + rng.below(4) {
                damage(&mut rng, &mut units);
            }
            let mut parser = Parser::new(Limits::default());
            for unit in &units {
                let mut rest = unit.as_slice();
                while let Ok((_, used)) = parser.read_obu(rest) {
                    let _ = parser.picture();
                    match rest.get(used..) {
                        Some(next) if used > 0 && !next.is_empty() => rest = next,
                        _ => break,
                    }
                }
            }
        }
    }
}
