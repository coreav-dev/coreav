#![forbid(unsafe_code)]

use crate::{Error, Result};
use coreav_tables_h264::ZIGZAG_8X8;
use std::sync::LazyLock;

/// normAdjust8x8 of clause 8.5.9.
const ADJUST: [[i32; 6]; 6] = [
    [20, 18, 32, 19, 25, 24],
    [22, 19, 35, 21, 28, 26],
    [26, 23, 42, 24, 33, 31],
    [28, 25, 45, 26, 35, 33],
    [32, 28, 51, 30, 40, 38],
    [36, 32, 58, 34, 46, 43],
];

/// The squared lengths of the rows of the transform matrix, in units of 1/8
/// of clause 8.5.13's.
const NORMS: [u64; 8] = [512, 578, 320, 578, 512, 578, 320, 578];

/// A level of 1 stands for `divisor / UNIT` in a [`Forward`] coefficient.
const UNIT: u64 = 1 << 14;
const OFFSET: u64 = 2;
const OFFSET_DENOMINATOR: u64 = 12;

/// A dividend of [`Quant::quantized`] is below 2^35 and a divisor below
/// 2^33, so multiplying by the reciprocal in units of 1/2^68, rounded up,
/// and dropping 68 bits divides exactly.
const RECIPROCAL: u32 = 68;

/// The largest sum of coefficient magnitudes for which every intermediate
/// value of the inverse transform is in its range: a coefficient adds at
/// most 9/4 of itself to any of them.
const LINEAR: u32 = 14000;

static QUANT: LazyLock<[Quant; 52]> =
    LazyLock::new(|| std::array::from_fn(|qp| Quant::new(qp as u8)));

/// The positions of the 8x8 frame scan of clause 6.4.8, column by column.
/// Every block of 64 coefficients or levels here is stored that way, so
/// that each pass of a transform works on whole rows.
pub(crate) static SCAN: LazyLock<[usize; 64]> =
    LazyLock::new(|| ZIGZAG_8X8.map(|p| usize::from(p % 8 * 8 + p / 8)));

/// The index in [`SCAN`] of each position.
pub(crate) static INDEX: LazyLock<[u8; 64]> = LazyLock::new(|| {
    let mut index = [0; 64];
    for (i, &p) in (0u8..).zip(&*SCAN) {
        if let Some(index) = index.get_mut(p) {
            *index = i;
        }
    }
    index
});

/// The bits of `mask` that are set, lowest first.
pub(crate) fn bits(mut mask: u64) -> impl Iterator<Item = usize> {
    std::iter::from_fn(move || {
        let bit = mask.trailing_zeros();
        mask &= mask.wrapping_sub(1);
        (bit < 64).then_some(bit as usize)
    })
}

/// The forward transform of an 8x8 residual of 8-bit samples by the matrix
/// of 8 times clause 8.5.13's values. A coefficient is at most
/// 255 * 64 * 64 in magnitude.
#[derive(Clone, Copy)]
pub(crate) struct Forward([i32; 64]);

impl Forward {
    pub(crate) fn zero() -> Self {
        Self([0; 64])
    }
}

/// Quantizer constants of one QP by position.
pub(crate) struct Quant {
    zero: [i32; 64],
    scale: [i32; 64],
    norm: [u32; 64],
    divisor: [u64; 64],
    reciprocal: [u64; 64],
}

fn norm(p: usize) -> u64 {
    NORMS.get(p / 8).copied().unwrap_or(0) * NORMS.get(p % 8).copied().unwrap_or(0)
}

impl Quant {
    fn new(qp: u8) -> Self {
        let scale = |p: usize| {
            let class = match (p / 8 % 4, p % 4) {
                (0, 0) => 0,
                (1 | 3, 1 | 3) => 1,
                (2, 2) => 2,
                (0, 1 | 3) | (1 | 3, 0) => 3,
                (0, 2) | (2, 0) => 4,
                _ => 5,
            };
            ADJUST
                .get(usize::from(qp % 6))
                .and_then(|row| row.get(class))
                .map_or(1, |&v| v << (qp / 6))
        };
        let divisor = |p: usize| norm(p) * u64::from(scale(p).unsigned_abs());
        Self {
            zero: std::array::from_fn(|p| {
                let divisor = divisor(p);
                let bound = divisor * (OFFSET_DENOMINATOR - OFFSET) - 1;
                i32::try_from(bound / (UNIT * OFFSET_DENOMINATOR)).unwrap_or(i32::MAX)
            }),
            scale: std::array::from_fn(scale),
            norm: std::array::from_fn(|p| norm(p) as u32),
            divisor: std::array::from_fn(divisor),
            reciprocal: std::array::from_fn(|p| {
                (1u128 << RECIPROCAL).div_ceil(u128::from(divisor(p))) as u64
            }),
        }
    }

    pub(crate) fn of(qp: u8) -> Result<&'static Self> {
        QUANT.get(usize::from(qp)).ok_or(Error::Internal)
    }

    /// The positions whose levels are not 0, as bits of their index.
    pub(crate) fn coded(&self, forward: &Forward) -> u64 {
        let mut coded = 0;
        for (row, (c, zero)) in forward
            .0
            .chunks_exact(8)
            .zip(self.zero.chunks_exact(8))
            .enumerate()
        {
            let mut bits = 0u32;
            for ((c, &zero), bit) in c.iter().zip(zero).zip([1u32, 2, 4, 8, 16, 32, 64, 128]) {
                bits |= u32::from(c.wrapping_abs() > zero).wrapping_neg() & bit;
            }
            coded |= u64::from(bits) << (8 * row);
        }
        coded
    }

    #[inline(always)]
    fn quantized(&self, forward: &Forward, p: usize, offset: u64, of: u64) -> Result<i32> {
        let (Some(&c), Some(&divisor), Some(&reciprocal)) = (
            forward.0.get(p),
            self.divisor.get(p),
            self.reciprocal.get(p),
        ) else {
            return Err(Error::Internal);
        };
        let dividend = u64::from(c.unsigned_abs()) * UNIT + divisor * offset / of;
        let magnitude = (u128::from(dividend) * u128::from(reciprocal)) >> RECIPROCAL;
        Ok(magnitude as i32 * c.signum())
    }

    pub(crate) fn level(&self, forward: &Forward, p: usize) -> Result<i32> {
        self.quantized(forward, p, OFFSET, OFFSET_DENOMINATOR)
    }

    pub(crate) fn nearest_level(&self, forward: &Forward, p: usize) -> Result<i32> {
        self.quantized(forward, p, 1, 2)
    }

    /// How much less squared error level `level` at position `p`
    /// leaves than level 0, in 1/[`GAIN`], before the rounding of the
    /// inverse transform.
    pub(crate) fn gain(&self, forward: &Forward, p: usize, level: i32) -> Result<i64> {
        let c = i64::from(*forward.0.get(p).ok_or(Error::Internal)?);
        let scale = i64::from(*self.scale.get(p).ok_or(Error::Internal)?);
        let norm = i64::from(*self.norm.get(p).ok_or(Error::Internal)?);
        let scaled = i64::from(level) * scale;
        Ok((2 * scaled * c * UNIT as i64 - scaled * scaled * norm) >> 14)
    }

    /// The residual samples of `levels`, by position, or
    /// [`Error::Coefficient`] when a value of the inverse transform leaves
    /// its range.
    pub(crate) fn residual(&self, levels: &[i32; 64]) -> Result<[i32; 64]> {
        let mut scaled = [0i32; 64];
        let mut magnitude = 0u32;
        for ((out, &level), &scale) in scaled.iter_mut().zip(levels).zip(&self.scale) {
            *out = level.wrapping_mul(scale).wrapping_add(2) >> 2;
            magnitude = magnitude.saturating_add(out.unsigned_abs());
        }
        let out = if magnitude <= LINEAR {
            inverse::<false>(scaled)
        } else {
            inverse::<true>(scaled)
        };
        out.ok_or(Error::Coefficient)
    }
}

/// The unit of [`Quant::gain`].
pub(crate) const GAIN_SHIFT: u32 = 14;

type Lanes = [i32; 8];

#[inline(always)]
fn each(mut a: Lanes, f: impl Fn(i32) -> i32) -> Lanes {
    for a in &mut a {
        *a = f(*a);
    }
    a
}

#[inline(always)]
fn both(mut a: Lanes, b: Lanes, f: impl Fn(i32, i32) -> i32) -> Lanes {
    for (a, b) in a.iter_mut().zip(b) {
        *a = f(*a, b);
    }
    a
}

#[inline(always)]
fn add(a: Lanes, b: Lanes) -> Lanes {
    both(a, b, i32::wrapping_add)
}

#[inline(always)]
fn sub(a: Lanes, b: Lanes) -> Lanes {
    both(a, b, i32::wrapping_sub)
}

fn transposed(rows: &[Lanes; 8]) -> [Lanes; 8] {
    let mut out = [[0; 8]; 8];
    for (i, row) in rows.iter().enumerate() {
        for (out, &value) in out.iter_mut().zip(row) {
            if let Some(out) = out.get_mut(i) {
                *out = value;
            }
        }
    }
    out
}

/// One pass of the forward transform over eight columns.
#[inline(always)]
fn forward_pass(rows: [Lanes; 8]) -> [Lanes; 8] {
    let [x0, x1, x2, x3, x4, x5, x6, x7] = rows;
    let (s0, s1, s2, s3) = (add(x0, x7), add(x1, x6), add(x2, x5), add(x3, x4));
    let (d0, d1, d2, d3) = (sub(x0, x7), sub(x1, x6), sub(x2, x5), sub(x3, x4));
    let (a0, a1, a2, a3) = (add(s0, s3), add(s1, s2), sub(s0, s3), sub(s1, s2));
    let three = |a| both(a, a, |a, b| a.wrapping_add(b << 1));
    let ten = |a| both(a, a, |a, b| (a << 3).wrapping_add(b << 1));
    let twice = |a| each(a, |a| a << 1);
    let four = |a| each(a, |a| a << 2);
    let (t0, t1, t2, t3) = (three(d0), three(d1), three(d2), three(d3));
    [
        both(a0, a1, |a, b| a.wrapping_add(b) << 3),
        add(add(four(t0), ten(d1)), add(twice(t2), t3)),
        both(a2, a3, |a, b| (a << 3).wrapping_add(b << 2)),
        sub(ten(d0), add(add(t1, four(t2)), twice(t3))),
        both(a0, a1, |a, b| a.wrapping_sub(b) << 3),
        add(sub(twice(t0), four(t1)), add(t2, ten(d3))),
        both(a2, a3, |a, b| (a << 2).wrapping_sub(b << 3)),
        add(sub(t0, twice(t1)), sub(ten(d2), four(t3))),
    ]
}

/// The forward transform of the 8x8 block at `at`.
pub(crate) fn forward(
    source: &[u8],
    predicted: &[u8],
    at: usize,
    stride: usize,
) -> Result<Forward> {
    crate::kernels::forward8(source, predicted, at, stride).map(Forward)
}

pub(crate) fn forward_scalar(source: &[u8], predicted: &[u8], stride: usize) -> Result<[i32; 64]> {
    let mut rows = [[0; 8]; 8];
    for (y, row) in rows.iter_mut().enumerate() {
        let samples = |plane: &[u8]| plane.get(y * stride..)?.first_chunk::<8>().copied();
        let (Some(s), Some(p)) = (samples(source), samples(predicted)) else {
            return Err(Error::Internal);
        };
        for ((r, s), p) in row.iter_mut().zip(s).zip(p) {
            *r = i32::from(s) - i32::from(p);
        }
    }
    let rows = forward_pass(transposed(&forward_pass(rows)));
    let mut out = [0; 64];
    for (out, row) in out.chunks_exact_mut(8).zip(rows) {
        out.copy_from_slice(&row);
    }
    Ok(out)
}

/// One pass of the inverse transform of clause 8.5.13 over eight columns,
/// and the bitwise or of its values plus 32768 when `CHECKED`.
#[inline(always)]
fn inverse_pass<const CHECKED: bool>(d: [Lanes; 8], any: &mut u32) -> [Lanes; 8] {
    let mut seen = |values: &[Lanes; 8]| {
        if CHECKED {
            *any |= values
                .iter()
                .flatten()
                .fold(0, |any, &v| any | v.wrapping_add(32768) as u32);
        }
    };
    seen(&d);
    let [d0, d1, d2, d3, d4, d5, d6, d7] = d;
    let half = |a| each(a, |a| a >> 1);
    let quarter = |a| each(a, |a| a >> 2);
    let e = [
        add(d0, d4),
        sub(sub(d5, d3), add(d7, half(d7))),
        sub(d0, d4),
        sub(add(d1, d7), add(d3, half(d3))),
        sub(half(d2), d6),
        add(sub(d7, d1), add(d5, half(d5))),
        add(d2, half(d6)),
        add(add(d3, d5), add(d1, half(d1))),
    ];
    seen(&e);
    let [e0, e1, e2, e3, e4, e5, e6, e7] = e;
    let f = [
        add(e0, e6),
        add(e1, quarter(e7)),
        add(e2, e4),
        add(e3, quarter(e5)),
        sub(e2, e4),
        sub(quarter(e3), e5),
        sub(e0, e6),
        sub(e7, quarter(e1)),
    ];
    seen(&f);
    let [f0, f1, f2, f3, f4, f5, f6, f7] = f;
    let g = [
        add(f0, f7),
        add(f2, f5),
        add(f4, f3),
        add(f6, f1),
        sub(f6, f1),
        sub(f4, f3),
        sub(f2, f5),
        sub(f0, f7),
    ];
    seen(&g);
    g
}

/// The rounded residual samples, row by row, of the scaled coefficients
/// `scaled`; `None` when `CHECKED` and a value leaves 16 bits.
fn inverse<const CHECKED: bool>(scaled: [i32; 64]) -> Option<[i32; 64]> {
    let mut rows = [[0; 8]; 8];
    for (row, values) in rows.iter_mut().zip(scaled.chunks_exact(8)) {
        row.copy_from_slice(values);
    }
    let mut any = 0;
    let rows = inverse_pass::<CHECKED>(rows, &mut any);
    let rows = inverse_pass::<CHECKED>(transposed(&rows), &mut any);
    let mut out = [0; 64];
    for (out, row) in out.chunks_exact_mut(8).zip(rows) {
        for (out, value) in out.iter_mut().zip(row) {
            *out = (value + 32) >> 6;
        }
    }
    (any >> 16 == 0).then_some(out)
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::indexing_slicing)]
mod tests {
    use super::*;

    const MATRIX: [[i64; 8]; 8] = [
        [8, 8, 8, 8, 8, 8, 8, 8],
        [12, 10, 6, 3, -3, -6, -10, -12],
        [8, 4, -4, -8, -8, -4, 4, 8],
        [10, -3, -12, -6, 6, 12, 3, -10],
        [8, -8, -8, 8, 8, -8, -8, 8],
        [6, -12, 3, 10, -10, -3, 12, -6],
        [4, -8, 8, -4, -4, 8, -8, 4],
        [3, -6, 10, -12, 12, -10, 6, -3],
    ];

    fn noise(seed: &mut u64) -> u64 {
        *seed ^= *seed << 13;
        *seed ^= *seed >> 7;
        *seed ^= *seed << 17;
        *seed
    }

    fn pairs() -> Vec<([u8; 64], [u8; 64])> {
        let mut seed = 0x9e37_79b9_7f4a_7c15;
        let mut pairs = vec![([0; 64], [255; 64]), ([255; 64], [0; 64])];
        for across in MATRIX {
            for down in MATRIX {
                let sign = |p: usize| down[p / 8] * across[p % 8] > 0;
                pairs.push((
                    std::array::from_fn(|p| u8::from(sign(p)) * 255),
                    std::array::from_fn(|p| u8::from(!sign(p)) * 255),
                ));
            }
        }
        for spread in [2, 9, 40, 256] {
            for _ in 0..200 {
                let base = noise(&mut seed) % (257 - spread);
                let mut block =
                    || std::array::from_fn(|_| (base + noise(&mut seed) % spread) as u8);
                pairs.push((block(), block()));
            }
        }
        pairs
    }

    #[test]
    fn forward_matches_the_direct_matrix_product() {
        for (source, predicted) in pairs() {
            let got = forward(&source, &predicted, 0, 8).unwrap();
            for u in 0..8 {
                for v in 0..8 {
                    let direct: i64 = (0..64)
                        .map(|p| {
                            (i64::from(source[p]) - i64::from(predicted[p]))
                                * MATRIX[v][p / 8]
                                * MATRIX[u][p % 8]
                        })
                        .sum();
                    assert_eq!(i64::from(got.0[u * 8 + v]), direct);
                }
            }
        }
    }

    #[test]
    fn levels_match_exact_division_and_coded_names_the_ones_that_are_not_0() {
        for (source, predicted) in pairs() {
            let forward = forward(&source, &predicted, 0, 8).unwrap();
            for qp in 0..52 {
                let quant = Quant::of(qp).unwrap();
                let coded = quant.coded(&forward);
                for p in 0..64 {
                    let level = quant.level(&forward, p).unwrap();
                    assert_eq!(coded >> p & 1 == 1, level != 0, "{qp} {p}");
                    let real = forward.0[p] as f64 * 16384.0
                        / (norm(p) as f64 * f64::from(quant.scale[p]));
                    assert!((f64::from(level.abs()) - real.abs() - 1.0 / 6.0).abs() <= 1.0);
                    let nearest = quant.nearest_level(&forward, p).unwrap();
                    assert!((f64::from(nearest) - real).abs() <= 0.5 + 1e-9);
                }
            }
        }
    }

    #[test]
    fn reciprocals_divide_exactly_next_to_every_step() {
        const LARGEST: u64 = 255 * 64 * 64;
        for qp in 0..52 {
            let quant = Quant::of(qp).unwrap();
            for p in 0..64 {
                let divisor = norm(p) * u64::from(quant.scale[p].unsigned_abs());
                let half = divisor / 2;
                let last = LARGEST * UNIT / divisor + 1;
                for level in (0..=last).step_by((last / 50).max(1) as usize) {
                    let c = (level * divisor).saturating_sub(half) / UNIT;
                    for c in c.saturating_sub(2)..=(c + 2).min(LARGEST) {
                        let mut forward = Forward::zero();
                        forward.0[p] = -(c as i32);
                        let exact = (c * UNIT + half) / divisor;
                        assert_eq!(quant.nearest_level(&forward, p).unwrap(), -(exact as i32));
                        let exact = (c * UNIT + divisor / 6) / divisor;
                        assert_eq!(quant.level(&forward, p).unwrap(), -(exact as i32));
                    }
                }
            }
        }
    }

    /// Clause 8.5.13, one line at a time.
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

    fn reference(levels: &[i32; 64], qp: u8) -> [i32; 64] {
        let quant = Quant::of(qp).unwrap();
        let mut d = [0; 64];
        for y in 0..8 {
            for x in 0..8 {
                let scaled = levels[x * 8 + y] * (quant.scale[x * 8 + y] >> (qp / 6)) * 16;
                let shift = i32::from(qp / 6);
                d[y * 8 + x] = if shift >= 6 {
                    scaled << (shift - 6)
                } else {
                    (scaled + (1 << (5 - shift))) >> (6 - shift)
                };
            }
        }
        for row in d.chunks_exact_mut(8) {
            let out = line(std::array::from_fn(|i| row[i]));
            row.copy_from_slice(&out);
        }
        for x in 0..8 {
            let out = line(std::array::from_fn(|i| d[i * 8 + x]));
            for y in 0..8 {
                d[y * 8 + x] = (out[y] + 32) >> 6;
            }
        }
        d
    }

    #[test]
    fn residuals_match_the_clause_and_gains_match_the_error_they_leave() {
        for (source, predicted) in pairs() {
            let forward = forward(&source, &predicted, 0, 8).unwrap();
            for qp in [0, 5, 6, 11, 12, 17, 22, 28, 35, 36, 41, 51] {
                let quant = Quant::of(qp).unwrap();
                let levels: [i32; 64] = std::array::from_fn(|p| quant.level(&forward, p).unwrap());
                let Ok(residual) = quant.residual(&levels) else {
                    continue;
                };
                assert_eq!(residual, reference(&levels, qp));
                let difference = |p: usize| i32::from(source[p]) - i32::from(predicted[p]);
                let before: i64 = (0..64).map(|p| i64::from(difference(p)).pow(2)).sum();
                let after: i64 = (0..64)
                    .map(|p| i64::from(difference(p) - residual[p]).pow(2))
                    .sum();
                let gain: i64 = (0..64)
                    .map(|p| quant.gain(&forward, p, levels[p]).unwrap())
                    .sum();
                let error = (before - (gain >> GAIN_SHIFT) - after).abs();
                let slack = 24 + 2 * ((after as f64).sqrt() * 8.0) as i64;
                assert!(error <= slack, "{qp}: {error} against {slack}");
            }
        }
    }

    #[test]
    fn a_value_out_of_range_is_refused() {
        let mut levels = [0; 64];
        levels[0] = 32767 / 32;
        assert!(Quant::of(12).unwrap().residual(&levels).is_ok());
        for level in [2047, -2048] {
            levels[0] = level;
            assert!(Quant::of(51).unwrap().residual(&levels).is_err());
        }
        levels = [120; 64];
        assert!(Quant::of(28).unwrap().residual(&levels).is_err());
    }
}
