#![forbid(unsafe_code)]

use crate::{
    Deblocking, Encoder, Error, Picture, Plane, Result,
    api::zeros,
    bits::{Bits, Rate, Sink},
    cavlc::{self, Block, Cost},
    deblock,
    kernels::{self, Packed},
    motion::{self, Border, MotionMb, Mv},
    syntax, transform as t,
    vlc::{INTER_CBP, INTRA_CBP},
};
use coreav_kernels_h264::{BlockMut, Intra4x4Neighbours, IntraAvail, IntraMut, Kernels, Scalar};
use std::sync::{Mutex, OnceLock, TryLockError};

pub(crate) use frame::Reference;

#[path = "cabac.rs"]
mod cabac;
use cabac::{Bins, Syntax};
#[path = "eight.rs"]
mod eight;
#[path = "frame.rs"]
mod frame;
#[path = "inter.rs"]
mod inter;
#[path = "levels.rs"]
mod levels;
#[path = "rows.rs"]
mod rows;

const STRIDE: usize = 21;
const ORIGIN: usize = STRIDE + 1;
const P_INTRA_TYPE_BASE: u32 = 5;
const B_INTRA_TYPE_BASE: u32 = 23;
const FINALISTS: usize = 2;
const INTRA4_INTER_MARGIN: u64 = 4;
const P_INTRA_INTER_MARGIN: u64 = 4;
const B_INTRA_INTER_MARGIN: u64 = 3;
/// How many times the modes of an intra 4x4 macroblock count when its SATD is
/// compared with that of intra 16x16, whose rate is not counted.
const INTRA4_MODES_WEIGHT: u64 = 4;
/// How many times a motion bit counts in a [`Brightness::Shifted`] picture,
/// where vectors to brighter or darker places hide a difference in level.
const SHIFTED_MOTION_WEIGHT: u64 = 3;
const UNRANKED: (u64, u8) = (u64::MAX, u8::MAX);
// Filtering a horizontal edge changes at most three rows above it (clause
// 8.7.2.4), so the rows of a macroblock row closer than that to the next one
// are final only once the next row is filtered.
const DEBLOCKED_SIDE: usize = 3;
macro_rules! knobs { ($($name:ident)*) => {
    #[allow(non_snake_case)]
    pub(crate) struct Lab { $(pub(crate) $name: u64),* }
    pub(crate) fn lab() -> &'static Lab {
        static LAB: OnceLock<Lab> = OnceLock::new();
        LAB.get_or_init(|| Lab { $($name: std::env::var(concat!("EXP_", stringify!($name))).ok().and_then(|v| v.parse().ok()).unwrap_or(0)),* })
    }
} }
knobs!(F FB H W HB AG SQ KS RF L1 L2 L3 EB HP TP TB TW DT IP IB IU I4 LB LC CH GH GB GK KP HC BC);

type Ranked = [(u64, u8); 4];

#[derive(Clone, Copy, PartialEq, Eq)]
enum Trials {
    Cheap,
    Shortlist,
    /// The last resort when no shortlisted pair is admitted: every mode,
    /// ranked by CAVLC rate, weighted several times higher than elsewhere, so
    /// that the choice fits the macroblock limit of clause A.3.1 in the CAVLC
    /// picture that a CABAC overflow falls back to.
    Every,
}

#[derive(Clone)]
struct Tile([u8; STRIDE * 18]);
impl Tile {
    fn empty() -> Self {
        Self([128; STRIDE * 18])
    }
    fn at(x: usize, y: usize) -> usize {
        ORIGIN + y * STRIDE + x
    }
    fn prediction(
        &mut self,
        x: usize,
        y: usize,
        n: usize,
        avail: IntraAvail,
        mode: u8,
    ) -> Result<()> {
        let view = IntraMut::new(&mut self.0, Self::at(x, y), STRIDE, n, avail)
            .map_err(|_| Error::Internal)?;
        match n {
            4 => Scalar.intra4x4(view, mode),
            8 => crate::kernels::pixels().intra_chroma(view, mode),
            16 => crate::kernels::pixels().intra16x16(view, mode),
            _ => return Err(Error::Internal),
        }
        Ok(())
    }
    fn neighbours4(&mut self, x: usize, y: usize, avail: IntraAvail) -> Result<Intra4x4Neighbours> {
        let view = IntraMut::new(&mut self.0, Self::at(x, y), STRIDE, 4, avail)
            .map_err(|_| Error::Internal)?;
        Intra4x4Neighbours::of(&view).ok_or(Error::Internal)
    }
    fn put4(&mut self, x: usize, y: usize, block: &[u8; 16]) -> Result<()> {
        for (j, row) in block.chunks_exact(4).enumerate() {
            let at = Self::at(x, y + j);
            self.0
                .get_mut(at..at + 4)
                .ok_or(Error::Internal)?
                .copy_from_slice(row);
        }
        Ok(())
    }
    fn block4(&self, x: usize, y: usize) -> Result<[u8; 16]> {
        let mut block = [0; 16];
        for (j, row) in block.chunks_exact_mut(4).enumerate() {
            let at = Self::at(x, y + j);
            row.copy_from_slice(self.0.get(at..at + 4).ok_or(Error::Internal)?);
        }
        Ok(block)
    }
    fn forward(&self, source: &Self, x: usize, y: usize) -> Result<t::Forward> {
        t::forward(&source.0, &self.0, Self::at(x, y), STRIDE)
    }
    /// The transforms of the four luma blocks from row `4 * band` on, by
    /// `x / 4`.
    fn forward_band(&self, source: &Self, band: usize, out: &mut [t::Forward; 4]) -> Result<()> {
        t::forward_four::<16>(&source.0, &self.0, Self::at(0, 4 * band), STRIDE, out)
    }
    /// The transforms of the four chroma blocks, by `y / 4 * 2 + x / 4`.
    fn forward_chroma(&self, source: &Self, out: &mut [t::Forward; 4]) -> Result<()> {
        t::forward_four::<8>(&source.0, &self.0, ORIGIN, STRIDE, out)
    }
    /// Codes every luma block of an inter prediction as [`Tile::code`] does,
    /// into `out` by block index `k`.
    fn code_luma(
        &mut self,
        source: &Self,
        quant: &t::Quant,
        out: &mut [[i32; 16]; 16],
    ) -> Result<()> {
        let mut blocks = [t::Forward::ZERO; 4];
        for band in 0..4 {
            self.forward_band(source, band, &mut blocks)?;
            for (x, block) in blocks.iter().enumerate() {
                let levels = out.get_mut(order(x, band)).ok_or(Error::Internal)?;
                *levels = quant.levels(block, false);
                self.reconstruct(4 * x, 4 * band, levels, quant, None)?;
            }
        }
        Ok(())
    }
    fn reconstruct(
        &mut self,
        x: usize,
        y: usize,
        levels: &[i32; 16],
        quant: &t::Quant,
        dc: Option<i32>,
    ) -> Result<()> {
        quant.reconstruct(levels, dc, &mut self.0, Self::at(x, y), STRIDE)
    }
    /// Adds the residual `samples` of [`t::Residual::samples`] to the 4x4
    /// block at `(x, y)`.
    fn add(&mut self, x: usize, y: usize, samples: &[i32; 16]) -> Result<()> {
        for (j, row) in samples.chunks_exact(4).enumerate() {
            let at = Self::at(x, y + j);
            let block = self
                .0
                .get_mut(at..)
                .and_then(<[u8]>::first_chunk_mut::<4>)
                .ok_or(Error::Internal)?;
            for (sample, &r) in block.iter_mut().zip(row) {
                *sample = (i32::from(*sample) + r).clamp(0, 255) as u8;
            }
        }
        Ok(())
    }
    /// Adds an 8x8 block of residual `samples` at `(x, y)`.
    fn add8(&mut self, x: usize, y: usize, samples: &[i32; 64]) -> Result<()> {
        for (j, row) in samples.chunks_exact(8).enumerate() {
            let at = Self::at(x, y + j);
            let block = self
                .0
                .get_mut(at..)
                .and_then(<[u8]>::first_chunk_mut::<8>)
                .ok_or(Error::Internal)?;
            for (sample, &r) in block.iter_mut().zip(row) {
                *sample = (i32::from(*sample) + r).clamp(0, 255) as u8;
            }
        }
        Ok(())
    }
    fn code(&mut self, source: &Self, x: usize, y: usize, quant: &t::Quant) -> Result<[i32; 16]> {
        let levels = quant.levels(&self.forward(source, x, y)?, false);
        self.reconstruct(x, y, &levels, quant, None)?;
        Ok(levels)
    }
    fn error(&self, source: &Self, x: usize, y: usize, n: usize) -> Result<u64> {
        crate::kernels::ssd(&source.0, &self.0, Self::at(x, y), STRIDE, n)
    }

    fn satd(&self, source: &Self, x: usize, y: usize, n: usize) -> Result<u64> {
        crate::kernels::satd(&source.0, &self.0, Self::at(x, y), STRIDE, n)
    }

    fn copy_block(&mut self, from: &Self, x: usize, y: usize, n: usize) -> Result<()> {
        self.copy_area(from, x, y, (n, n))
    }

    /// Copies an area 4, 8 or 16 samples wide. Each row is copied as an
    /// array, which takes no call into the C library.
    fn copy_area(
        &mut self,
        from: &Self,
        x: usize,
        y: usize,
        (width, height): (usize, usize),
    ) -> Result<()> {
        let at = Self::at(x, y);
        let to = self.0.get_mut(at..).ok_or(Error::Internal)?;
        let from = from.0.get(at..).ok_or(Error::Internal)?;
        match width {
            4 => copy_rows::<4>(to, from, height),
            8 => copy_rows::<8>(to, from, height),
            16 => copy_rows::<16>(to, from, height),
            _ => Err(Error::Internal),
        }
    }
}

fn copy_rows<const W: usize>(to: &mut [u8], from: &[u8], height: usize) -> Result<()> {
    for (to, from) in to.chunks_mut(STRIDE).zip(from.chunks(STRIDE)).take(height) {
        *to.first_chunk_mut::<W>().ok_or(Error::Internal)? =
            *from.first_chunk::<W>().ok_or(Error::Internal)?;
    }
    Ok(())
}

#[derive(Clone, Default)]
struct Neighbour {
    counts: [[u8; 16]; 3],
    modes: Option<[u8; 16]>,
    motion: MotionMb,
    cabac: cabac::Mb,
}

#[derive(Clone)]
struct Luma {
    /// Coded with the 8x8 transform: `levels` holds the levels of each 8x8
    /// block as [`eight::gather`] reads them.
    eight: bool,
    mode: Option<u8>,
    modes: [u8; 16],
    levels: [[i32; 16]; 16],
    dc: [i32; 16],
    tile: Tile,
}
#[derive(Clone)]
struct Chroma {
    mode: u8,
    levels: [[[i32; 16]; 4]; 2],
    dc: [[i32; 4]; 2],
    tiles: [Tile; 2],
}

fn xy(k: usize) -> (usize, usize) {
    ((k / 4 % 2) * 8 + (k % 2) * 4, (k / 8) * 8 + (k % 4 / 2) * 4)
}
fn order(x: usize, y: usize) -> usize {
    (y / 2) * 8 + (x / 2) * 4 + (y % 2) * 2 + x % 2
}

fn availability(k: usize, mb: IntraAvail) -> IntraAvail {
    let (x, y) = xy(k);
    let top_right = if y == 0 {
        if x < 12 { mb.top } else { mb.top_right }
    } else {
        x < 12 && order(x / 4 + 1, y / 4 - 1) < k
    };
    IntraAvail {
        top: y != 0 || mb.top,
        left: x != 0 || mb.left,
        top_left: match (x == 0, y == 0) {
            (true, true) => mb.top_left,
            (true, false) => mb.left,
            (false, true) => mb.top,
            _ => true,
        },
        top_right,
    }
}

fn intra_availability(border: Border<'_>) -> IntraAvail {
    IntraAvail {
        left: border.left.is_some_and(|n| n.intra),
        top: border.top.is_some_and(|n| n.intra),
        top_left: border.top_left.is_some_and(|n| n.intra),
        top_right: border.top_right.is_some_and(|n| n.intra),
    }
}

fn legal(mode: u8, n: usize, a: IntraAvail) -> bool {
    if n == 8 {
        match mode {
            0 => true,
            1 => a.left,
            2 => a.top,
            3 => a.top && a.left && a.top_left,
            _ => false,
        }
    } else if n == 16 {
        match mode {
            0 => a.top,
            1 => a.left,
            2 => true,
            3 => a.top && a.left && a.top_left,
            _ => false,
        }
    } else {
        match mode {
            0 | 3 | 7 => a.top,
            1 | 8 => a.left,
            2 => true,
            4..=6 => a.top && a.left && a.top_left,
            _ => false,
        }
    }
}

fn neighbours(
    current: &[u8; 16],
    top: Option<&[u8; 16]>,
    left: Option<&[u8; 16]>,
    index: usize,
    width: usize,
) -> (Option<u8>, Option<u8>) {
    let x = index % width;
    let y = index / width;
    let a = if x != 0 {
        current.get(index - 1)
    } else {
        left.and_then(|r| r.get(y * width + width - 1))
    };
    let b = if y != 0 {
        current.get(index - width)
    } else {
        top.and_then(|r| r.get((width - 1) * width + x))
    };
    (a.copied(), b.copied())
}

fn nc(
    current: &[u8; 16],
    top: Option<&Neighbour>,
    left: Option<&Neighbour>,
    c: usize,
    index: usize,
) -> i32 {
    let (a, b) = neighbours(
        current,
        top.and_then(|n| n.counts.get(c)),
        left.and_then(|n| n.counts.get(c)),
        index,
        if c == 0 { 4 } else { 2 },
    );
    match (a, b) {
        (Some(a), Some(b)) => (i32::from(a) + i32::from(b) + 1) / 2,
        (Some(n), _) | (_, Some(n)) => i32::from(n),
        _ => 0,
    }
}

fn predicted_mode(
    modes: &[u8; 16],
    top: Option<&Neighbour>,
    left: Option<&Neighbour>,
    index: usize,
) -> u8 {
    let top = top.filter(|n| n.motion.intra);
    let left = left.filter(|n| n.motion.intra);
    if (index % 4 == 0 && left.is_none()) || (index / 4 == 0 && top.is_none()) {
        return 2;
    }
    let dc = [2; 16];
    let (a, b) = neighbours(
        modes,
        top.map(|n| n.modes.as_ref().unwrap_or(&dc)),
        left.map(|n| n.modes.as_ref().unwrap_or(&dc)),
        index,
        4,
    );
    a.unwrap_or(2).min(b.unwrap_or(2))
}

fn mode_bits(w: &mut impl Sink, mode: u8, predicted: u8) -> Result<()> {
    w.flag(mode == predicted)?;
    if mode != predicted {
        w.u(3, u64::from(if mode < predicted { mode } else { mode - 1 }))?;
    }
    Ok(())
}

#[cfg(test)]
fn written_block(mode: Option<(u8, u8)>, block: Block<'_>, nc: i32) -> Result<(usize, u8)> {
    let mut writer = Bits::new(usize::MAX);
    if let Some((mode, predicted)) = mode {
        mode_bits(&mut writer, mode, predicted)?;
    }
    let total = cavlc::residual(&mut writer, block, nc)?;
    Ok((writer.len, total))
}

/// A mask of the coefficients of a block whose DC is coded apart.
const AC: [i32; 16] = [
    0, -1, -1, -1, -1, -1, -1, -1, -1, -1, -1, -1, -1, -1, -1, -1,
];

/// A mask of every coefficient of a block.
const ALL: [i32; 16] = [-1; 16];

/// The mask of the coded coefficients of a block, without its first when
/// `skip`.
fn coded_mask(skip: bool) -> &'static [i32; 16] {
    if skip { &AC } else { &ALL }
}

fn patterns(luma: &Luma, chroma: &Chroma, intra16: bool) -> (u8, u8) {
    summarise(&pack(luma, chroma, intra16), luma, chroma, intra16).0
}

/// The 4x4 blocks of a layer, with the DC of those whose DC is coded apart
/// as 0.
fn pack(luma: &Luma, chroma: &Chroma, intra16: bool) -> Packed {
    kernels::pack_macroblock(&luma.levels, &chroma.levels, intra16)
}

/// The number of `levels` that are not 0, and the bitwise or of their
/// absolute values, which is at least the largest.
fn extent(levels: &[i32]) -> (usize, u32) {
    let (count, wide) = levels.iter().fold((0u32, 0), |(count, wide), &level| {
        (count + u32::from(level != 0), wide | level.unsigned_abs())
    });
    (count as usize, wide)
}

/// The coded block pattern of a layer and the number of its coded
/// coefficients that are not 0, with its 4x4 blocks `packed`.
fn summarise(packed: &Packed, luma: &Luma, chroma: &Chroma, intra16: bool) -> ((u8, u8), usize) {
    let [a, b, c, d, cb, cr] = packed.groups().map(|(count, _)| count);
    let mut y = 0;
    for (group, count) in [a, b, c, d].into_iter().enumerate() {
        y |= u8::from(count != 0) << group;
    }
    let mut total = a + b + c + d;
    if intra16 {
        if y != 0 {
            y = 15;
        }
        total += extent(&luma.dc).0;
    }
    let ac = cb + cr;
    let dc = extent(chroma.dc.as_flattened()).0;
    let c = if ac != 0 {
        2
    } else if dc != 0 {
        1
    } else {
        0
    };
    ((y, c), total + ac + dc)
}

/// The most CAVLC bits of the levels of a layer and of the syntax of its
/// blocks beside an empty block's, bounded by groups of blocks: each 8x8
/// luma block, the luma DC, the chroma DC and the AC of each chroma plane.
/// None if a group of the `packed` blocks has too large a level to tell.
fn grouped_bound(packed: &Packed, luma: &Luma, chroma: &Chroma, intra16: bool) -> Option<usize> {
    let bound = |(count, wide): (usize, u32), blocks: usize| {
        count.min(blocks) * BLOCK_BOUND + count * level_bound(wide)
    };
    let mut total = bound(extent(chroma.dc.as_flattened()), 2);
    if intra16 {
        total += bound(extent(&luma.dc), 1);
    }
    for (count, wide) in packed.groups() {
        if wide == 255 {
            return None;
        }
        total += bound((count, wide.into()), 4);
    }
    Some(total)
}

trait LayerSink: Sink {
    fn patterns(&mut self, luma: &Luma, chroma: &Chroma, intra16: bool) -> Result<(u8, u8)>;

    fn residual(&mut self, index: usize, block: Block<'_>, nc: i32) -> Result<u8>;
}

impl LayerSink for Bits {
    fn patterns(&mut self, luma: &Luma, chroma: &Chroma, intra16: bool) -> Result<(u8, u8)> {
        Ok(patterns(luma, chroma, intra16))
    }

    fn residual(&mut self, _: usize, block: Block<'_>, nc: i32) -> Result<u8> {
        cavlc::residual(self, block, nc)
    }
}

#[derive(Clone, Copy)]
struct MbContext<'a> {
    top: Option<&'a Neighbour>,
    left: Option<&'a Neighbour>,
    /// A P or B slice.
    p_slice: bool,
    b_slice: bool,
    /// The number of active entries in each reference picture list.
    active: [u8; 2],
    /// The picture parameter sets allow the 8x8 transform.
    eight: bool,
}

impl<'a> MbContext<'a> {
    fn cabac(&self) -> cabac::Neighbours<'a> {
        cabac::Neighbours {
            left: self.left.map(|n| &n.cabac),
            top: self.top.map(|n| &n.cabac),
            b: self.b_slice,
            active: self.active,
        }
    }
}

/// The rate `rate` in 1/256 bit times `weight`, a
/// [`t::absolute_rate_weight`], in the units of a sum of absolute transformed
/// differences.
fn satd_rate(weight: u64, rate: u32) -> u64 {
    (weight * u64::from(rate) + t::ABSOLUTE_UNIT / 2) / t::ABSOLUTE_UNIT
}

/// How an intra mode choice weighs a rate against distortion at `qp`. A
/// `compact` picture weighs a bit several times higher, for macroblocks that
/// fit the limit of clause A.3.1.
#[derive(Clone, Copy)]
struct IntraWeight {
    qp: u8,
    compact: bool,
}

impl IntraWeight {
    /// The weight of a bit against squared error, in 1/512.
    fn squared(self) -> Result<u64> {
        if self.compact {
            Ok(512 << (self.qp / 3))
        } else {
            t::rate_weight(self.qp)
        }
    }

    /// The weight of a bit against a sum of absolute transformed differences.
    fn satd(self) -> Result<SatdWeight> {
        Ok(SatdWeight {
            weight: if self.compact {
                1 << (self.qp / 6)
            } else {
                t::absolute_rate_weight(self.qp)?
            },
            compact: self.compact,
        })
    }
}

#[derive(Clone, Copy)]
struct SatdWeight {
    /// Of a bit when `compact`, otherwise a [`t::absolute_rate_weight`].
    weight: u64,
    compact: bool,
}

impl SatdWeight {
    /// The rate `rate` in 1/256 bit in the units of a sum of absolute
    /// transformed differences.
    fn cost(self, rate: u32) -> u64 {
        if self.compact {
            let unit = u64::from(cabac::BIT);
            (self.weight * u64::from(rate) + unit / 2) / unit
        } else {
            satd_rate(self.weight, rate)
        }
    }
}

fn macroblock(
    w: &mut impl LayerSink,
    luma: &Luma,
    chroma: &Chroma,
    prediction: Option<&inter::Inter>,
    context: MbContext<'_>,
) -> Result<Neighbour> {
    let start = w.len();
    let MbContext {
        top,
        left,
        p_slice,
        b_slice,
        active,
        eight,
    } = context;
    let mut state = Neighbour::default();
    if let Some(inter) = prediction {
        state.motion = inter.motion()?;
        if inter.skip {
            return Ok(state);
        }
        inter.syntax(w, active)?;
    }
    let intra16 = prediction.is_none() && luma.mode.is_some();
    let intra4 = prediction.is_none() && !intra16;
    let (cbpy, cbpc) = w.patterns(luma, chroma, intra16)?;
    if prediction.is_none() {
        let base = if b_slice {
            B_INTRA_TYPE_BASE
        } else {
            u32::from(p_slice) * P_INTRA_TYPE_BASE
        };
        w.ue(base
            + luma.mode.map_or(0, |m| {
                1 + u32::from(m) + 4 * u32::from(cbpc) + if cbpy == 0 { 0 } else { 12 }
            }))?;
    }
    if intra4 {
        if eight {
            w.flag(false)?;
        }
        let mut modes = [2; 16];
        for k in 0..16 {
            let (x, y) = xy(k);
            let p = y / 4 * 4 + x / 4;
            let mode = *luma.modes.get(p).ok_or(Error::Internal)?;
            mode_bits(w, mode, predicted_mode(&modes, top, left, p))?;
            *modes.get_mut(p).ok_or(Error::Internal)? = mode;
        }
    }
    if prediction.is_none() {
        w.ue(u32::from(chroma.mode))?;
    }
    if !intra16 {
        let pattern = cbpy + 16 * cbpc;
        let code = (if intra4 { &INTRA_CBP } else { &INTER_CBP })
            .iter()
            .position(|&p| p == pattern)
            .ok_or(Error::Internal)?;
        w.ue(code as u32)?;
        if eight && cbpy != 0 && prediction.is_some_and(inter::Inter::sizes_transform) {
            w.flag(luma.eight)?;
        }
    }
    state.modes = if intra4 { Some(luma.modes) } else { None };
    if intra16 || cbpy != 0 || cbpc != 0 {
        w.se(0)?;
    }
    if intra16 {
        w.residual(
            0,
            Block::Raster {
                levels: &luma.dc,
                skip: 0,
            },
            nc(&[0; 16], top, left, 0, 0),
        )?;
    }
    let counts = state.counts.first_mut().ok_or(Error::Internal)?;
    for (k, levels) in luma.levels.iter().enumerate() {
        let (x, y) = xy(k);
        let p = y / 4 * 4 + x / 4;
        if cbpy & (1 << (k / 4)) != 0 {
            let nc = nc(counts, top, left, 0, p);
            let count = w.residual(
                1 + k,
                Block::Raster {
                    levels,
                    skip: usize::from(intra16),
                },
                nc,
            )?;
            *counts.get_mut(p).ok_or(Error::Internal)? = count;
        }
    }
    if cbpc != 0 {
        for (c, dc) in chroma.dc.iter().enumerate() {
            w.residual(17 + c, Block::ChromaDc(dc), -1)?;
        }
    }
    if cbpc == 2 {
        for (c, blocks) in chroma.levels.iter().enumerate() {
            let counts = state.counts.get_mut(c + 1).ok_or(Error::Internal)?;
            for (k, levels) in blocks.iter().enumerate() {
                let nc = nc(counts, top, left, c + 1, k);
                let count = w.residual(19 + c * 4 + k, Block::Raster { levels, skip: 1 }, nc)?;
                *counts.get_mut(k).ok_or(Error::Internal)? = count;
            }
        }
    }
    if w.len() - start > cabac::MAX_MACROBLOCK_BITS {
        return Err(Error::MacroblockLimit);
    }
    Ok(state)
}

/// The most CAVLC bits of an intra macroblock's mb_type,
/// transform_size_8x8_flag, sixteen intra 4x4 prediction modes and
/// intra_chroma_pred_mode.
const INTRA_HEADER_BOUND: usize = 9 + 1 + 16 * 4 + 5;

/// The most CAVLC bits of coded_block_pattern, transform_size_8x8_flag and
/// mb_qp_delta.
const PATTERN_BOUND: usize = 11 + 1 + 1;

/// The most CAVLC bits of a residual block without coefficients: its
/// coeff_token (clause 9.2.1).
const EMPTY_BLOCK_BOUND: usize = 6;

/// The most CAVLC bits that a residual block with coefficients adds to
/// [`EMPTY_BLOCK_BOUND`] beside its levels: coeff_token, total_zeros and the
/// run_before past three bits each (clause 9.2).
const BLOCK_BOUND: usize = 16 + 9 + 16 - EMPTY_BLOCK_BOUND;

/// The most CAVLC bits of a level of each absolute value up to 24 with its
/// run_before. While no level of a block passes 24, its suffixLength stays
/// at most 4 (clause 9.2.2.1).
const LEVEL_BOUNDS: [usize; 25] = level_bounds();

/// The most CAVLC bits of a level of absolute value 25 to [`CODED_LEVEL`]
/// with its run_before, and of the two more bits that each other level of
/// its block may take with suffixLength 5 or 6.
const WIDE_LEVEL_BOUND: usize = 28 + 3 + 2 * 15;

/// The largest absolute level that CAVLC codes with every suffixLength: its
/// levelCode is at most 4125, the largest with level_prefix 15.
const CODED_LEVEL: u32 = 2063;

#[allow(clippy::indexing_slicing)] // Constant evaluation: out of range fails the build.
const fn level_bounds() -> [usize; 25] {
    let mut bounds = [0; 25];
    let mut level = 1;
    while level < 25 {
        let code = 2 * level - 1;
        let mut most = 0;
        let mut suffix = 0;
        while suffix <= 4 {
            let bits = if code >> suffix >= 15 || (suffix == 0 && code >= 30) {
                28
            } else if suffix == 0 && code >= 14 {
                19
            } else {
                (code >> suffix) + 1 + suffix
            };
            if bits > most {
                most = bits;
            }
            suffix += 1;
        }
        bounds[level] = most + 3;
        level += 1;
    }
    bounds
}

/// The most CAVLC bits of a level of absolute value `level` with its
/// run_before, and past the limit for a level that CAVLC may not code, so
/// that a layer with one is counted exactly.
fn level_bound(level: u32) -> usize {
    match LEVEL_BOUNDS.get(level as usize) {
        Some(&bound) => bound,
        None if level <= CODED_LEVEL => WIDE_LEVEL_BOUND,
        None => cabac::MAX_MACROBLOCK_BITS + 1,
    }
}

/// The CAVLC TotalCoeff of the coefficients `levels` under `mask` of a block,
/// and the most CAVLC bits of its levels and of its syntax beside an empty
/// block's. The bitwise or of the absolute levels is at least the largest.
fn block_bound(levels: &[i32], mask: &[i32; 16]) -> (u8, usize) {
    let (total, wide) =
        levels
            .iter()
            .zip(mask)
            .fold((0u32, 0u32), |(total, wide), (&level, &mask)| {
                let level = level & mask;
                (total + u32::from(level != 0), wide | level.unsigned_abs())
            });
    let bound = if total == 0 {
        0
    } else {
        BLOCK_BOUND + total as usize * level_bound(wide)
    };
    (total as u8, bound)
}

/// The CAVLC TotalCoeff of each residual block of a macroblock layer,
/// indexed as in [`levels::block`], a bit for each block that has one, and
/// the sum of the [`block_bound`] of the blocks.
struct Residuals {
    totals: [u8; 27],
    active: u32,
    bound: usize,
}

impl Residuals {
    fn new(luma: &Luma, chroma: &Chroma, intra16: bool) -> Result<Self> {
        let mut residuals = Self {
            totals: [0; 27],
            active: 0,
            bound: 0,
        };
        if intra16 {
            residuals.add(0, &luma.dc, &ALL)?;
        }
        for (index, levels) in (1..).zip(&luma.levels) {
            residuals.add(index, levels, coded_mask(intra16))?;
        }
        for (index, levels) in (17..).zip(&chroma.dc) {
            residuals.add(index, levels, &ALL)?;
        }
        for (index, levels) in (19..).zip(chroma.levels.as_flattened()) {
            residuals.add(index, levels, &AC)?;
        }
        Ok(residuals)
    }

    /// Adds the block `index` of the coefficients `levels` under `mask`.
    fn add(&mut self, index: usize, levels: &[i32], mask: &[i32; 16]) -> Result<()> {
        let (total, bound) = block_bound(levels, mask);
        *self.totals.get_mut(index).ok_or(Error::Internal)? = total;
        self.active |= u32::from(total != 0) << index;
        self.bound += bound;
        Ok(())
    }

    fn counts(&self) -> [[u8; 16]; 3] {
        let mut counts = [[0; 16]; 3];
        for (index, &total) in self.totals.iter().enumerate() {
            if let Some(count) = count_slot(&mut counts, index) {
                *count = total;
            }
        }
        counts
    }
}

/// The coded block pattern of a layer whose blocks with coefficients are
/// the bits of `active`, indexed as in [`levels::block`].
fn active_patterns(active: u32, intra16: bool) -> (u8, u8) {
    let mut y = 0;
    for group in 0..4 {
        if active & (15 << (1 + 4 * group)) != 0 {
            y |= 1 << group;
        }
    }
    if intra16 && y != 0 {
        y = 15;
    }
    let c = if active & (255 << 19) != 0 {
        2
    } else if active & (3 << 17) != 0 {
        1
    } else {
        0
    };
    (y, c)
}

/// The coefficients of `block` that CAVLC codes.
fn coded(block: Block<'_>) -> &[i32] {
    match block {
        Block::Raster { levels, skip } => levels.get(skip..).unwrap_or(&[]),
        Block::ChromaDc(levels) => levels,
    }
}

/// The CAVLC TotalCoeff of `block`.
fn total(block: Block<'_>) -> u8 {
    coded(block)
        .iter()
        .fold(0u32, |total, &level| total + u32::from(level != 0)) as u8
}

/// The CAVLC coefficient count of the residual block `index` of
/// [`levels::block`] in `counts`, for the blocks whose counts neighbours
/// read.
fn count_slot(counts: &mut [[u8; 16]; 3], index: usize) -> Option<&mut u8> {
    match index {
        1..17 => {
            let (x, y) = xy(index - 1);
            counts.first_mut()?.get_mut(y / 4 * 4 + x / 4)
        }
        19..27 => counts
            .get_mut(1 + (index - 19) / 4)?
            .get_mut((index - 19) % 4),
        _ => None,
    }
}

/// The most CAVLC bits of the prediction syntax, coded_block_pattern and
/// mb_qp_delta of a macroblock that is not skipped, and of its 27 residual
/// blocks without coefficients.
fn layer_bound(prediction: Option<&inter::Inter>, active: [u8; 2]) -> Result<usize> {
    Ok(27 * EMPTY_BLOCK_BOUND
        + PATTERN_BOUND
        + match prediction {
            Some(inter) => {
                let mut header = Rate::default();
                inter.syntax(&mut header, active)?;
                header.0
            }
            None => INTRA_HEADER_BOUND,
        })
}

/// Checks that a macroblock layer, coded with CAVLC in the picture that a
/// CABAC overflow falls back to, keeps to clause A.3.1's limit of 3,200
/// bits and codes every level. A layer is bounded first by groups of its
/// blocks, then block by block, and counted exactly only when both bounds
/// pass the limit.
fn admit(
    packed: &Packed,
    luma: &Luma,
    chroma: &Chroma,
    prediction: Option<&inter::Inter>,
    context: MbContext<'_>,
) -> Result<()> {
    if prediction.is_some_and(|inter| inter.skip) {
        return Ok(());
    }
    let intra16 = prediction.is_none() && luma.mode.is_some();
    #[cfg(test)]
    assert_eq!(packed.coded, pack(luma, chroma, intra16).coded);
    let header = layer_bound(prediction, context.active)?;
    if enabled(Shortcut::Bounds)
        && (grouped_bound(packed, luma, chroma, intra16)
            .is_some_and(|bound| header + bound <= cabac::MAX_MACROBLOCK_BITS)
            || header + Residuals::new(luma, chroma, intra16)?.bound <= cabac::MAX_MACROBLOCK_BITS)
    {
        return Ok(());
    }
    let counted = macroblock(
        &mut levels::LayerRate::new(0, None),
        luma,
        chroma,
        prediction,
        context,
    );
    #[cfg(test)]
    if counted.is_err() {
        tests::REFUSED.with(|count| count.set(count.get() + 1));
    }
    counted.map(|_| ())
}

/// Shortcuts of the decision that a test turns off to show that they change
/// no stream.
#[derive(Clone, Copy)]
enum Shortcut {
    Pruning = 1,
    Floors = 2,
    Bounds = 4,
    LateAdmission = 8,
}

#[cfg(test)]
fn enabled(shortcut: Shortcut) -> bool {
    tests::DISABLED.with(|disabled| disabled.get() & shortcut as u8 == 0)
}

#[cfg(not(test))]
fn enabled(_: Shortcut) -> bool {
    true
}

impl Luma {
    fn empty() -> Self {
        Self {
            eight: false,
            mode: None,
            modes: [2; 16],
            levels: [[0; 16]; 16],
            dc: [0; 16],
            tile: Tile::empty(),
        }
    }

    fn intra16(
        &mut self,
        base: &Tile,
        source: &Tile,
        a: IntraAvail,
        mode: u8,
        qp: u8,
    ) -> Result<()> {
        self.eight = false;
        self.mode = Some(mode);
        self.modes = [2; 16];
        self.tile.clone_from(base);
        self.tile.prediction(0, 0, 16, a, mode)?;
        let quant = t::Quant::intra(qp)?;
        let mut sums = [0; 16];
        let mut blocks = [t::Forward::ZERO; 4];
        for (band, sums) in sums.chunks_exact_mut(4).enumerate() {
            self.tile.forward_band(source, band, &mut blocks)?;
            for (x, (sum, block)) in sums.iter_mut().zip(&blocks).enumerate() {
                *sum = block.dc();
                *self.levels.get_mut(order(x, band)).ok_or(Error::Internal)? =
                    quant.levels(block, true);
            }
        }
        let (levels, dc) = t::luma_dc(sums, qp)?;
        self.dc = levels;
        for (k, levels) in self.levels.iter().enumerate() {
            let (x, y) = xy(k);
            let dc = *dc.get(y / 4 * 4 + x / 4).ok_or(Error::Internal)?;
            self.tile.reconstruct(x, y, levels, quant, Some(dc))?;
        }
        Ok(())
    }

    fn intra4(
        &mut self,
        base: &Tile,
        source: &Tile,
        a: IntraAvail,
        weight: IntraWeight,
        (top, left, contexts): (Option<&Neighbour>, Option<&Neighbour>, &cabac::Contexts),
        trials: Trials,
    ) -> Result<u64> {
        self.eight = false;
        self.mode = None;
        self.modes = [2; 16];
        self.dc = [0; 16];
        self.tile.clone_from(base);
        let mut counts = [0; 16];
        let IntraWeight { qp, compact } = weight;
        let quant = t::Quant::intra(qp)?;
        let lambda = IntraWeight {
            qp,
            compact: compact || trials == Trials::Every,
        }
        .squared()?;
        let satd = weight.satd()?;
        let mut cheap_score = 0;
        let neighbours = cabac::Neighbours {
            left: left.map(|n| &n.cabac),
            top: top.map(|n| &n.cabac),
            b: false,
            active: [0; 2],
        };
        let mut coded = cabac::Mb::new_intra();
        for k in 0..16 {
            let (x, y) = xy(k);
            let p = y / 4 * 4 + x / 4;
            let a = availability(k, a);
            let predicted = predicted_mode(&self.modes, top, left, p);
            let mut ranked = [UNRANKED; 9];
            let samples = self.tile.neighbours4(x, y, a)?;
            let original = source.block4(x, y)?;
            for (slot, mode) in ranked.iter_mut().zip(0..9) {
                if !legal(mode, 4, a) {
                    continue;
                }
                let mut rate = contexts.estimate();
                rate.intra4_mode(mode, predicted);
                *slot = (
                    crate::kernels::satd4(&original, &samples.predict(mode))?
                        + satd.cost(rate.rate),
                    mode,
                );
            }
            ranked.sort_unstable();
            if trials == Trials::Cheap {
                let (score, mode) = *ranked
                    .first()
                    .filter(|r| **r != UNRANKED)
                    .ok_or(Error::Internal)?;
                cheap_score += score;
                if !compact {
                    let mut rate = contexts.estimate();
                    rate.intra4_mode(mode, predicted);
                    cheap_score += (INTRA4_MODES_WEIGHT - 1) * satd.cost(rate.rate);
                }
                self.tile.put4(x, y, &samples.predict(mode))?;
                let levels = self.tile.code(source, x, y, quant)?;
                let block = Block::Raster {
                    levels: &levels,
                    skip: 0,
                };
                let count = total(block);
                #[cfg(test)]
                if let Ok((_, written)) = written_block(None, block, nc(&counts, top, left, 0, p)) {
                    assert_eq!(count, written);
                }
                *self.modes.get_mut(p).ok_or(Error::Internal)? = mode;
                *self.levels.get_mut(k).ok_or(Error::Internal)? = levels;
                *counts.get_mut(p).ok_or(Error::Internal)? = count;
                coded.set_coded(p, count != 0);
                continue;
            }
            let mut best = None;
            let mut completed = 0;
            for &(_, mode) in ranked.iter().filter(|r| **r != UNRANKED) {
                if trials == Trials::Shortlist && completed == FINALISTS {
                    break;
                }
                let result = (|| {
                    self.tile.put4(x, y, &samples.predict(mode))?;
                    let levels = self.tile.code(source, x, y, quant)?;
                    let block = Block::Raster {
                        levels: &levels,
                        skip: 0,
                    };
                    let count = total(block);
                    let rate = if trials == Trials::Every {
                        let context = nc(&counts, top, left, 0, p);
                        let mut header = Rate::default();
                        mode_bits(&mut header, mode, predicted)?;
                        let rated = Cost::new(block)
                            .and_then(|cost| Ok((header.0 + cost.bits(context)?, cost.total)));
                        #[cfg(test)]
                        assert_eq!(
                            rated,
                            written_block(Some((mode, predicted)), block, context)
                        );
                        rated?.0 as u64 * u64::from(cabac::BIT)
                    } else {
                        let mut rate = contexts.estimate();
                        rate.intra4_mode(mode, predicted);
                        let inc = rate.block_increment(neighbours, &coded, p, 4, 0);
                        rate.residual(cabac::Category::Luma, &t::scan(&levels)?, inc);
                        u64::from(rate.rate)
                    };
                    let score = 512 * u64::from(cabac::BIT) * self.tile.error(source, x, y, 4)?
                        + lambda * rate;
                    let block = self.tile.block4(x, y)?;
                    Ok::<_, Error>(((score, rate, mode), block, levels, count))
                })();
                match result {
                    Ok(candidate) => {
                        completed += 1;
                        if best.as_ref().is_none_or(
                            |b: &((u64, u64, u8), [u8; 16], [i32; 16], u8)| candidate.0 < b.0,
                        ) {
                            best = Some(candidate);
                        }
                    }
                    Err(Error::Coefficient) => {}
                    Err(e) => return Err(e),
                }
            }
            let ((_, _, mode), block, levels, count) = best.ok_or(Error::Coefficient)?;
            for (j, row) in block.chunks_exact(4).enumerate() {
                let at = Tile::at(x, y + j);
                self.tile
                    .0
                    .get_mut(at..at + 4)
                    .ok_or(Error::Internal)?
                    .copy_from_slice(row);
            }
            *self.modes.get_mut(p).ok_or(Error::Internal)? = mode;
            *self.levels.get_mut(k).ok_or(Error::Internal)? = levels;
            *counts.get_mut(p).ok_or(Error::Internal)? = count;
            coded.set_coded(p, count != 0);
        }
        Ok(cheap_score)
    }
}

impl Chroma {
    fn empty() -> Self {
        Self {
            mode: 0,
            levels: [[[0; 16]; 4]; 2],
            dc: [[0; 4]; 2],
            tiles: [Tile::empty(), Tile::empty()],
        }
    }

    fn intra(
        &mut self,
        base: &[Tile; 2],
        source: &[Tile; 2],
        a: IntraAvail,
        mode: u8,
        qp: u8,
    ) -> Result<()> {
        self.tiles.clone_from(base);
        for tile in &mut self.tiles {
            tile.prediction(0, 0, 8, a, mode)?;
        }
        self.code(source, qp, t::Quant::chroma_intra(qp)?)?;
        self.mode = mode;
        Ok(())
    }

    fn residual(&mut self, source: &[Tile; 2], qp: u8) -> Result<()> {
        self.mode = 0;
        self.code(source, qp, t::Quant::chroma_inter(qp)?)
    }

    fn code(&mut self, source: &[Tile; 2], qp: u8, quant: &t::Quant) -> Result<()> {
        let mut sums = [[0; 4]; 2];
        let mut blocks = [t::Forward::ZERO; 4];
        for (((tile, original), sums), levels) in self
            .tiles
            .iter()
            .zip(source)
            .zip(&mut sums)
            .zip(&mut self.levels)
        {
            tile.forward_chroma(original, &mut blocks)?;
            for ((sum, levels), coefficients) in sums.iter_mut().zip(levels).zip(&blocks) {
                *sum = coefficients.dc();
                *levels = quant.levels(coefficients, true);
            }
        }
        self.finish(&sums, qp, quant)
    }

    fn finish(&mut self, sums: &[[i32; 4]; 2], qp: u8, quant: &t::Quant) -> Result<()> {
        for (((tile, &sums), dc_levels), blocks) in self
            .tiles
            .iter_mut()
            .zip(sums)
            .zip(&mut self.dc)
            .zip(&self.levels)
        {
            let (levels, dc) = quant.chroma_dc(sums, qp)?;
            *dc_levels = levels;
            for (k, (levels, &dc)) in blocks.iter().zip(&dc).enumerate() {
                tile.reconstruct(k % 2 * 4, k / 2 * 4, levels, quant, Some(dc))?;
            }
        }
        Ok(())
    }
}

#[cfg(test)]
fn intra16(base: &Tile, source: &Tile, a: IntraAvail, mode: u8, qp: u8) -> Result<Luma> {
    let mut out = Luma::empty();
    out.intra16(base, source, a, mode, qp)?;
    Ok(out)
}

#[cfg(test)]
fn chroma(base: &[Tile; 2], source: &[Tile; 2], a: IntraAvail, mode: u8, qp: u8) -> Result<Chroma> {
    let mut out = Chroma::empty();
    out.intra(base, source, a, mode, qp)?;
    Ok(out)
}

#[cfg(test)]
fn chroma_reconstruct(
    base: &[Tile; 2],
    sums: &[[i32; 4]; 2],
    levels: [[[i32; 16]; 4]; 2],
    qp: u8,
) -> Result<Chroma> {
    let mut out = Chroma {
        mode: 0,
        levels,
        dc: [[0; 4]; 2],
        tiles: base.clone(),
    };
    out.finish(sums, qp, t::Quant::chroma_inter(qp)?)?;
    Ok(out)
}

#[cfg(test)]
fn intra4(
    base: &Tile,
    source: &Tile,
    a: IntraAvail,
    qp: u8,
    top: Option<&Neighbour>,
    left: Option<&Neighbour>,
    trials: Trials,
) -> Result<(u64, Luma)> {
    let mut out = Luma::empty();
    let contexts = cabac::Contexts::new(qp, usize::from(top.is_some() || left.is_some()))?;
    let score = out.intra4(
        base,
        source,
        a,
        IntraWeight { qp, compact: false },
        (top, left, &contexts),
        trials,
    )?;
    Ok((score, out))
}

#[cfg_attr(test, derive(Clone))]
pub(crate) struct FramePlane {
    data: Vec<u8>,
    width: usize,
    height: usize,
}
impl FramePlane {
    fn new(width: usize, height: usize) -> Result<Self> {
        Ok(Self {
            data: zeros(width * height)?,
            width,
            height,
        })
    }
    #[cfg(test)]
    fn sample(&self, x: i32, y: i32) -> Result<u8> {
        self.data
            .get(
                y.clamp(0, self.height as i32 - 1) as usize * self.width
                    + x.clamp(0, self.width as i32 - 1) as usize,
            )
            .copied()
            .ok_or(Error::Internal)
    }
    #[cfg(test)]
    fn tiles(&self, source: Plane<'_>, x: usize, y: usize, n: usize) -> Result<(Tile, Tile)> {
        let mut base = Tile::empty();
        let mut input = Tile::empty();
        if y != 0 {
            for i in 0..(n * 2).min(self.width - x) {
                *base.0.get_mut(ORIGIN - STRIDE + i).ok_or(Error::Internal)? = *self
                    .data
                    .get((y - 1) * self.width + x + i)
                    .ok_or(Error::Internal)?;
            }
        }
        if x != 0 {
            for j in 0..n {
                *base
                    .0
                    .get_mut(ORIGIN - 1 + j * STRIDE)
                    .ok_or(Error::Internal)? = *self
                    .data
                    .get((y + j) * self.width + x - 1)
                    .ok_or(Error::Internal)?;
            }
        }
        if x != 0 && y != 0 {
            *base.0.get_mut(ORIGIN - STRIDE - 1).ok_or(Error::Internal)? = *self
                .data
                .get((y - 1) * self.width + x - 1)
                .ok_or(Error::Internal)?;
        }
        for j in 0..n {
            for i in 0..n {
                *input.0.get_mut(Tile::at(i, j)).ok_or(Error::Internal)? =
                    source.sample(x + i, y + j)?;
            }
        }
        Ok((base, input))
    }
    fn commit(&mut self, tile: &Tile, x: usize, y: usize, n: usize) -> Result<()> {
        for j in 0..n {
            let start = (y + j) * self.width + x;
            let at = Tile::at(0, j);
            self.data
                .get_mut(start..start + n)
                .ok_or(Error::Internal)?
                .copy_from_slice(tile.0.get(at..at + n).ok_or(Error::Internal)?);
        }
        Ok(())
    }

    fn commit_candidate(
        &mut self,
        candidate: &Candidate,
        component: usize,
        mx: usize,
        my: usize,
    ) -> Result<()> {
        let (tile, n) = if component == 0 {
            (&candidate.luma.tile, 16)
        } else {
            (
                candidate
                    .chroma
                    .tiles
                    .get(component - 1)
                    .ok_or(Error::Internal)?,
                8,
            )
        };
        self.commit(tile, mx * n, my * n, n)
    }

    fn filter_rows(
        &mut self,
        qp: u8,
        component: usize,
        rows: std::ops::Range<usize>,
        mb_width: usize,
        candidates: &[OnceLock<Slot>],
    ) -> Result<()> {
        deblock::rows(
            &mut self.data,
            self.width,
            if component == 0 { qp } else { t::chroma_qp(qp) },
            component != 0,
            rows,
            |mx, my| {
                candidates
                    .get(my * mb_width + mx)
                    .and_then(OnceLock::get)
                    .map(|candidate| &candidate.edges)
                    .ok_or(Error::Internal)
            },
        )
    }
}

#[derive(Clone, Default, PartialEq, Eq, PartialOrd, Ord)]
struct CandidateKey {
    cost: u64,
    rate: u32,
    not_skip: bool,
    partitions: usize,
    motion: [Mv; 16],
    mode: u32,
    subshapes: [u8; 4],
    intra_mode: u8,
    chroma_mode: u8,
    #[cfg(test)]
    bits: usize,
}

#[derive(Clone)]
struct Candidate {
    key: CandidateKey,
    luma: Luma,
    chroma: Chroma,
    inter: Option<inter::Inter>,
    state: Neighbour,
    edges: deblock::Strengths,
    nonzero: u16,
}

impl Candidate {
    /// Gives a candidate that cannot win the largest cost.
    fn prune(&mut self) {
        #[cfg(test)]
        tests::PRUNED.with(|count| count.set(count.get() + 1));
        self.key.cost = u64::MAX;
    }

    fn empty() -> Self {
        Self {
            key: CandidateKey::default(),
            luma: Luma::empty(),
            chroma: Chroma::empty(),
            inter: None,
            state: Neighbour::default(),
            edges: [[0; 4]; 2],
            nonzero: 0,
        }
    }

    fn deblocking_side(&self) -> deblock::Side<'_> {
        deblock::Side {
            motion: &self.state.motion,
            nonzero: self.nonzero,
        }
    }
}

#[derive(Clone)]
struct Slot(Box<[Candidate; 1]>);

impl Slot {
    fn new() -> Result<Self> {
        let count = 1;
        #[cfg(test)]
        let count = if crate::tests::SLOT_RESERVE_REFUSED.get() {
            usize::MAX
        } else {
            count
        };
        let mut slot = Vec::new();
        slot.try_reserve_exact(count)
            .map_err(|_| Error::Allocation)?;
        slot.push(Candidate::empty());
        slot.into_boxed_slice()
            .try_into()
            .map(Self)
            .map_err(|_| Error::Internal)
    }
}

impl std::ops::Deref for Slot {
    type Target = Candidate;

    fn deref(&self) -> &Candidate {
        let [candidate] = &*self.0;
        candidate
    }
}

impl std::ops::DerefMut for Slot {
    fn deref_mut(&mut self) -> &mut Candidate {
        let [candidate] = &mut *self.0;
        candidate
    }
}

pub(crate) use cabac::Mb as CodedMb;

/// Emptied picture-sized tables, kept so that a later picture reuses their
/// memory instead of returning it to the system and faulting it in again.
pub(crate) struct Tables<T>(Mutex<Vec<Vec<T>>>);

impl<T> Default for Tables<T> {
    fn default() -> Self {
        Self(Mutex::default())
    }
}

impl<T> Tables<T> {
    /// An empty table with room for `len` entries.
    pub(crate) fn take(&self, len: usize) -> Result<Vec<T>> {
        let spare = self.0.lock().map_err(|_| Error::Internal)?.pop();
        let mut table = spare.unwrap_or_default();
        table
            .try_reserve_exact(len)
            .map_err(|_| Error::Allocation)?;
        Ok(table)
    }

    pub(crate) fn recycle(&self, mut table: Vec<T>) {
        table.clear();
        if let Ok(mut spares) = self.0.lock()
            && spares.try_reserve(1).is_ok()
        {
            spares.push(table);
        }
    }
}

#[derive(Default)]
pub(crate) struct Spares(Mutex<Vec<Slot>>);

impl Spares {
    fn take(&self) -> Result<Slot> {
        let spare = self.0.lock().map_err(|_| Error::Internal)?.pop();
        match spare {
            Some(spare) => Ok(spare),
            None => Slot::new(),
        }
    }

    fn recycle(&self, candidates: Vec<OnceLock<Slot>>) -> Result<()> {
        let mut spares = self.0.lock().map_err(|_| Error::Internal)?;
        if spares.try_reserve(candidates.len()).is_ok() {
            spares.extend(candidates.into_iter().filter_map(OnceLock::into_inner));
        }
        Ok(())
    }
}

struct Slots {
    slots: [Slot; 2],
    best: Option<bool>,
}

impl Slots {
    fn new(spares: &Spares) -> Result<Self> {
        Ok(Self {
            slots: [spares.take()?, spares.take()?],
            best: None,
        })
    }

    fn clear(&mut self) {
        self.best = None;
    }

    fn best(&self) -> Option<&Candidate> {
        let [first, second] = &self.slots;
        self.best
            .map(|in_second| if in_second { second } else { first })
            .map(|slot| &**slot)
    }

    fn best_mut(&mut self) -> Option<&mut Candidate> {
        let [first, second] = &mut self.slots;
        self.best
            .map(|in_second| if in_second { second } else { first })
            .map(|slot| &mut **slot)
    }

    fn publish(&mut self, spare: Slot) -> Option<Slot> {
        let in_second = self.best.take()?;
        let [first, second] = &mut self.slots;
        Some(std::mem::replace(
            if in_second { second } else { first },
            spare,
        ))
    }

    fn trial(&mut self) -> &mut Candidate {
        let [first, second] = &mut self.slots;
        if self.best == Some(false) {
            second
        } else {
            first
        }
    }

    fn keep(&mut self) {
        let in_second = self.best == Some(false);
        let [first, second] = &self.slots;
        let (trial, best) = if in_second {
            (second, first)
        } else {
            (first, second)
        };
        if self.best.is_none() || trial.key < best.key {
            self.best = Some(in_second);
        }
    }
}

struct Workspace {
    slots: Option<Slots>,
    motions: inter::Motions,
    prediction: levels::Prediction,
    scratch: Tile,
    eight: eight::Eight,
    contexts: Option<cabac::Contexts>,
    /// The initial context states of the last slice QP and table, that
    /// each row starts from.
    initial: Option<((u8, usize), cabac::Contexts)>,
}

impl Default for Workspace {
    fn default() -> Self {
        Self {
            slots: None,
            motions: inter::Motions::new(),
            prediction: levels::Prediction::empty(),
            scratch: Tile::empty(),
            eight: eight::Eight::new(),
            contexts: None,
            initial: None,
        }
    }
}

#[derive(Clone, Copy)]
struct Decision<'a> {
    source: &'a Tile,
    csources: &'a [Tile; 2],
    context: MbContext<'a>,
    contexts: &'a cabac::Contexts,
    qp: u8,
    /// Weighs intra bits higher: see [`IntraWeight`].
    compact: bool,
    /// Weighs motion bits higher, for a [`Brightness::Shifted`] picture.
    shifted: bool,
    #[cfg(test)]
    pending_skip: u32,
}

impl Decision<'_> {
    fn intra_weight(&self) -> IntraWeight {
        IntraWeight {
            qp: self.qp,
            compact: self.compact,
        }
    }

    /// The rate-distortion cost of `distortion` and `rate` in 1/256 bit.
    fn cost(&self, distortion: u64, rate: u32) -> Result<u64> {
        let weight = if self.context.p_slice {
            t::rate_weight(self.qp)?
        } else {
            self.intra_weight().squared()?
        };
        Ok(512 * u64::from(cabac::BIT) * distortion + weight * u64::from(rate))
    }

    /// Codes the bins of a macroblock with coded block pattern `patterns`
    /// into `bins`, and returns what later macroblocks read from it.
    fn walk(
        &self,
        bins: &mut impl Syntax,
        luma: &Luma,
        chroma: &Chroma,
        inter: Option<&inter::Inter>,
        patterns: (u8, u8),
    ) -> Result<cabac::Mb> {
        let n = self.context.cabac();
        let skip = inter.is_some_and(|i| i.skip);
        if self.context.p_slice {
            bins.skip(n, skip);
        }
        if skip {
            return Ok(cabac::Mb::skipped(self.context.b_slice));
        }
        bins.macroblock(luma, chroma, inter, n, self.context, patterns)
    }

    /// The CABAC rate of a macroblock from this decision's context states,
    /// read without adapting them so that the rates of its blocks add up, and
    /// what later macroblocks read from it.
    fn rate(
        &self,
        luma: &Luma,
        chroma: &Chroma,
        inter: Option<&inter::Inter>,
        patterns: (u8, u8),
    ) -> Result<(u32, cabac::Mb)> {
        let mut estimate = self.contexts.estimate();
        let mb = self.walk(&mut estimate, luma, chroma, inter, patterns)?;
        Ok((estimate.rate, mb))
    }

    #[cfg(test)]
    fn candidate(
        &self,
        luma: Luma,
        chroma: Chroma,
        inter: Option<inter::Inter>,
        choice: u8,
    ) -> Result<Candidate> {
        let mut candidate = Candidate {
            key: CandidateKey::default(),
            luma,
            chroma,
            inter,
            state: Neighbour::default(),
            edges: [[0; 4]; 2],
            nonzero: 0,
        };
        self.score(&mut candidate, choice, None)?;
        Ok(candidate)
    }

    fn luma_error(&self, luma: &Luma) -> Result<u64> {
        luma.tile.error(self.source, 0, 0, 16)
    }

    fn chroma_error(&self, chroma: &Chroma) -> Result<u64> {
        let mut error = 0;
        for (tile, source) in chroma.tiles.iter().zip(self.csources) {
            error += tile.error(source, 0, 0, 8)?;
        }
        Ok(error)
    }

    /// Whether `distortion` alone costs more than `ceiling` leaves.
    fn exceeds(&self, distortion: u64, ceiling: Option<Ceiling>) -> Result<bool> {
        Ok(match ceiling {
            Some(ceiling) => self.cost(distortion, 0)? > ceiling.residual(),
            None => false,
        })
    }

    /// Scores `candidate` as [`Decision::score_with`] does, measuring its
    /// distortion.
    fn score(&self, candidate: &mut Candidate, choice: u8, ceiling: Option<Ceiling>) -> Result<()> {
        let distortion =
            self.luma_error(&candidate.luma)? + self.chroma_error(&candidate.chroma)?;
        self.score_with(candidate, distortion, choice, ceiling)
    }

    /// Scores `candidate`, whose reconstruction differs from the source by
    /// `distortion`, or gives it the largest cost when it costs more than the
    /// best of `ceiling`, without checking that a losing candidate may be
    /// coded.
    fn score_with(
        &self,
        candidate: &mut Candidate,
        distortion: u64,
        choice: u8,
        ceiling: Option<Ceiling>,
    ) -> Result<()> {
        #[cfg(test)]
        {
            if candidate.inter.is_none() {
                tests::INTRA_PAIRS.with(|count| count.set(count.get() + 1));
            }
            assert_eq!(
                distortion,
                self.reference_error(&candidate.luma, &candidate.chroma)
            );
        }
        let inter = candidate.inter.as_ref();
        let skip = inter.is_some_and(|i| i.skip);
        let intra16 = inter.is_none() && candidate.luma.mode.is_some();
        let (luma, chroma) = (&candidate.luma, &candidate.chroma);
        if !enabled(Shortcut::LateAdmission) {
            let packed = pack(luma, chroma, intra16);
            admit(&packed, luma, chroma, inter, self.context)?;
        }
        let ceiling = ceiling.filter(|_| enabled(Shortcut::Pruning));
        if self.exceeds(distortion, ceiling)? {
            candidate.prune();
            return Ok(());
        }
        let (packed, (patterns, nonzero)) = if skip {
            (Packed::EMPTY, ((0, 0), 0))
        } else {
            let packed = pack(luma, chroma, intra16);
            let summary = summarise(&packed, luma, chroma, intra16);
            (packed, summary)
        };
        if let Some(ceiling) = ceiling
            && self.cost(distortion, sign_rate(nonzero))? > ceiling.residual()
        {
            candidate.prune();
            return Ok(());
        }
        let mut estimate = self.contexts.estimate();
        estimate.packed = Some(&packed);
        let mb = self.walk(&mut estimate, luma, chroma, inter, patterns)?;
        let rate = estimate.rate;
        let cost = self.cost(distortion, rate)?;
        if ceiling.is_some_and(|ceiling| cost > ceiling.best) {
            candidate.prune();
            return Ok(());
        }
        let state = admit(&packed, luma, chroma, inter, self.context).and_then(|()| {
            Ok(Neighbour {
                motion: inter
                    .map(inter::Inter::motion)
                    .transpose()?
                    .unwrap_or_default(),
                modes: (inter.is_none() && !intra16).then_some(candidate.luma.modes),
                ..Neighbour::default()
            })
        });
        #[cfg(test)]
        let bits = {
            let mut writer = Bits::new(usize::MAX);
            let written = (|| {
                if self.context.p_slice {
                    writer.ue(self.pending_skip + u32::from(skip))?;
                }
                macroblock(
                    &mut writer,
                    &candidate.luma,
                    &candidate.chroma,
                    inter,
                    self.context,
                )
            })();
            let fields = |state: &Result<Neighbour>| {
                state
                    .as_ref()
                    .map(|state| (state.modes, state.motion))
                    .map_err(|error| *error)
            };
            assert_eq!(fields(&state), fields(&written));
            if let Ok(written) = &written
                && !skip
            {
                assert_eq!(
                    Residuals::new(&candidate.luma, &candidate.chroma, intra16)
                        .map(|residuals| residuals.counts()),
                    Ok(written.counts)
                );
            }
            writer.len
        };
        let mut state = state?;
        state.cabac = mb;
        let (count, code, shapes) = if let Some(i) = inter {
            (
                i.len,
                i.layout.code(),
                match i.layout {
                    motion::Layout::Sub(s) => s,
                    _ => [0; 4],
                },
            )
        } else {
            (if choice == 4 { 16 } else { 1 }, 5, [0; 4])
        };
        candidate.key = CandidateKey {
            cost,
            rate,
            not_skip: !skip,
            partitions: count,
            motion: if inter.is_some() {
                state.motion.vectors
            } else {
                [Mv::default(); 16]
            },
            mode: code,
            subshapes: shapes,
            intra_mode: choice,
            chroma_mode: candidate.chroma.mode,
            #[cfg(test)]
            bits,
        };
        candidate.state = state;
        Ok(())
    }

    fn ranked_modes(
        &self,
        scratch: &mut Candidate,
        base: &Tile,
        cbases: &[Tile; 2],
        a: IntraAvail,
    ) -> Result<(Ranked, Ranked)> {
        Ok((
            self.ranked_luma(&mut scratch.luma.tile, base, a)?,
            self.ranked_chroma(&mut scratch.chroma.tiles, cbases, a)?,
        ))
    }

    fn ranked_luma(&self, tile: &mut Tile, base: &Tile, a: IntraAvail) -> Result<Ranked> {
        let mut ranked = [UNRANKED; 4];
        tile.clone_from(base);
        for (mode, slot) in (0..4).zip(&mut ranked) {
            if legal(mode, 16, a) {
                tile.prediction(0, 0, 16, a, mode)?;
                *slot = (tile.satd(self.source, 0, 0, 16)?, mode);
            }
        }
        ranked.sort_unstable();
        Ok(ranked)
    }

    fn ranked_chroma(
        &self,
        tiles: &mut [Tile; 2],
        bases: &[Tile; 2],
        a: IntraAvail,
    ) -> Result<Ranked> {
        let mut ranked = [UNRANKED; 4];
        tiles.clone_from(bases);
        for (mode, slot) in (0..4).zip(&mut ranked) {
            if legal(mode, 8, a) {
                let mut rate = self.contexts.estimate();
                rate.chroma_mode(mode, self.context.cabac());
                let mut score = self.intra_weight().satd()?.cost(rate.rate);
                for (tile, source) in tiles.iter_mut().zip(self.csources) {
                    tile.prediction(0, 0, 8, a, mode)?;
                    score += tile.satd(source, 0, 0, 8)?;
                }
                *slot = (score, mode);
            }
        }
        ranked.sort_unstable();
        Ok(ranked)
    }

    /// The largest SATD of the best intra 16x16 mode at which an intra
    /// candidate is coded beside the inter candidate `best`. One whose chroma
    /// is coded sets no limit, because intra may predict chroma better.
    fn intra_limit(&self, scope: IntraScope, best: Option<&Candidate>) -> u64 {
        let (IntraScope::Quick(Some(rank)), Some(best)) = (scope, best) else {
            return u64::MAX;
        };
        let or = |v: u64, d: u64| if v == 0 { d * 100 } else { v };
        let margin = if self.context.b_slice {
            or(lab().IB, B_INTRA_INTER_MARGIN)
        } else {
            or(lab().IP, P_INTRA_INTER_MARGIN)
        };
        if best.state.cabac.patterns().1 != 0 && lab().IU == 0 {
            u64::MAX
        } else {
            let margin = if best.state.cabac.patterns().1 != 0 {
                margin * lab().IU / 100
            } else {
                margin
            };
            rank.saturating_mul(margin) / 100
        }
    }

    fn quick_intra(
        &self,
        slot: &mut Candidate,
        base: &Tile,
        cbases: &[Tile; 2],
        a: IntraAvail,
        scope: IntraScope,
        (ceiling, limit): (Option<Ceiling>, u64),
    ) -> Result<()> {
        let luma = *self
            .ranked_luma(&mut slot.luma.tile, base, a)?
            .first()
            .filter(|r| **r != UNRANKED)
            .ok_or(Error::Internal)?;
        if luma.0 > limit {
            slot.inter = None;
            slot.prune();
            return Ok(());
        }
        let luma_mode = luma.1;
        let chroma_mode = self
            .ranked_chroma(&mut slot.chroma.tiles, cbases, a)?
            .first()
            .filter(|r| **r != UNRANKED)
            .ok_or(Error::Internal)?
            .1;
        let trial = match scope {
            IntraScope::Quick(rank) | IntraScope::Unlimited(rank) => rank.is_none_or(|rank| {
                rank.saturating_mul(if lab().I4 == 0 {
                    100 * INTRA4_INTER_MARGIN
                } else {
                    lab().I4
                }) > luma.0 * 100
            }),
            _ => false,
        };
        let four = if trial {
            Some(slot.luma.intra4(
                base,
                self.source,
                a,
                self.intra_weight(),
                (self.context.top, self.context.left, self.contexts),
                Trials::Cheap,
            )?)
        } else {
            None
        };
        let choice = match four {
            Some(score) if score < luma.0 => 4,
            _ => {
                slot.luma
                    .intra16(base, self.source, a, luma_mode, self.qp)?;
                luma_mode
            }
        };
        slot.chroma
            .intra(cbases, self.csources, a, chroma_mode, t::chroma_qp(self.qp))?;
        slot.inter = None;
        self.score(slot, choice, ceiling)
    }

    fn intra(
        &self,
        slots: &mut Slots,
        base: &Tile,
        cbases: &[Tile; 2],
        a: IntraAvail,
        scope: IntraScope,
        refusal: &mut Error,
    ) -> Result<()> {
        if scope == IntraScope::None {
            return Ok(());
        }
        let exhaustive = scope == IntraScope::Exhaustive;
        let floor = if self.context.p_slice {
            let mut floor = self.contexts.estimate();
            floor.skip(self.context.cabac(), false);
            floor.intra_floor(self.context.b_slice);
            self.cost(0, floor.rate)?
        } else {
            0
        };
        if !exhaustive
            && enabled(Shortcut::Floors)
            && slots
                .best()
                .is_some_and(|candidate| candidate.key.cost < floor)
        {
            return Ok(());
        }
        if !exhaustive {
            let bounds = (ceiling(slots, floor), self.intra_limit(scope, slots.best()));
            match self.quick_intra(slots.trial(), base, cbases, a, scope, bounds) {
                Ok(()) => {
                    slots.keep();
                    return Ok(());
                }
                Err(Error::Coefficient | Error::Syntax) => {}
                Err(Error::MacroblockLimit) => *refusal = Error::MacroblockLimit,
                Err(err) => return Err(err),
            }
        }
        if exhaustive {
            self.complete(slots, base, cbases, a, (true, floor), refusal)?;
            if slots.best().is_some() {
                return Ok(());
            }
        }
        self.complete(slots, base, cbases, a, (false, floor), refusal)
    }

    fn complete(
        &self,
        slots: &mut Slots,
        base: &Tile,
        cbases: &[Tile; 2],
        a: IntraAvail,
        (shortlist, floor): (bool, u64),
        refusal: &mut Error,
    ) -> Result<()> {
        let (limit, (lumas, chroma_ranks)) = if shortlist {
            (
                FINALISTS,
                self.ranked_modes(slots.trial(), base, cbases, a)?,
            )
        } else {
            let order = |n| {
                [0, 1, 2, 3].map(|mode| {
                    if legal(mode, n, a) {
                        (0, mode)
                    } else {
                        UNRANKED
                    }
                })
            };
            (usize::MAX, (order(16), order(8)))
        };
        let mut chromas: [Option<Chroma>; 4] = [None, None, None, None];
        let mut chroma_errors = [0; 4];
        let mut filled = 0;
        for &(_, mode) in chroma_ranks.iter().filter(|r| **r != UNRANKED) {
            if filled == limit {
                break;
            }
            let (Some(slot), Some(error)) =
                (chromas.get_mut(filled), chroma_errors.get_mut(filled))
            else {
                break;
            };
            let chroma = slot.get_or_insert_with(Chroma::empty);
            match chroma.intra(cbases, self.csources, a, mode, t::chroma_qp(self.qp)) {
                Ok(()) => {
                    *error = self.chroma_error(chroma)?;
                    filled += 1;
                }
                Err(Error::Coefficient) => *slot = None,
                Err(err) => return Err(err),
            }
        }
        let mut sixteens = 0;
        let mut luma = Luma::empty();
        let choices = lumas
            .iter()
            .filter(|r| **r != UNRANKED)
            .map(|r| r.1)
            .chain([4]);
        for choice in choices {
            let coded = if choice == 4 {
                luma.intra4(
                    base,
                    self.source,
                    a,
                    self.intra_weight(),
                    (self.context.top, self.context.left, self.contexts),
                    if shortlist {
                        Trials::Shortlist
                    } else {
                        Trials::Every
                    },
                )
                .map(|_| ())
            } else {
                if sixteens == limit {
                    continue;
                }
                luma.intra16(base, self.source, a, choice, self.qp)
            };
            match coded {
                Ok(()) => {}
                Err(Error::Coefficient) => continue,
                Err(err) => return Err(err),
            }
            if choice != 4 {
                sixteens += 1;
            }
            let luma_error = self.luma_error(&luma)?;
            for (chroma, chroma_error) in chromas.iter().flatten().zip(chroma_errors) {
                let ceiling = ceiling(slots, floor);
                let distortion = luma_error + chroma_error;
                if enabled(Shortcut::Pruning) && self.exceeds(distortion, ceiling)? {
                    #[cfg(test)]
                    self.assert_loses(&luma, chroma, ceiling);
                    continue;
                }
                let slot = slots.trial();
                slot.luma.clone_from(&luma);
                slot.chroma.clone_from(chroma);
                slot.inter = None;
                match self.score_with(slot, distortion, choice, ceiling) {
                    Ok(()) => slots.keep(),
                    Err(Error::Coefficient | Error::Syntax) => continue,
                    Err(Error::MacroblockLimit) => {
                        *refusal = Error::MacroblockLimit;
                        continue;
                    }
                    Err(err) => return Err(err),
                }
            }
        }
        Ok(())
    }
}

#[cfg(test)]
impl Slots {
    fn seeded(candidate: Option<Candidate>) -> Result<Self> {
        let mut slots = Self::new(&Spares::default())?;
        if let Some(candidate) = candidate {
            *slots.trial() = candidate;
            slots.keep();
        }
        Ok(slots)
    }
}

#[cfg(test)]
impl Decision<'_> {
    fn quick(
        &self,
        base: &Tile,
        cbases: &[Tile; 2],
        a: IntraAvail,
        scope: IntraScope,
    ) -> Result<Candidate> {
        let mut candidate = Candidate::empty();
        self.quick_intra(&mut candidate, base, cbases, a, scope, (None, u64::MAX))?;
        Ok(candidate)
    }

    fn intra_best(
        &self,
        base: &Tile,
        cbases: &[Tile; 2],
        a: IntraAvail,
        scope: IntraScope,
        best: &mut Option<Candidate>,
        refusal: &mut Error,
    ) -> Result<()> {
        let mut slots = Slots::seeded(best.take())?;
        let result = self.intra(&mut slots, base, cbases, a, scope, refusal);
        *best = slots.best().cloned();
        result
    }
}

/// The cost that the distortion of a candidate whose rate is at least the
/// rate of `floor` must not pass to beat the best candidate of `slots`.
/// The least rate of the levels of `nonzero` coefficients: one bypass sign
/// bin each.
fn sign_rate(nonzero: usize) -> u32 {
    u32::try_from(nonzero).map_or(u32::MAX, |n| n.saturating_mul(cabac::BIT))
}

/// The cost of the best candidate so far, and the least cost of the syntax
/// of a candidate beside its residual.
#[derive(Clone, Copy)]
struct Ceiling {
    best: u64,
    floor: u64,
}

impl Ceiling {
    /// The most that the distortion and residual of a candidate may cost
    /// to win.
    fn residual(self) -> u64 {
        self.best.saturating_sub(self.floor)
    }
}

fn ceiling(slots: &Slots, floor: u64) -> Option<Ceiling> {
    slots.best().map(|candidate| Ceiling {
        best: candidate.key.cost,
        floor,
    })
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum IntraScope {
    None,
    Sixteen,
    Quick(Option<u64>),
    /// Quick, whatever the lowest inter rank is.
    Unlimited(Option<u64>),
    Exhaustive,
}

impl IntraScope {
    fn unlimited(self) -> Self {
        match self {
            Self::Quick(rank) => Self::Unlimited(rank),
            scope => scope,
        }
    }
}

#[cfg(test)]
fn consider(best: &mut Option<Candidate>, candidate: Candidate) {
    if best.as_ref().is_none_or(|b| candidate.key < b.key) {
        *best = Some(candidate);
    }
}

pub(crate) struct EncodedPicture {
    pub(crate) nal: Vec<u8>,
    pub(crate) reconstruction: Vec<u8>,
    pub(crate) planes: [FramePlane; 3],
    pub(crate) motion: Vec<MotionMb>,
}

struct PictureSyntax {
    engine: cabac::Engine,
    coded: Vec<cabac::Mb>,
    overflow: bool,
    motion: Vec<MotionMb>,
}

impl PictureSyntax {
    fn row(
        &mut self,
        row: usize,
        candidates: &[OnceLock<Slot>],
        mb_width: usize,
        slice: syntax::Slice,
        mut planes: Option<&mut [FramePlane; 3]>,
    ) -> Result<()> {
        for address in row * mb_width..(row + 1) * mb_width {
            let candidate: &Candidate = candidates
                .get(address)
                .and_then(OnceLock::get)
                .ok_or(Error::Internal)?;
            let (mx, my) = (address % mb_width, address / mb_width);
            if !self.overflow {
                let context = rows::context(candidates, address, mb_width, slice)?;
                self.cabac(address, mb_width, candidate, context, slice.idr)?;
                self.engine.end_of_slice(address + 1 == candidates.len());
            }
            self.motion.push(candidate.state.motion);
            if let Some(planes) = planes.as_deref_mut() {
                for (component, plane) in planes.iter_mut().enumerate() {
                    plane.commit_candidate(candidate, component, mx, my)?;
                }
            }
        }
        Ok(())
    }

    fn cabac(
        &mut self,
        address: usize,
        mb_width: usize,
        candidate: &Candidate,
        context: MbContext<'_>,
        idr: bool,
    ) -> Result<()> {
        let neighbours = cabac::Neighbours {
            left: if address % mb_width != 0 {
                Some(self.coded.get(address - 1).ok_or(Error::Internal)?)
            } else {
                None
            },
            top: if address >= mb_width {
                Some(self.coded.get(address - mb_width).ok_or(Error::Internal)?)
            } else {
                None
            },
            b: context.b_slice,
            active: context.active,
        };
        let inter = candidate.inter.as_ref();
        let skip = inter.is_some_and(|i| i.skip);
        if !idr {
            self.engine.skip(neighbours, skip);
        }
        let coded = if skip {
            cabac::Mb::skipped(context.b_slice)
        } else {
            let start = self.engine.position();
            let coded = self.engine.macroblock(
                &candidate.luma,
                &candidate.chroma,
                inter,
                neighbours,
                context,
                candidate.state.cabac.patterns(),
            )?;
            if self.engine.bits_since(start) > cabac::MAX_MACROBLOCK_BITS {
                #[cfg(test)]
                if !self.overflow {
                    tests::OVERFLOWS.with(|count| count.set(count.get() + 1));
                }
                self.overflow = true;
            }
            coded
        };
        if self.coded.len() == self.coded.capacity() {
            return Err(Error::Internal);
        }
        self.coded.push(coded);
        Ok(())
    }
}

fn cavlc_slice(
    e: &Encoder,
    slice: syntax::Slice,
    candidates: &[OnceLock<Slot>],
    mb_width: usize,
) -> Result<Vec<u8>> {
    let mut writer = Bits::new(e.limits.access_unit_bytes);
    syntax::slice(&mut writer, e, slice, false)?;
    let mut pending_skip = 0;
    for (address, candidate) in candidates.iter().enumerate() {
        let candidate = candidate.get().ok_or(Error::Internal)?;
        let context = rows::context(candidates, address, mb_width, slice)?;
        let inter = candidate.inter.as_ref();
        if !slice.idr {
            if inter.is_some_and(|i| i.skip) {
                pending_skip += 1;
            } else {
                writer.ue(pending_skip)?;
                pending_skip = 0;
            }
        }
        macroblock(
            &mut writer,
            &candidate.luma,
            &candidate.chroma,
            inter,
            context,
        )?;
    }
    if pending_skip != 0 {
        writer.ue(pending_skip)?;
    }
    writer.nal(slice.nal_header())
}

struct PlaneRows<'a> {
    plane: FramePlane,
    next_row: usize,
    reference: Option<frame::Rows<'a>>,
}

impl PlaneRows<'_> {
    fn advance(
        &mut self,
        e: &Encoder,
        slice: syntax::Slice,
        candidates: &[OnceLock<Slot>],
        component: usize,
    ) -> Result<()> {
        let width = e.coded_width / 16;
        while self.next_row < e.coded_height / 16 {
            let row = self.next_row;
            if candidates
                .get((row + 1) * width - 1)
                .and_then(OnceLock::get)
                .is_none()
            {
                break;
            }
            for mx in 0..width {
                let candidate = candidates
                    .get(row * width + mx)
                    .and_then(OnceLock::get)
                    .ok_or(Error::Internal)?;
                self.plane.commit_candidate(candidate, component, mx, row)?;
            }
            if e.settings.deblocking == Deblocking::Enabled {
                self.plane
                    .filter_rows(slice.qp, component, row..row + 1, width, candidates)?;
            }
            self.next_row += 1;
        }
        if let Some(reference) = &mut self.reference {
            let end = if self.next_row == e.coded_height / 16 {
                self.plane.height
            } else {
                (self.next_row * self.plane.height / (e.coded_height / 16))
                    .saturating_sub(DEBLOCKED_SIDE)
            };
            reference.take(&self.plane, end)?;
        }
        Ok(())
    }
}

/// One picture to code: its source, slice, reference pictures, co-located
/// motion and search seeds, spare planes for its reconstruction, and the
/// reference store it fills when it is a reference picture.
pub(crate) struct Job<'a> {
    pub(crate) input: Picture<'a>,
    pub(crate) slice: syntax::Slice,
    pub(crate) refs: inter::Refs<'a>,
    /// The distance in output order from each list 0 picture.
    pub(crate) distances: [u32; crate::api::REFERENCES],
    pub(crate) colocated: &'a [MotionMb],
    pub(crate) hints: &'a [MotionMb],
    pub(crate) spare: Option<[FramePlane; 3]>,
    pub(crate) reference: Option<&'a mut Reference>,
}

/// Codes pictures that do not depend on each other, sharing the workers,
/// and returns those coded before the first that failed, in order, with that
/// picture's failure. With several workers the decision tables of every
/// picture are reserved before any is coded, and a refused reservation fails
/// them all. One worker codes them one at a time, so that each picture's
/// decisions are recycled before the next picture starts.
pub(crate) fn pictures(e: &Encoder, jobs: Vec<Job<'_>>) -> (Vec<EncodedPicture>, Result<()>) {
    let mut encoded = Vec::new();
    let failure = code(e, jobs, &mut encoded);
    (encoded, failure)
}

/// Codes one picture.
pub(crate) fn picture(e: &Encoder, job: Job<'_>) -> Result<EncodedPicture> {
    let mut encoded = Vec::new();
    code(e, vec![job], &mut encoded)?;
    encoded.pop().ok_or(Error::Internal)
}

/// [`pictures`] into `encoded`.
fn code(e: &Encoder, jobs: Vec<Job<'_>>, encoded: &mut Vec<EncodedPicture>) -> Result<()> {
    encoded
        .try_reserve_exact(jobs.len())
        .map_err(|_| Error::Allocation)?;
    if e.threads == 1 && jobs.len() > 1 {
        for job in jobs {
            encoded.push(picture(e, job)?);
        }
        return Ok(());
    }
    let luma = (e.coded_width, e.coded_height);
    let chroma = (e.coded_width / 2, e.coded_height / 2);
    let mb_width = e.coded_width / 16;
    let mb_height = e.coded_height / 16;
    let macroblocks = mb_width * mb_height;
    #[cfg(test)]
    tests::BRIGHTNESS.with_borrow_mut(|all| {
        all.extend(
            jobs.iter()
                .map(|job| (job.slice.order, job.slice.brightness)),
        );
    });
    #[cfg(test)]
    let macroblocks = if crate::tests::MOTION_RESERVE_REFUSED.get() {
        usize::MAX
    } else {
        macroblocks
    };
    let count = jobs.len();
    let mut sources = Vec::new();
    let mut coding = Vec::new();
    let mut outputs = Vec::new();
    sources
        .try_reserve_exact(count)
        .map_err(|_| Error::Allocation)?;
    coding
        .try_reserve_exact(count)
        .map_err(|_| Error::Allocation)?;
    outputs
        .try_reserve_exact(count)
        .map_err(|_| Error::Allocation)?;
    let mut prepared = Ok(());
    for job in jobs {
        let setup = || -> Result<_> {
            let planes = match job.spare {
                Some(planes)
                    if planes
                        .iter()
                        .map(|p| (p.width, p.height))
                        .eq([luma, chroma, chroma]) =>
                {
                    planes
                }
                _ => [
                    FramePlane::new(luma.0, luma.1)?,
                    FramePlane::new(chroma.0, chroma.1)?,
                    FramePlane::new(chroma.0, chroma.1)?,
                ],
            };
            let motion = e.spare_motion.take(macroblocks)?;
            let mut writer = Bits::new(e.limits.access_unit_bytes);
            syntax::slice(&mut writer, e, job.slice, true)?;
            let coded = e.spare_coded.take(mb_width * mb_height)?;
            let output = PictureSyntax {
                engine: cabac::Engine::new(
                    job.slice.qp,
                    usize::from(!job.slice.idr),
                    e.limits.access_unit_bytes,
                )?,
                coded,
                overflow: false,
                motion,
            };
            Ok((writer, planes, output))
        };
        match setup() {
            Ok((writer, planes, output)) => {
                outputs.push(output);
                sources.push((
                    job.input,
                    job.slice,
                    rows::Sources {
                        refs: job.refs,
                        colocated: job.colocated,
                        hints: job.hints,
                        distances: job.distances,
                    },
                ));
                coding.push((writer, planes, job.reference));
            }
            Err(error) => {
                prepared = Err(error);
                break;
            }
        }
    }
    if sources.is_empty() {
        return prepared;
    }
    let slice_of = |picture: usize| {
        sources
            .get(picture)
            .map(|&(_, slice, _)| slice)
            .ok_or(Error::Internal)
    };
    let mut finished = Vec::new();
    finished
        .try_reserve_exact(count)
        .map_err(|_| Error::Allocation)?;
    let (candidates, decided, finishing) = if e.threads == 1 {
        let mut coding = coding;
        let (candidates, decided) = rows::decide(
            e,
            &sources,
            |picture, row, candidates| {
                let slice = slice_of(picture)?;
                let (_, planes, _) = coding.get_mut(picture).ok_or(Error::Internal)?;
                outputs.get_mut(picture).ok_or(Error::Internal)?.row(
                    row,
                    candidates,
                    mb_width,
                    slice,
                    Some(&mut *planes),
                )?;
                if row + 1 == mb_height && e.settings.deblocking == Deblocking::Enabled {
                    for (component, plane) in planes.iter_mut().enumerate() {
                        plane.filter_rows(
                            slice.qp,
                            component,
                            0..mb_height,
                            mb_width,
                            candidates,
                        )?;
                    }
                }
                Ok(())
            },
            |_, _| Ok(()),
        );
        let finishing = (|| {
            for ((writer, planes, reference), _) in coding.into_iter().zip(&candidates) {
                if let Some(reference) = reference {
                    for (mut rows, plane) in reference.rows().into_iter().zip(planes.iter()) {
                        rows.take(plane, plane.height)?;
                    }
                }
                finished.push((writer, planes));
            }
            Ok(())
        })();
        (candidates, decided, finishing)
    } else {
        let mut writers = Vec::new();
        let mut shared = Vec::new();
        writers
            .try_reserve_exact(count)
            .map_err(|_| Error::Allocation)?;
        shared
            .try_reserve_exact(count)
            .map_err(|_| Error::Allocation)?;
        for (writer, [y, cb, cr], reference) in coding {
            let [ry, rcb, rcr] = match reference {
                Some(reference) => reference.rows().map(Some),
                None => [None, None, None],
            };
            writers.push(writer);
            shared.push([(y, ry), (cb, rcb), (cr, rcr)].map(|(plane, reference)| {
                Mutex::new(PlaneRows {
                    plane,
                    next_row: 0,
                    reference,
                })
            }));
        }
        let (candidates, decided) = rows::decide(
            e,
            &sources,
            |picture, row, candidates| {
                outputs.get_mut(picture).ok_or(Error::Internal)?.row(
                    row,
                    candidates,
                    mb_width,
                    slice_of(picture)?,
                    None,
                )
            },
            |picture, candidates| {
                let slice = slice_of(picture)?;
                for (component, plane) in shared
                    .get(picture)
                    .ok_or(Error::Internal)?
                    .iter()
                    .enumerate()
                {
                    match plane.try_lock() {
                        Ok(mut plane) => plane.advance(e, slice, candidates, component)?,
                        Err(TryLockError::WouldBlock) => {}
                        Err(TryLockError::Poisoned(_)) => return Err(Error::Internal),
                    }
                }
                Ok(())
            },
        );
        let finishing = (|| {
            for ((picture, (writer, planes)), candidates) in
                writers.into_iter().zip(shared).enumerate().zip(&candidates)
            {
                let slice = slice_of(picture)?;
                let [y, cb, cr] =
                    planes.map(|plane| plane.into_inner().map_err(|_| Error::Internal));
                let mut planes = [y?, cb?, cr?];
                for (component, plane) in planes.iter_mut().enumerate() {
                    plane.advance(e, slice, candidates, component)?;
                    if plane.next_row != mb_height
                        || plane.reference.as_ref().is_some_and(|r| !r.complete())
                    {
                        return Err(Error::Internal);
                    }
                }
                finished.push((writer, planes.map(|plane| plane.plane)));
            }
            Ok(())
        })();
        (candidates, decided, finishing)
    };
    for (((picture, (writer, planes)), output), candidates) in finished
        .into_iter()
        .enumerate()
        .zip(outputs)
        .zip(candidates)
    {
        let slice = slice_of(picture)?;
        let reconstruction = if e.reconstructs {
            visible(e, &planes)?
        } else {
            Vec::new()
        };
        #[cfg(test)]
        let overflow = output.overflow || crate::tests::CAVLC.get();
        #[cfg(not(test))]
        let overflow = output.overflow;
        let nal = if overflow {
            cavlc_slice(e, slice, &candidates, mb_width)?
        } else {
            let (data, bins) = output.engine.finish()?;
            writer.cabac_nal(slice.nal_header(), &data, bins, mb_width * mb_height)?
        };
        e.spare_decisions.recycle(candidates)?;
        e.spare_coded.recycle(output.coded);
        encoded.push(EncodedPicture {
            nal,
            reconstruction,
            planes,
            motion: output.motion,
        });
    }
    finishing.and(decided).and(prepared)
}

/// The visible samples of `planes`, tightly packed.
fn visible(e: &Encoder, planes: &[FramePlane; 3]) -> Result<Vec<u8>> {
    let mut samples = Vec::new();
    samples
        .try_reserve_exact(e.settings.width * e.settings.height * 3 / 2)
        .map_err(|_| Error::Allocation)?;
    for (c, plane) in planes.iter().enumerate() {
        let scale = if c == 0 { 1 } else { 2 };
        let width = e.settings.width / scale;
        let height = e.settings.height / scale;
        if height > plane.height {
            return Err(Error::Internal);
        }
        for y in 0..height {
            samples.extend_from_slice(
                plane
                    .data
                    .get(y * plane.width..y * plane.width + width)
                    .ok_or(Error::Internal)?,
            );
        }
    }
    Ok(samples)
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::indexing_slicing)]
mod tests {
    use super::*;
    use crate::lookahead::Brightness;

    impl Decision<'_> {
        /// The squared error of the three planes, sample by sample.
        pub(super) fn reference_error(&self, luma: &Luma, chroma: &Chroma) -> u64 {
            let plane = |tile: &Tile, source: &Tile, n: usize| -> u64 {
                (0..n * n)
                    .map(|i| Tile::at(i % n, i / n))
                    .map(|at| u64::from(tile.0[at].abs_diff(source.0[at])).pow(2))
                    .sum()
            };
            plane(&luma.tile, self.source, 16)
                + plane(&chroma.tiles[0], &self.csources[0], 8)
                + plane(&chroma.tiles[1], &self.csources[1], 8)
        }

        /// Checks that an intra pair dropped before it was scored costs more
        /// than the best candidate.
        pub(super) fn assert_loses(&self, luma: &Luma, chroma: &Chroma, ceiling: Option<Ceiling>) {
            DROPPED.with(|count| count.set(count.get() + 1));
            let patterns = patterns(luma, chroma, luma.mode.is_some());
            let (rate, _) = self.rate(luma, chroma, None, patterns).unwrap();
            let cost = self.cost(self.reference_error(luma, chroma), rate).unwrap();
            assert!(cost > ceiling.unwrap().best);
        }
    }

    std::thread_local! {
        pub(super) static DROPPED: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
        pub(super) static BRIGHTNESS: std::cell::RefCell<Vec<(u32, Brightness)>> = const { std::cell::RefCell::new(Vec::new()) };
        pub(super) static INTRA_PAIRS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
        pub(super) static DISABLED: std::cell::Cell<u8> = const { std::cell::Cell::new(0) };
        pub(super) static PRUNED: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
        pub(super) static REFUSED: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
        pub(super) static OVERFLOWS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    }

    #[test]
    fn packed_blocks_tell_the_patterns_counts_and_bound_of_a_layer() {
        let mut seed = 0x9e37_79b9u32;
        let mut next = || {
            seed ^= seed << 13;
            seed ^= seed >> 17;
            seed ^= seed << 5;
            seed
        };
        let mut seen = [0; 3];
        for round in 0..4000 {
            let (share, wide) = ([0, 1, 4, 12][round % 4], [2, 8, 300, 5000][round / 4 % 4]);
            let mut fill = |levels: &mut [i32]| {
                if next() % 3 != 0 {
                    for level in levels {
                        if next() % 16 < share {
                            *level = (next() % (2 * wide + 1)) as i32 - wide as i32;
                        }
                    }
                }
            };
            let (mut luma, mut chroma) = (Luma::empty(), Chroma::empty());
            luma.levels.iter_mut().for_each(|levels| fill(levels));
            fill(&mut luma.dc);
            chroma.dc.iter_mut().for_each(|levels| fill(levels));
            let blocks = chroma.levels.as_flattened_mut();
            blocks.iter_mut().for_each(|levels| fill(levels));
            for intra16 in [false, true] {
                let packed = pack(&luma, &chroma, intra16);
                let residuals = Residuals::new(&luma, &chroma, intra16).unwrap();
                let count = residuals
                    .totals
                    .iter()
                    .map(|&total| usize::from(total))
                    .sum();
                assert_eq!(
                    summarise(&packed, &luma, &chroma, intra16),
                    (active_patterns(residuals.active, intra16), count),
                    "{round}"
                );
                let skip = usize::from(intra16);
                let largest = luma.levels.iter().map(|levels| &levels[skip..]);
                let largest = largest.chain(chroma.levels.as_flattened().iter().map(|l| &l[1..]));
                let largest = largest.flatten().map(|level| level.unsigned_abs()).max();
                match grouped_bound(&packed, &luma, &chroma, intra16) {
                    Some(bound) => {
                        assert!(largest < Some(255) && bound >= residuals.bound, "{round}");
                        seen[usize::from(bound > residuals.bound)] += 1;
                    }
                    None => {
                        assert!(largest >= Some(128), "{round}");
                        seen[2] += 1;
                    }
                }
            }
        }
        assert!(seen.iter().all(|&count| count > 100), "{seen:?}");
    }

    #[test]
    fn recycled_tables_come_back_empty_with_their_memory() {
        let tables = Tables::default();
        let mut table = tables.take(100).unwrap();
        table.extend([7u32; 100]);
        let memory = table.as_ptr();
        tables.recycle(table);
        let table = tables.take(100).unwrap();
        assert!(table.is_empty());
        assert_eq!(table.as_ptr(), memory);
        assert!(tables.take(100).unwrap().is_empty());
        assert_eq!(tables.take(usize::MAX), Err(Error::Allocation));
    }

    #[test]
    fn stale_decision_storage_never_reaches_the_stream_or_reconstruction() {
        crate::tests::p_only();
        let (width, height) = (64, 48);
        let frame = |seed: usize, t: usize| -> Vec<u8> {
            (0..width * height * 3 / 2)
                .map(|p| {
                    let (x, y) = (p % width + 3 * t, p / width + t);
                    if p < width * height && p % width >= 32 && p / width < 16 {
                        return (((p * 2_654_435_761 + t * 977 + seed) >> 7) % 256) as u8;
                    }
                    (60 + (x * 7 + y * 13 + seed) % 97 + (x / 5 + y / 3) % 41) as u8
                })
                .collect()
        };
        fn picture(raw: &[u8], width: usize, height: usize) -> Picture<'_> {
            let (y, uv) = raw.split_at(width * height);
            let (cb, cr) = uv.split_at(width * height / 4);
            Picture {
                y: Plane::new(y, width, width, height).unwrap(),
                cb: Plane::new(cb, width / 2, width / 2, height / 2).unwrap(),
                cr: Plane::new(cr, width / 2, width / 2, height / 2).unwrap(),
            }
        }
        for deblocking in [Deblocking::Disabled, Deblocking::Enabled] {
            let settings = crate::Settings {
                width,
                height,
                frame_rate: Default::default(),
                sample_aspect_ratio: Default::default(),
                rate_mode: crate::RateMode::FixedQp(26),
                deblocking,
                gop: crate::Gop::Fixed { idr_interval: 3 },
                colour: crate::Colour {
                    full_range: false,
                    primaries: 1,
                    transfer: 1,
                    matrix: 1,
                    chroma_location: 0,
                },
            };
            let mut donor = Encoder::with_threads(settings, crate::Limits::default(), 1).unwrap();
            for t in 0..2 {
                donor
                    .encode_one(picture(&frame(31, 5 * t), width, height))
                    .unwrap();
            }
            let mut junk = std::mem::take(&mut *donor.spare_decisions.0.lock().unwrap());
            assert_eq!(junk.len(), width / 16 * height / 16);
            assert!(junk.iter().any(|slot| slot.inter.is_some()));
            for slot in &mut junk {
                slot.luma.tile.0.fill(17);
                slot.luma.levels = [[5; 16]; 16];
                slot.luma.modes = [8; 16];
                for tile in &mut slot.chroma.tiles {
                    tile.0.fill(201);
                }
                slot.chroma.levels = [[[-3; 16]; 4]; 2];
                slot.state.counts = [[16; 16]; 3];
                slot.edges = [[4; 4]; 2];
                slot.nonzero = u16::MAX;
                slot.key.cost = 0;
            }
            for threads in [1, 3] {
                let mut clean =
                    Encoder::with_threads(settings, crate::Limits::default(), threads).unwrap();
                let mut stale =
                    Encoder::with_threads(settings, crate::Limits::default(), threads).unwrap();
                for t in 0..5 {
                    let raw = frame(0, t);
                    *stale.spare_decisions.0.lock().unwrap() = junk.clone();
                    let expected = clean.encode_one(picture(&raw, width, height)).unwrap();
                    let actual = stale.encode_one(picture(&raw, width, height)).unwrap();
                    assert_eq!(actual.nals, expected.nals);
                    assert_eq!(actual.reconstruction, expected.reconstruction);
                    assert_eq!(stale.spare_decisions.0.lock().unwrap().len(), junk.len());
                }
            }
        }
    }

    #[test]
    fn plane_completion_waits_for_a_row_and_does_not_filter_it_twice() {
        for deblocking in [Deblocking::Disabled, Deblocking::Enabled] {
            let settings = crate::Settings {
                width: 64,
                height: 48,
                frame_rate: Default::default(),
                sample_aspect_ratio: Default::default(),
                rate_mode: crate::RateMode::FixedQp(28),
                deblocking,
                gop: crate::Gop::AllIntra,
                colour: crate::Colour {
                    full_range: false,
                    primaries: 1,
                    transfer: 1,
                    matrix: 1,
                    chroma_location: 0,
                },
            };
            let encoder = Encoder::with_threads(settings, crate::Limits::default(), 1).unwrap();
            let y: Vec<_> = (0..64 * 48)
                .map(|p| 100 + ((p % 64 / 4 * 2 + p / 64 / 4 * 3) % 16) as u8)
                .collect();
            let chroma: Vec<_> = (0..32 * 24)
                .map(|p| 110 + ((p % 32 / 4 * 3 + p / 32 / 4 * 2) % 16) as u8)
                .collect();
            let input = Picture {
                y: Plane::new(&y, 64, 64, 48).unwrap(),
                cb: Plane::new(&chroma, 32, 32, 24).unwrap(),
                cr: Plane::new(&chroma, 32, 32, 24).unwrap(),
            };
            let slice = syntax::Slice {
                idr: true,
                b: false,
                reference: true,
                release: false,
                keep: None,
                dropped: None,
                forget: false,
                active: [0; 2],
                order: 0,
                id: 0,
                frame_num: 0,
                qp: 28,
                compact: false,
                brightness: Default::default(),
                eight: false,
            };
            let expected = picture(
                &encoder,
                Job {
                    input,
                    slice,
                    refs: [&[], &[]],
                    distances: [1; crate::api::REFERENCES],
                    colocated: &[],
                    hints: &[],
                    spare: None,
                    reference: None,
                },
            )
            .unwrap();
            let sources = rows::Sources {
                refs: [&[], &[]],
                distances: [1; crate::api::REFERENCES],
                colocated: &[],
                hints: &[],
            };
            let mut decided = rows::decide(
                &encoder,
                &[(input, slice, sources)],
                |_, _, _| Ok(()),
                |_, _| Ok(()),
            );
            decided.1.unwrap();
            let mut candidates = decided.0.pop().unwrap();
            let delayed = candidates[7].take().unwrap();
            for (component, reference) in expected.planes.iter().enumerate() {
                let mut output = PlaneRows {
                    plane: FramePlane::new(reference.width, reference.height).unwrap(),
                    next_row: 0,
                    reference: None,
                };
                output
                    .advance(&encoder, slice, &candidates, component)
                    .unwrap();
                assert_eq!(output.next_row, 1);
                assert!(
                    output.plane.data[(reference.height / 3) * reference.width..]
                        .iter()
                        .all(|&sample| sample == 0)
                );
                assert!(candidates[7].set(delayed.clone()).is_ok());
                output
                    .advance(&encoder, slice, &candidates, component)
                    .unwrap();
                assert_eq!(output.next_row, 3);
                assert_eq!(output.plane.data, reference.data);
                output
                    .advance(&encoder, slice, &candidates, component)
                    .unwrap();
                assert_eq!(output.plane.data, reference.data);
                assert!(candidates[7].take().is_some());
            }
        }
    }

    #[test]
    fn complete_cost_uses_quantizer_energy_and_keeps_idr_ordering() {
        let source = Tile::empty();
        let csources = [Tile::empty(), Tile::empty()];
        for qp in 10..=51 {
            for p_slice in [false, true] {
                let decision = Decision {
                    source: &source,
                    csources: &csources,
                    context: MbContext {
                        top: None,
                        left: None,
                        p_slice,
                        b_slice: false,
                        active: [1, 0],
                        eight: false,
                    },
                    contexts: &cabac::Contexts::new(qp, 1).unwrap(),
                    qp,
                    compact: false,
                    shifted: false,
                    pending_skip: 0,
                };
                let v = [10u64, 11, 13, 14, 16, 18][usize::from(qp % 6)];
                let weight = (v * v * (1 << (2 * (qp / 6)))) / 4;
                for bits in [1, 9, 53, 3233] {
                    let floor = decision.cost(0, bits).unwrap();
                    assert_eq!(floor, weight * bits as u64);
                    let unit = 512 * u64::from(cabac::BIT);
                    assert_eq!(decision.cost(1, bits).unwrap(), floor + unit);
                    assert_eq!(
                        decision.cost(384 * 255 * 255, bits).unwrap(),
                        floor + unit * 384 * 255 * 255
                    );
                    if p_slice && qp <= 45 {
                        let higher = Decision {
                            contexts: &cabac::Contexts::new(qp + 6, 1).unwrap(),
                            qp: qp + 6,
                            ..decision
                        };
                        assert_eq!(higher.cost(0, bits).unwrap(), floor * 4);
                    }
                }
            }
        }
    }

    #[test]
    fn cheap_intra_four_uses_only_the_chosen_reconstructed_borders() {
        let base = Tile::empty();
        let csources = [Tile::empty(), Tile::empty()];
        let a = intra_availability(Border::default());
        let mut selected_four = false;
        for pattern in 0..8 {
            let mut source = Tile::empty();
            for y in 0..16 {
                for x in 0..16 {
                    source.0[Tile::at(x, y)] =
                        ((x * (17 + pattern) + y * (7 + pattern * 3)) % 256) as u8;
                }
            }
            let (score, luma) = intra4(&base, &source, a, 28, None, None, Trials::Cheap).unwrap();
            let mut replay = base.clone();
            let mut modes = [2; 16];
            let mut expected_score = 0;
            for k in 0..16 {
                let (x, y) = xy(k);
                let p = y / 4 * 4 + x / 4;
                let available = availability(k, a);
                let predicted = predicted_mode(&modes, None, None, p);
                let mut best = None;
                for mode in 0..9 {
                    if !legal(mode, 4, available) {
                        continue;
                    }
                    let mut tile = replay.clone();
                    tile.prediction(x, y, 4, available, mode).unwrap();
                    let contexts = cabac::Contexts::new(28, 0).unwrap();
                    let mut rate = contexts.estimate();
                    rate.intra4_mode(mode, predicted);
                    let key = (
                        tile.satd(&source, x, y, 4).unwrap() + satd_rate(16 << 4, rate.rate),
                        mode,
                        satd_rate(16 << 4, rate.rate),
                    );
                    if best.is_none_or(|old| key < old) {
                        best = Some(key);
                    }
                }
                let (cost, mode, bits) = best.unwrap();
                assert_eq!(luma.modes[p], mode);
                expected_score += cost + 3 * bits;
                replay.prediction(x, y, 4, available, mode).unwrap();
                replay
                    .reconstruct(x, y, &luma.levels[k], t::Quant::of(28).unwrap(), None)
                    .unwrap();
                modes[p] = mode;
            }
            assert_eq!(expected_score, score);
            assert_eq!(replay.0, luma.tile.0);
            let decision = Decision {
                source: &source,
                csources: &csources,
                context: MbContext {
                    top: None,
                    left: None,
                    p_slice: true,
                    b_slice: false,
                    active: [1, 0],
                    eight: false,
                },
                contexts: &cabac::Contexts::new(28, 1).unwrap(),
                qp: 28,
                compact: false,
                shifted: false,
                pending_skip: 0,
            };
            INTRA_PAIRS.with(|count| count.set(0));
            let candidate = decision
                .quick(&base, &csources, a, IntraScope::Quick(None))
                .unwrap();
            selected_four |= candidate.luma.mode.is_none();
            assert_eq!(INTRA_PAIRS.with(|count| count.get()), 1);
            let sixteen = decision
                .quick(&base, &csources, a, IntraScope::Sixteen)
                .unwrap();
            assert!(sixteen.luma.mode.is_some_and(|mode| legal(mode, 16, a)));
            if candidate.luma.mode.is_some() {
                assert!(sixteen.key == candidate.key);
            }
        }
        assert!(selected_four);
    }

    #[test]
    fn p_intra_four_trial_needs_the_inter_rank_margin_over_intra16_satd() {
        let base = Tile::empty();
        let csources = [Tile::empty(), Tile::empty()];
        let a = intra_availability(Border::default());
        let mut gated_four = false;
        for pattern in 0..8 {
            let mut source = Tile::empty();
            for y in 0..16 {
                for x in 0..16 {
                    source.0[Tile::at(x, y)] =
                        ((x * (17 + pattern) + y * (7 + pattern * 3)) % 256) as u8;
                }
            }
            let decision = Decision {
                source: &source,
                csources: &csources,
                context: MbContext {
                    top: None,
                    left: None,
                    p_slice: true,
                    b_slice: false,
                    active: [1, 0],
                    eight: false,
                },
                contexts: &cabac::Contexts::new(28, 1).unwrap(),
                qp: 28,
                compact: false,
                shifted: false,
                pending_skip: 0,
            };
            let satd = decision
                .ranked_modes(&mut Candidate::empty(), &base, &csources, a)
                .unwrap()
                .0[0]
                .0;
            let quick = |scope| decision.quick(&base, &csources, a, scope).unwrap().key;
            let open = decision
                .quick(&base, &csources, a, IntraScope::Quick(None))
                .unwrap();
            gated_four |= open.luma.mode.is_none();
            let sixteen = quick(IntraScope::Sixteen);
            assert!(quick(IntraScope::Quick(Some(satd / INTRA4_INTER_MARGIN))) == sixteen);
            assert!(quick(IntraScope::Quick(Some(satd / INTRA4_INTER_MARGIN + 1))) == open.key);
            assert!(quick(IntraScope::Quick(Some(u64::MAX))) == open.key);
        }
        assert!(gated_four);
    }

    #[test]
    fn intra_far_behind_the_best_inter_rank_is_not_coded() {
        let base = Tile::empty();
        let bases = [Tile::empty(), Tile::empty()];
        let a = intra_availability(Border::default());
        let mut source = Tile::empty();
        let mut textured = Tile::empty();
        let mut flat = Tile::empty();
        for y in 0..16 {
            for x in 0..16 {
                flat.0[Tile::at(x, y)] = 180;
                source.0[Tile::at(x, y)] = ((x * 37 + y * 23) % 256) as u8;
                if x < 8 && y < 8 {
                    textured.0[Tile::at(x, y)] = ((x * 61 + y * 97) % 256) as u8;
                }
            }
        }
        for b_slice in [false, true] {
            let mut patterns = std::collections::BTreeSet::new();
            for csources in [
                &bases,
                &[flat.clone(), flat.clone()],
                &[textured.clone(), textured.clone()],
            ] {
                let decision = Decision {
                    source: &source,
                    csources,
                    context: MbContext {
                        top: None,
                        left: None,
                        p_slice: true,
                        b_slice,
                        active: [1, u8::from(b_slice)],
                        eight: false,
                    },
                    contexts: &cabac::Contexts::new(28, 1).unwrap(),
                    qp: 28,
                    compact: false,
                    shifted: false,
                    pending_skip: 0,
                };
                let satd = decision.ranked_luma(&mut Tile::empty(), &base, a).unwrap()[0].0;
                let mut best = decision
                    .quick(&base, &bases, a, IntraScope::Quick(None))
                    .unwrap();
                let chroma = best.state.cabac.patterns().1;
                patterns.insert(chroma);
                best.key.cost = u64::MAX - 1;
                let tried = |scope| {
                    INTRA_PAIRS.with(|count| count.set(0));
                    let mut kept = Some(best.clone());
                    decision
                        .intra_best(&base, &bases, a, scope, &mut kept, &mut Error::Coefficient)
                        .unwrap();
                    let tried = INTRA_PAIRS.with(|count| count.get()) == 1;
                    assert_eq!(kept.unwrap().key.cost == best.key.cost, !tried);
                    tried
                };
                let margin = if b_slice { 3 } else { 4 };
                let least = satd.div_ceil(margin);
                assert!(least > 0);
                assert!(tried(IntraScope::Quick(None)));
                assert!(tried(IntraScope::Quick(Some(u64::MAX))));
                assert!(tried(IntraScope::Quick(Some(least))));
                for rank in [least - 1, 0] {
                    let scope = IntraScope::Quick(Some(rank));
                    assert_eq!(tried(scope), chroma != 0);
                    assert!(tried(scope.unlimited()));
                    assert_eq!(scope.unlimited(), IntraScope::Unlimited(Some(rank)));
                }
                for scope in [
                    IntraScope::None,
                    IntraScope::Sixteen,
                    IntraScope::Exhaustive,
                ] {
                    assert_eq!(scope.unlimited(), scope);
                }
            }
            assert_eq!(patterns, [0, 1, 2].into());
        }
    }

    #[test]
    fn a_shift_counts_where_reference_pictures_keep_changing_the_same_way() {
        crate::tests::main_profile();
        use Brightness::{Different, Same, Shifted};
        type Case<'a> = (u32, &'a [&'a [usize]], &'a [(u32, Brightness)]);
        let (width, height) = (96, 64);
        let coded = |idr_interval, parts: &[&[usize]]| {
            let mut encoder = Encoder::with_threads(
                crate::Settings {
                    width,
                    height,
                    frame_rate: Default::default(),
                    sample_aspect_ratio: Default::default(),
                    colour: crate::Colour {
                        primaries: 1,
                        transfer: 1,
                        matrix: 1,
                        full_range: false,
                        chroma_location: 0,
                    },
                    rate_mode: crate::RateMode::FixedQp(28),
                    deblocking: Deblocking::Enabled,
                    gop: crate::Gop::Fixed { idr_interval },
                },
                crate::Limits::default(),
                2,
            )
            .unwrap();
            BRIGHTNESS.with_borrow_mut(Vec::clear);
            for levels in parts {
                for level in *levels {
                    let y: Vec<u8> = (0..width * height)
                        .map(|p| {
                            (level + ((p as u32 + 1).wrapping_mul(2_654_435_761) >> 27) as usize)
                                as u8
                        })
                        .collect();
                    let chroma = vec![128; width * height / 4];
                    let plane =
                        |bytes, width, height| Plane::new(bytes, width, width, height).unwrap();
                    encoder
                        .encode(Picture {
                            y: plane(&y, width, height),
                            cb: plane(&chroma, width / 2, height / 2),
                            cr: plane(&chroma, width / 2, height / 2),
                        })
                        .unwrap();
                }
                encoder.finish().unwrap();
            }
            BRIGHTNESS.with_borrow(Vec::clone)
        };
        let rising = [40, 42, 44, 46, 48, 50, 52, 54, 56];
        let falling = rising.map(|level| 96 - level);
        // The first change has none before it, a turn or a rest starts over,
        // and an IDR picture or `finish` does not.
        let cases: [Case; 8] = [
            (
                250,
                &[&rising],
                &[(2, Different), (6, Shifted), (8, Shifted)],
            ),
            (
                250,
                &[&falling],
                &[(2, Different), (6, Shifted), (8, Shifted)],
            ),
            (
                250,
                &[&[40, 42, 44, 42, 40, 38, 36, 34, 32]],
                &[(2, Different), (6, Different), (8, Shifted)],
            ),
            (
                250,
                &[&[40, 42, 44, 44, 44, 44, 44, 46, 48, 50, 52, 54, 56]],
                &[(2, Different), (6, Same), (8, Different), (12, Shifted)],
            ),
            (
                250,
                &[&[40, 40, 40, 70, 40, 40, 40, 70, 40]],
                &[
                    (2, Same),
                    (4, Different),
                    (6, Same),
                    (7, Different),
                    (8, Same),
                ],
            ),
            (
                6,
                &[&[40, 42, 44, 46, 48, 50, 52, 54, 56, 58, 60, 62]],
                &[(2, Different), (5, Shifted), (4, Shifted), (5, Shifted)],
            ),
            (
                250,
                &[&rising[..2], &rising[2..4]],
                &[(1, Different), (3, Shifted)],
            ),
            (2, &[&rising[..4]], &[(1, Different), (1, Different)]),
        ];
        for (case, (interval, parts, expected)) in cases.into_iter().enumerate() {
            let mut groups = Vec::new();
            let mut last = 0;
            for (order, brightness) in coded(interval, parts) {
                if order > last {
                    groups.push((order, brightness));
                    last = order;
                } else if order == 0 {
                    last = 0;
                } else {
                    assert_eq!(groups.last().unwrap().1, brightness, "case {case}");
                }
            }
            assert_eq!(groups, expected, "case {case}");
        }
    }

    #[test]
    fn brightness_changes_lift_the_intra_limit_in_every_group_shape() {
        type Level = fn(usize) -> usize;
        let (width, height) = (96, 64);
        let tried = |idr_interval, level: Level| {
            let mut encoder = Encoder::with_threads(
                crate::Settings {
                    width,
                    height,
                    frame_rate: Default::default(),
                    sample_aspect_ratio: Default::default(),
                    colour: crate::Colour {
                        primaries: 1,
                        transfer: 1,
                        matrix: 1,
                        full_range: false,
                        chroma_location: 0,
                    },
                    rate_mode: crate::RateMode::FixedQp(28),
                    deblocking: Deblocking::Enabled,
                    gop: crate::Gop::Fixed { idr_interval },
                },
                crate::Limits::default(),
                1,
            )
            .unwrap();
            let mut picture = |t: usize| {
                let y: Vec<u8> = (0..width * height)
                    .map(|p| (16 + (60 + (p % width + p / width) % 160 / 2) * level(t) / 64) as u8)
                    .collect();
                let chroma = vec![128; width * height / 4];
                let plane = |bytes, width, height| Plane::new(bytes, width, width, height).unwrap();
                encoder
                    .encode(Picture {
                        y: plane(&y, width, height),
                        cb: plane(&chroma, width / 2, height / 2),
                        cr: plane(&chroma, width / 2, height / 2),
                    })
                    .unwrap()
                    .len()
            };
            assert_eq!(picture(0), 1);
            INTRA_PAIRS.with(|count| count.set(0));
            let units: usize = (1..13).map(&mut picture).sum();
            assert_eq!(units + encoder.finish().unwrap().len(), 12);
            INTRA_PAIRS.with(|count| count.get())
        };
        let cases: [(u32, Level, usize); 6] = [
            (250, |t| t * 4, 132),
            (250, |t| 32 + t % 2 * (4 + t * 3), 142),
            (250, |t| 16 + t / 2 * 6, 93),
            (250, |t| 20 + t + usize::from(t % 4 == 0) * 16, 124),
            (250, |t| 16 + t / 3 + usize::from(t % 2 == 0) * 16, 165),
            (2, |t| t * 4, 805),
        ];
        assert_eq!(tried(250, |_| 32), 0);
        for (case, (interval, level, least)) in cases.into_iter().enumerate() {
            let tried = tried(interval, level);
            assert!(tried >= least, "case {case}: {tried}");
        }
    }

    #[test]
    fn cheap_intra_completes_one_legal_pair_for_every_availability_and_qp_boundary() {
        let base = Tile::empty();
        let csources = [Tile::empty(), Tile::empty()];
        for qp in [10, 16, 28, 40, 51] {
            let decision = Decision {
                source: &base,
                csources: &csources,
                context: MbContext {
                    top: None,
                    left: None,
                    p_slice: true,
                    b_slice: false,
                    active: [1, 0],
                    eight: false,
                },
                contexts: &cabac::Contexts::new(qp, 1).unwrap(),
                qp,
                compact: false,
                shifted: false,
                pending_skip: 0,
            };
            for mask in 0..16 {
                let a = IntraAvail {
                    left: mask & 1 != 0,
                    top: mask & 2 != 0,
                    top_left: mask & 4 != 0,
                    top_right: mask & 8 != 0,
                };
                INTRA_PAIRS.with(|count| count.set(0));
                let mut best = None;
                decision
                    .intra_best(
                        &base,
                        &csources,
                        a,
                        IntraScope::Quick(None),
                        &mut best,
                        &mut Error::Coefficient,
                    )
                    .unwrap();
                let best = best.unwrap();
                assert!(legal(best.luma.mode.unwrap(), 16, a));
                assert!(legal(best.chroma.mode, 8, a));
                assert_eq!(INTRA_PAIRS.with(|count| count.get()), 1);
                assert_eq!(best.luma.tile.0, base.0);
            }
        }
    }

    #[test]
    fn rejected_cheap_intra_runs_the_complete_admission_fallback() {
        let base = Tile::empty();
        let mut source = Tile::empty();
        let mut csources = [Tile::empty(), Tile::empty()];
        let mut state = 17u32;
        for (n, tile) in
            std::iter::once((16, &mut source)).chain(csources.iter_mut().map(|tile| (8, tile)))
        {
            for y in 0..n {
                for x in 0..n {
                    state ^= state << 13;
                    state ^= state >> 17;
                    state ^= state << 5;
                    *tile.0.get_mut(Tile::at(x, y)).unwrap() = state as u8;
                }
            }
        }
        let decision = Decision {
            source: &source,
            csources: &csources,
            context: MbContext {
                top: None,
                left: None,
                p_slice: true,
                b_slice: false,
                active: [1, 0],
                eight: false,
            },
            contexts: &cabac::Contexts::new(10, 1).unwrap(),
            qp: 10,
            compact: false,
            shifted: false,
            pending_skip: 0,
        };
        let a = intra_availability(Border::default());
        assert!(matches!(
            decision.quick(
                &base,
                &[base.clone(), base.clone()],
                a,
                IntraScope::Quick(None)
            ),
            Err(Error::MacroblockLimit)
        ));
        INTRA_PAIRS.with(|count| count.set(0));
        let mut best = None;
        let mut refusal = Error::Coefficient;
        decision
            .intra_best(
                &base,
                &[base.clone(), base.clone()],
                a,
                IntraScope::Quick(None),
                &mut best,
                &mut refusal,
            )
            .unwrap();
        assert!(best.is_none());
        assert_eq!(refusal, Error::MacroblockLimit);
        assert!(INTRA_PAIRS.with(|count| count.get()) > 1);
    }

    #[test]
    fn constrained_intra_availability_is_independent_of_residual_neighbours() {
        let intra = MotionMb::default();
        let inter = MotionMb {
            intra: false,
            ..MotionMb::default()
        };
        for mask in 0..16 {
            let mb = |bit| if mask & bit != 0 { &intra } else { &inter };
            let a = intra_availability(Border {
                left: Some(mb(1)),
                top: Some(mb(2)),
                top_left: Some(mb(4)),
                top_right: Some(mb(8)),
                list: 0,
            });
            assert_eq!(
                [a.left, a.top, a.top_left, a.top_right],
                [mask & 1 != 0, mask & 2 != 0, mask & 4 != 0, mask & 8 != 0]
            );
        }
        let unavailable = intra_availability(Border::default());
        assert!(
            !unavailable.top
                && !unavailable.left
                && !unavailable.top_left
                && !unavailable.top_right
        );
        for k in 0..16 {
            let (x, y) = xy(k);
            let a = availability(k, unavailable);
            assert_eq!(a.left, x != 0);
            assert_eq!(a.top, y != 0);
            assert_eq!(a.top_left, x != 0 && y != 0);
            assert_eq!(
                a.top_right,
                y != 0 && x < 12 && order(x / 4 + 1, y / 4 - 1) < k
            );
        }
        let top = Neighbour {
            counts: [[7; 16]; 3],
            modes: Some([0; 16]),
            motion: inter,
            cabac: Default::default(),
        };
        let left = Neighbour {
            counts: [[11; 16]; 3],
            modes: Some([1; 16]),
            motion: intra,
            cabac: Default::default(),
        };
        assert_eq!(predicted_mode(&[1; 16], Some(&top), Some(&left), 0), 2);
        assert_eq!(predicted_mode(&[1; 16], Some(&top), Some(&left), 1), 2);
        assert_eq!(predicted_mode(&[1; 16], Some(&top), Some(&left), 4), 1);
        assert_eq!(nc(&[0; 16], Some(&top), Some(&left), 0, 0), 9);
    }

    fn xorshift(state: &mut u32) -> u32 {
        *state ^= *state << 13;
        *state ^= *state >> 17;
        *state ^= *state << 5;
        *state
    }

    /// Synthetic 4:2:0 content of `kind` at frame `t`: still and moving
    /// noise, an amplitude ramp, mixed macroblocks, chroma-only noise, black
    /// and white macroblocks, a moving noise patch, and noise near the
    /// macroblock limit.
    fn shortcut_content(kind: usize, width: usize, height: usize, t: usize, seed: u32) -> Vec<u8> {
        let stride = width + 64;
        let mut state = seed;
        let texture: Vec<i32> = (0..stride * (height + 64))
            .map(|_| (xorshift(&mut state) & 255) as i32)
            .collect();
        let tex = |x: usize, y: usize| texture[y * stride + x];
        let mut state = seed ^ (t as u32 + 1).wrapping_mul(0x9e37_79b9);
        let mut out = Vec::with_capacity(width * height * 3 / 2);
        for plane in 0..3 {
            let scale = if plane == 0 { 1 } else { 2 };
            for y in 0..height / scale {
                for x in 0..width / scale {
                    let (lx, ly) = (x * scale, y * scale);
                    let value = match kind {
                        0 => tex(lx + plane, ly),
                        1 => tex(lx + 2 * t + plane, ly + t),
                        2 => {
                            128 + (tex(lx + t, ly + t / 2) - 128) * (lx * 256 / width) as i32 / 256
                        }
                        3 => {
                            let mb = (lx / 16 + ly / 16 * 97 + plane * 13) as u32;
                            let mut pick = seed ^ mb.wrapping_mul(2_654_435_761) ^ (t as u32 / 3);
                            match xorshift(&mut pick) % 5 {
                                0 => 16,
                                1 => 235,
                                2 => tex(lx + t, ly),
                                3 => 255 * ((lx / 2 + ly / 2) % 2) as i32,
                                _ => ((lx * 4 + ly * 3 + t * 5) & 255) as i32,
                            }
                        }
                        4 if plane == 0 => 100 + ((lx + ly + t) & 7) as i32,
                        4 => tex(lx + plane * 7 + t, ly),
                        5 => 255 * ((lx / 16 + ly / 16 + t / 2) % 2) as i32,
                        6 => {
                            let near = |p: usize, q: usize| p.abs_diff(q) < 12;
                            if near(lx, 4 * t + 8) && near(ly, 2 * t + 8) {
                                (xorshift(&mut state) & 255) as i32
                            } else {
                                ((lx + width - 3 * t % width) % width * 255 / width) as i32
                                    ^ (ly * 255 / height) as i32
                            }
                        }
                        _ => {
                            let jitter = (xorshift(&mut state) % 9) as i32 - 4;
                            let amplitude =
                                24 + ((t * 37 + lx / 16 * 11 + ly / 16 * 5) % 6) as i32 * 20;
                            128 + (tex(lx, ly) - 128) * amplitude / 128 + jitter
                        }
                    };
                    out.push(value.clamp(0, 255) as u8);
                }
            }
        }
        out
    }

    /// Slopes at a coarse quantiser, where a prediction that misses them keeps
    /// its error. The check of each pair is [`Decision::assert_loses`].
    #[test]
    fn intra_pairs_dropped_for_their_error_alone_would_have_lost() {
        DROPPED.with(|count| count.set(0));
        let (width, height) = (64, 64);
        let mut state = 0x1234_5677;
        for qp in [28, 34, 40, 46] {
            let settings = crate::Settings {
                width,
                height,
                frame_rate: Default::default(),
                sample_aspect_ratio: Default::default(),
                rate_mode: crate::RateMode::FixedQp(qp),
                deblocking: Deblocking::Enabled,
                gop: crate::Gop::AllIntra,
                colour: crate::Colour {
                    full_range: false,
                    primaries: 1,
                    transfer: 1,
                    matrix: 1,
                    chroma_location: 0,
                },
            };
            let mut encoder = Encoder::with_threads(settings, crate::Limits::default(), 1).unwrap();
            for _ in 0..24 {
                let [y, cb, cr] = [1, 2, 2].map(|scale| {
                    let mut next = |n: u32| (xorshift(&mut state) % n) as i32;
                    let (dx, dy, start) = (next(17) - 8, next(17) - 8, next(256));
                    let width = width / scale;
                    (0..width * height / scale)
                        .map(|p| {
                            let (x, y) = ((p % width) as i32, (p / width) as i32);
                            (start + (x * dx + y * dy) / 4).rem_euclid(256) as u8
                        })
                        .collect::<Vec<_>>()
                });
                encoder
                    .encode(Picture {
                        y: Plane::new(&y, width, width, height).unwrap(),
                        cb: Plane::new(&cb, width / 2, width / 2, height / 2).unwrap(),
                        cr: Plane::new(&cr, width / 2, width / 2, height / 2).unwrap(),
                    })
                    .unwrap();
            }
        }
        let dropped = DROPPED.with(|count| count.get());
        assert!(dropped > 100, "{dropped}");
    }

    #[test]
    fn decision_shortcuts_and_thread_counts_change_no_stream() {
        type Run = Vec<Result<Vec<(Vec<Vec<u8>>, Vec<u8>, u64)>>>;
        let units = |units: Vec<crate::AccessUnit>| {
            units
                .into_iter()
                .map(|unit| (unit.nals, unit.reconstruction, unit.presentation))
                .collect()
        };
        let encode = |settings: crate::Settings, threads: usize, frames: &[Vec<u8>], off: u8| {
            let (width, height) = (settings.width, settings.height);
            DISABLED.with(|disabled| disabled.set(off));
            let mut encoder =
                Encoder::with_threads(settings, crate::Limits::default(), threads).unwrap();
            let mut run: Run = frames
                .iter()
                .map(|raw| {
                    let (y, uv) = raw.split_at(width * height);
                    let (cb, cr) = uv.split_at(width * height / 4);
                    encoder
                        .encode(Picture {
                            y: Plane::new(y, width, width, height).unwrap(),
                            cb: Plane::new(cb, width / 2, width / 2, height / 2).unwrap(),
                            cr: Plane::new(cr, width / 2, width / 2, height / 2).unwrap(),
                        })
                        .map(units)
                })
                .collect();
            run.push(encoder.finish().map(units));
            DISABLED.with(|disabled| disabled.set(0));
            run
        };
        let variants = [
            (2, 0),
            (3, 0),
            (1, Shortcut::Pruning as u8),
            (1, Shortcut::Pruning as u8 | Shortcut::Floors as u8),
            (1, Shortcut::Bounds as u8),
            (1, Shortcut::LateAdmission as u8),
        ];
        for counter in [&PRUNED, &REFUSED, &OVERFLOWS] {
            counter.with(|count| count.set(0));
        }
        for kind in 0..8 {
            for (index, (width, height)) in [(64, 48), (80, 66)].into_iter().enumerate() {
                let seed = 0x1234_5677 + 31 * kind as u32 + index as u32;
                let frames: Vec<_> = (0..7)
                    .map(|t| shortcut_content(kind, width, height, t, seed))
                    .collect();
                for qp in [10, 17, 22, 34] {
                    let settings = crate::Settings {
                        width,
                        height,
                        frame_rate: Default::default(),
                        sample_aspect_ratio: Default::default(),
                        rate_mode: crate::RateMode::FixedQp(qp),
                        deblocking: if (kind + width + usize::from(qp)) % 2 == 0 {
                            Deblocking::Enabled
                        } else {
                            Deblocking::Disabled
                        },
                        gop: crate::Gop::Fixed { idr_interval: 5 },
                        colour: crate::Colour {
                            full_range: false,
                            primaries: 1,
                            transfer: 1,
                            matrix: 1,
                            chroma_location: 0,
                        },
                    };
                    let base = encode(settings, 1, &frames, 0);
                    for (threads, off) in variants {
                        assert!(
                            encode(settings, threads, &frames, off) == base,
                            "kind {kind}, {width}x{height}, QP {qp}, {threads} threads, shortcuts off {off:#b}"
                        );
                    }
                }
            }
        }
        for counter in [&PRUNED, &REFUSED, &OVERFLOWS] {
            assert!(counter.with(|count| count.get()) > 0);
        }
    }
}
