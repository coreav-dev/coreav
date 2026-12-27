#![forbid(unsafe_code)]
#![allow(clippy::indexing_slicing, clippy::cast_precision_loss)]
// Lab prototype of the 8x8 transform for inter macroblocks, not for merge.

use super::*;
use coreav_tables_h264 as tables;
use std::sync::OnceLock as Once;

fn knob(name: &str, default: i64) -> i64 {
    std::env::var(name).ok().and_then(|v| v.parse().ok()).unwrap_or(default)
}
/// EXP_X: 0 off, 1 on.
pub(crate) fn on() -> bool {
    static V: Once<bool> = Once::new();
    *V.get_or_init(|| knob("EXP_X", 0) != 0)
}
/// EXP_N: levels refined in each 8x8 block.
fn refined() -> usize {
    static V: Once<usize> = Once::new();
    *V.get_or_init(|| knob("EXP_N", 8) as usize)
}
/// EXP_O: rounding offset in 1/60.
fn offset() -> f64 {
    static V: Once<f64> = Once::new();
    *V.get_or_init(|| knob("EXP_O", 10) as f64 / 60.0)
}

/// EXP_B: decide before the levels are refined.
pub(super) fn before() -> bool {
    static V: Once<bool> = Once::new();
    *V.get_or_init(|| knob("EXP_B", 0) != 0)
}
/// EXP_T: take the distortion of the trial from its coefficients.
fn cheap() -> bool {
    static V: Once<bool> = Once::new();
    *V.get_or_init(|| knob("EXP_T", 0) != 0)
}
/// EXP_S: try only where the 8x8 Hadamard sum is at most this percentage of
/// the 4x4 one.
fn most() -> i64 {
    static V: Once<i64> = Once::new();
    *V.get_or_init(|| knob("EXP_S", 0))
}

fn hadamard(source: &Tile, predicted: &Tile) -> f64 {
    let mut sum = 0.0f64;
    for b in 0..4 {
        let mut m = [0.0f64; 64];
        for (p, v) in m.iter_mut().enumerate() {
            let at = Tile::at(b % 2 * 8 + p % 8, b / 2 * 8 + p / 8);
            *v = f64::from(source.0[at]) - f64::from(predicted.0[at]);
        }
        for step in [1, 2, 4, 8, 16, 32] {
            for i in 0..64 {
                if i & step == 0 {
                    let (a, c) = (m[i], m[i + step]);
                    m[i] = a + c;
                    m[i + step] = a - c;
                }
            }
        }
        sum += m.iter().map(|v| v.abs()).sum::<f64>();
    }
    sum
}

/// EXP_LOG: a file that takes a line for each macroblock tried.
fn log() -> Option<&'static std::sync::Mutex<std::io::BufWriter<std::fs::File>>> {
    static V: Once<Option<std::sync::Mutex<std::io::BufWriter<std::fs::File>>>> = Once::new();
    V.get_or_init(|| {
        let file = std::fs::File::create(std::env::var("EXP_LOG").ok()?).ok()?;
        Some(std::sync::Mutex::new(std::io::BufWriter::with_capacity(0, file)))
    })
    .as_ref()
}

const V: [[i32; 6]; 6] = [
    [20, 18, 32, 19, 25, 24],
    [22, 19, 35, 21, 28, 26],
    [26, 23, 42, 24, 33, 31],
    [28, 25, 45, 26, 35, 33],
    [32, 28, 51, 30, 40, 38],
    [36, 32, 58, 34, 46, 43],
];
const BASIS: [[f64; 8]; 8] = [
    [8., 8., 8., 8., 8., 8., 8., 8.],
    [12., 10., 6., 3., -3., -6., -10., -12.],
    [8., 4., -4., -8., -8., -4., 4., 8.],
    [10., -3., -12., -6., 6., 12., 3., -10.],
    [8., -8., -8., 8., 8., -8., -8., 8.],
    [6., -12., 3., 10., -10., -3., 12., -6.],
    [4., -8., 8., -4., -4., 8., -8., 4.],
    [3., -6., 10., -12., 12., -10., 6., -3.],
];

fn scale(qp: u8, p: usize) -> i32 {
    let (i, j) = (p / 8, p % 8);
    let class = match (i % 4, j % 4) {
        (0, 0) => 0,
        (1 | 3, 1 | 3) => 1,
        (2, 2) => 2,
        (0, 1 | 3) | (1 | 3, 0) => 3,
        (0, 2) | (2, 0) => 4,
        _ => 5,
    };
    V[usize::from(qp % 6)][class]
}

fn line(d: [i32; 8]) -> [i32; 8] {
    let e = [
        d[0] + d[4],
        -d[3] + d[5] - d[7] - (d[7] >> 1),
        d[0] - d[4],
        d[1] + d[7] - d[3] - (d[3] >> 1),
        (d[2] >> 1) - d[6],
        -d[1] + d[7] + d[5] + (d[5] >> 1),
        d[2] + (d[6] >> 1),
        d[3] + d[5] + d[1] + (d[1] >> 1),
    ];
    let f = [
        e[0] + e[6],
        e[1] + (e[7] >> 2),
        e[2] + e[4],
        e[3] + (e[5] >> 2),
        e[2] - e[4],
        (e[3] >> 2) - e[5],
        e[0] - e[6],
        e[7] - (e[1] >> 2),
    ];
    [
        f[0] + f[7],
        f[2] + f[5],
        f[4] + f[3],
        f[6] + f[1],
        f[6] - f[1],
        f[4] - f[3],
        f[2] - f[5],
        f[0] - f[7],
    ]
}

fn inverse(levels: &[i32; 64], qp: u8) -> [i32; 64] {
    let mut d = [0i32; 64];
    let shift = i32::from(qp / 6);
    for (p, (d, &l)) in d.iter_mut().zip(levels).enumerate() {
        let v = l * scale(qp, p) * 16;
        *d = if shift >= 6 { v << (shift - 6) } else { (v + (1 << (5 - shift))) >> (6 - shift) };
    }
    for row in d.chunks_exact_mut(8) {
        let out = line(std::array::from_fn(|i| row[i]));
        row.copy_from_slice(&out);
    }
    for x in 0..8 {
        let out = line(std::array::from_fn(|i| d[i * 8 + x]));
        for (y, v) in out.into_iter().enumerate() {
            d[y * 8 + x] = (v + 32) >> 6;
        }
    }
    d
}

/// The 64 levels in scanning order of quadrant `b`, kept in the four 4x4
/// blocks the way CAVLC interleaves them.
pub(crate) fn gather(levels: &[[i32; 16]; 16], b: usize) -> [i32; 64] {
    std::array::from_fn(|i| levels[4 * b + i % 4][t::SCAN[i / 4]])
}

pub(super) fn bins(w: &mut impl cabac::Bins, levels: &[i32; 64]) {
    let Some(last) = levels.iter().rposition(|&l| l != 0) else { return };
    for (i, &level) in levels.iter().enumerate().take(63) {
        w.decision(402 + usize::from(tables::SIG_CTX_INC_8X8_FRAME[i]), level != 0);
        if level != 0 {
            w.decision(417 + usize::from(tables::LAST_CTX_INC_8X8[i]), i == last);
            if i == last {
                break;
            }
        }
    }
    let (mut ones, mut greater) = (0usize, 0usize);
    for &level in levels.iter().take(last + 1).rev().filter(|&&l| l != 0) {
        let value = level.unsigned_abs() - 1;
        w.decision(426 + if greater != 0 { 0 } else { (1 + ones).min(4) }, value > 0);
        if value > 0 {
            let context = 426 + 5 + greater.min(4);
            let prefix = value.min(14);
            w.repeat(context, true, prefix - 1);
            if prefix < 14 {
                w.decision(context, false);
            } else {
                w.exp_golomb(value - 14, 0);
            }
            greater += 1;
        } else {
            ones += 1;
        }
        w.bypass(level < 0);
    }
}

/// Whether a macroblock predicted so may choose its transform size.
pub(super) fn open(inter: &inter::Inter) -> bool {
    on() && !inter.skip && inter.partitions().all(|p| p.width >= 8 && p.height >= 8)
}

impl Decision<'_> {
    /// Codes the luma of the chosen inter macroblock again with the 8x8
    /// transform and keeps it when it costs less.
    pub(super) fn eight(&self, candidate: &mut Candidate, predicted: &Tile) -> Result<bool> {
        let Some(inter) = candidate.inter.as_ref() else { return Ok(false) };
        if !open(inter) || candidate.state.cabac.patterns().0 == 0 {
            return Ok(false);
        }
        if most() != 0
            && hadamard(self.source, predicted) * 100.0
                > most() as f64 * predicted.satd(self.source, 0, 0, 16)? as f64
        {
            return Ok(false);
        }
        let factor = f64::from(1u32 << (self.qp / 6)) / 4.0;
        let norms: [f64; 8] = BASIS.map(|r| r.iter().map(|v| v * v).sum::<f64>() / 64.0);
        let weight = t::rate_weight(self.qp)? as f64;
        let unit = 512.0 * f64::from(cabac::BIT);
        let mut luma = candidate.luma.clone();
        let mut estimated = 0.0;
        let mut kept: [([i32; 64], [f64; 64], [f64; 64]); 4] = [([0; 64], [0.0; 64], [0.0; 64]); 4];
        luma.eight = true;
        luma.tile.clone_from(predicted);
        luma.levels = [[0; 16]; 16];
        for b in 0..4 {
            let (x0, y0) = (b % 2 * 8, b / 2 * 8);
            let mut r = [0.0; 64];
            for y in 0..8 {
                for x in 0..8 {
                    let at = Tile::at(x0 + x, y0 + y);
                    r[y * 8 + x] = f64::from(self.source.0[at]) - f64::from(predicted.0[at]);
                }
            }
            let mut h = [0.0; 64];
            for y in 0..8 {
                for u in 0..8 {
                    h[y * 8 + u] = (0..8).map(|x| r[y * 8 + x] * BASIS[u][x]).sum::<f64>() / 8.0;
                }
            }
            let mut real = [0.0; 64];
            let mut energy = [0.0; 64];
            let mut levels = [0i32; 64];
            for (i, &p) in tables::ZIGZAG_8X8.iter().enumerate() {
                let (v, u) = (usize::from(p) / 8, usize::from(p) % 8);
                let c = (0..8).map(|y| h[y * 8 + u] * BASIS[v][y]).sum::<f64>() / 8.0;
                let step = f64::from(scale(self.qp, usize::from(p))) * factor;
                real[i] = 64.0 * c / (norms[u] * norms[v]) / step;
                energy[i] = step * step * norms[u] * norms[v] / 4096.0;
                levels[i] = ((real[i].abs() + offset()) as i32) * if real[i] < 0.0 { -1 } else { 1 };
            }
            let rate = |levels: &[i32; 64]| {
                let mut e = self.contexts.estimate();
                bins(&mut e, levels);
                f64::from(e.rate)
            };
            let mut old = rate(&levels);
            let mut found = 0;
            for i in (0..64).rev() {
                if before() || found == refined() {
                    break;
                }
                if !(1..=2).contains(&levels[i].unsigned_abs()) {
                    continue;
                }
                found += 1;
                let nearest = real[i].round() as i32;
                for level in [nearest, nearest - nearest.signum(), 0] {
                    let was = levels[i];
                    if level == was {
                        continue;
                    }
                    levels[i] = level;
                    let new = rate(&levels);
                    let error = |l: i32| energy[i] * (real[i] - f64::from(l)).powi(2);
                    if unit * (error(level) - error(was)) + weight * (new - old) < 0.0 {
                        old = new;
                    } else {
                        levels[i] = was;
                    }
                }
            }
            let gain: f64 = (0..64)
                .map(|i| energy[i] * (real[i].powi(2) - (real[i] - f64::from(levels[i])).powi(2)))
                .sum();
            if unit * gain <= weight * old {
                levels = [0; 64];
            }
            estimated += (0..64)
                .map(|i| energy[i] * (real[i] - f64::from(levels[i])).powi(2))
                .sum::<f64>();
            kept[b] = (levels, real, energy);
            let mut raster = [0; 64];
            for (i, &p) in tables::ZIGZAG_8X8.iter().enumerate() {
                raster[usize::from(p)] = levels[i];
                luma.levels[4 * b + i % 4][t::SCAN[i / 4]] = levels[i];
            }
            for (p, v) in inverse(&raster, self.qp).into_iter().enumerate() {
                let at = Tile::at(x0 + p % 8, y0 + p / 8);
                luma.tile.0[at] = (i32::from(predicted.0[at]) + v).clamp(0, 255) as u8;
            }
        }
        let inter = candidate.inter.as_ref();
        let patterns = summarise(&luma, &candidate.chroma, false).0;
        if patterns.0 == 0 {
            luma.eight = false;
        }
        let chroma = self.chroma_error(&candidate.chroma)?;
        let (rate4, _) = self.rate(&candidate.luma, &candidate.chroma, inter, candidate.state.cabac.patterns())?;
        let (rate8, mb) = self.rate(&luma, &candidate.chroma, inter, patterns)?;
        let four = self.cost(self.luma_error(&candidate.luma)? + chroma, rate4)?;
        let luma8 = if cheap() { estimated.round() as u64 } else { self.luma_error(&luma)? };
        let eight = self.cost(luma8 + chroma, rate8)?;
        if let Some(log) = log() {
            use std::io::Write;
            let sa8d = hadamard(self.source, predicted);
            let four_levels = candidate.luma.levels.as_flattened();
            let nonzero = four_levels.iter().filter(|&&l| l != 0).count();
            let sum: u32 = four_levels.iter().map(|l| l.unsigned_abs()).sum();
            let blocks = candidate.luma.levels.iter().filter(|b| b.iter().any(|&l| l != 0)).count();
            let dc = candidate.luma.levels.iter().map(|b| b[0].unsigned_abs()).sum::<u32>();
            let nonzero8 = luma.levels.as_flattened().iter().filter(|&&l| l != 0).count();
            let n = self.context.cabac();
            let near = [n.left, n.top].iter().map(|m| u8::from(m.is_some_and(|m| m.eight))).sum::<u8>();
            if let Ok(mut log) = log.lock() {
                let _ = writeln!(
                    log,
                    "{},{},{},{},{},{},{},{},{},{},{},{},{},{},{}",
                    u8::from(self.context.b_slice),
                    inter.map_or(9, |i| i.len),
                    predicted.satd(self.source, 0, 0, 16)?,
                    sa8d as u64,
                    self.luma_error(&candidate.luma)?,
                    self.luma_error(&luma)?,
                    rate4,
                    rate8,
                    nonzero,
                    sum,
                    blocks,
                    dc,
                    nonzero8,
                    near,
                    i64::try_from(eight).unwrap_or(0) - i64::try_from(four).unwrap_or(0),
                );
            }
        }
        if eight >= four || admit(&luma, &candidate.chroma, inter, self.context).is_err() {
            return Ok(false);
        }
        if before() {
            for (b, (levels, real, energy)) in kept.iter_mut().enumerate() {
                if levels.iter().all(|&l| l == 0) {
                    continue;
                }
                let rate = |levels: &[i32; 64]| {
                    let mut e = self.contexts.estimate();
                    bins(&mut e, levels);
                    f64::from(e.rate)
                };
                let mut old = rate(levels);
                let mut found = 0;
                for i in (0..64).rev() {
                    if found == refined() {
                        break;
                    }
                    if !(1..=2).contains(&levels[i].unsigned_abs()) {
                        continue;
                    }
                    found += 1;
                    let nearest = real[i].round() as i32;
                    for level in [nearest, nearest - nearest.signum(), 0] {
                        let was = levels[i];
                        if level == was {
                            continue;
                        }
                        levels[i] = level;
                        let new = rate(levels);
                        let error = |l: i32| energy[i] * (real[i] - f64::from(l)).powi(2);
                        if unit * (error(level) - error(was)) + weight * (new - old) < 0.0 {
                            old = new;
                        } else {
                            levels[i] = was;
                        }
                    }
                }
                let gain: f64 = (0..64)
                    .map(|i| energy[i] * (real[i].powi(2) - (real[i] - f64::from(levels[i])).powi(2)))
                    .sum();
                if unit * gain <= weight * old {
                    *levels = [0; 64];
                }
                let (x0, y0) = (b % 2 * 8, b / 2 * 8);
                let mut raster = [0; 64];
                for (i, &p) in tables::ZIGZAG_8X8.iter().enumerate() {
                    raster[usize::from(p)] = levels[i];
                    luma.levels[4 * b + i % 4][t::SCAN[i / 4]] = levels[i];
                }
                for (p, v) in inverse(&raster, self.qp).into_iter().enumerate() {
                    let at = Tile::at(x0 + p % 8, y0 + p / 8);
                    luma.tile.0[at] = (i32::from(predicted.0[at]) + v).clamp(0, 255) as u8;
                }
            }
            let patterns = summarise(&luma, &candidate.chroma, false).0;
            luma.eight = patterns.0 != 0;
            let (rate, mb) = self.rate(&luma, &candidate.chroma, inter, patterns)?;
            candidate.state.counts = Residuals::new(&luma, &candidate.chroma, false)?.counts();
            candidate.state.cabac = mb;
            candidate.key.rate = rate;
            candidate.key.cost = self.cost(self.luma_error(&luma)? + chroma, rate)?;
            candidate.luma = luma;
            return Ok(true);
        }
        candidate.state.counts = Residuals::new(&luma, &candidate.chroma, false)?.counts();
        candidate.state.cabac = mb;
        candidate.key.rate = rate8;
        candidate.key.cost = eight;
        candidate.luma = luma;
        Ok(true)
    }
}
