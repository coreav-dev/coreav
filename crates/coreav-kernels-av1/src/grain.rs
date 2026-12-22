//! The film grain synthesis process (section 7.18.3): the random number
//! process, the generate grain process, the scaling lookup initialization
//! process and the add noise synthesis process.

use crate::tables::GAUSSIAN_SEQUENCE;
use crate::{BitDepth, Pixel, PlaneMut, clip1, round2};

/// `film_grain_params()` (section 5.9.30): every syntax element it reads.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct FilmGrain {
    /// `apply_grain`.
    pub apply_grain: bool,
    /// `grain_seed`.
    pub grain_seed: u16,
    /// `update_grain`.
    pub update_grain: bool,
    /// `film_grain_params_ref_idx`.
    pub film_grain_params_ref_idx: u8,
    /// `num_y_points`, at most 14.
    pub num_y_points: u8,
    /// `point_y_value`.
    pub point_y_value: [u8; 14],
    /// `point_y_scaling`.
    pub point_y_scaling: [u8; 14],
    /// `chroma_scaling_from_luma`.
    pub chroma_scaling_from_luma: bool,
    /// `num_cb_points`, at most 10.
    pub num_cb_points: u8,
    /// `point_cb_value`.
    pub point_cb_value: [u8; 10],
    /// `point_cb_scaling`.
    pub point_cb_scaling: [u8; 10],
    /// `num_cr_points`, at most 10.
    pub num_cr_points: u8,
    /// `point_cr_value`.
    pub point_cr_value: [u8; 10],
    /// `point_cr_scaling`.
    pub point_cr_scaling: [u8; 10],
    /// `grain_scaling_minus_8`.
    pub grain_scaling_minus_8: u8,
    /// `ar_coeff_lag`.
    pub ar_coeff_lag: u8,
    /// `ar_coeffs_y_plus_128`.
    pub ar_coeffs_y_plus_128: [u8; 24],
    /// `ar_coeffs_cb_plus_128`.
    pub ar_coeffs_cb_plus_128: [u8; 25],
    /// `ar_coeffs_cr_plus_128`.
    pub ar_coeffs_cr_plus_128: [u8; 25],
    /// `ar_coeff_shift_minus_6`.
    pub ar_coeff_shift_minus_6: u8,
    /// `grain_scale_shift`.
    pub grain_scale_shift: u8,
    /// `cb_mult`.
    pub cb_mult: u8,
    /// `cb_luma_mult`.
    pub cb_luma_mult: u8,
    /// `cb_offset`.
    pub cb_offset: u16,
    /// `cr_mult`.
    pub cr_mult: u8,
    /// `cr_luma_mult`.
    pub cr_luma_mult: u8,
    /// `cr_offset`.
    pub cr_offset: u16,
    /// `overlap_flag`.
    pub overlap_flag: bool,
    /// `clip_to_restricted_range`.
    pub clip_to_restricted_range: bool,
}

impl FilmGrain {
    /// Every element 0 (`reset_grain_params()`).
    pub const NONE: FilmGrain = FilmGrain {
        apply_grain: false,
        grain_seed: 0,
        update_grain: false,
        film_grain_params_ref_idx: 0,
        num_y_points: 0,
        point_y_value: [0; 14],
        point_y_scaling: [0; 14],
        chroma_scaling_from_luma: false,
        num_cb_points: 0,
        point_cb_value: [0; 10],
        point_cb_scaling: [0; 10],
        num_cr_points: 0,
        point_cr_value: [0; 10],
        point_cr_scaling: [0; 10],
        grain_scaling_minus_8: 0,
        ar_coeff_lag: 0,
        ar_coeffs_y_plus_128: [0; 24],
        ar_coeffs_cb_plus_128: [0; 25],
        ar_coeffs_cr_plus_128: [0; 25],
        ar_coeff_shift_minus_6: 0,
        grain_scale_shift: 0,
        cb_mult: 0,
        cb_luma_mult: 0,
        cb_offset: 0,
        cr_mult: 0,
        cr_luma_mult: 0,
        cr_offset: 0,
        overlap_flag: false,
        clip_to_restricted_range: false,
    };
}

/// The frame the film grain synthesis process adds noise to.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct GrainFrame {
    /// `w`: the width of the luma plane, `UpscaledWidth`.
    pub w: usize,
    /// `h`: the height of the luma plane, `FrameHeight`.
    pub h: usize,
    /// `subX`.
    pub sub_x: bool,
    /// `subY`.
    pub sub_y: bool,
    /// `mono_chrome`.
    pub mono_chrome: bool,
    /// Whether `matrix_coefficients` is `MC_IDENTITY`.
    pub mc_identity: bool,
}

const LUMA_W: usize = 82;
const LUMA_H: usize = 73;

/// `RandomRegister` and the random number process (section 7.18.3.2).
struct Random(u32);

impl Random {
    /// `get_random_number( bits )`.
    fn number(&mut self, bits: u32) -> usize {
        let r = self.0;
        let bit = (r ^ (r >> 1) ^ (r >> 3) ^ (r >> 12)) & 1;
        let r = (r >> 1) | (bit << 15);
        self.0 = r;
        ((r >> (16 - bits)) & ((1 << bits) - 1)) as usize
    }
}

/// A grain array, `w` samples wide and `h` high.
struct Grain {
    w: usize,
    h: usize,
    data: Vec<i64>,
}

impl Grain {
    /// White noise (section 7.18.3.3): `Round2` by `shift` of a Gaussian
    /// sequence entry per sample when `on`, drawn row by row, else 0.
    fn white_noise(w: usize, h: usize, on: bool, random: &mut Random, shift: u32) -> Self {
        let data = (0..w * h)
            .map(|_| {
                let g = if on {
                    GAUSSIAN_SEQUENCE
                        .get(random.number(11))
                        .map_or(0, |&g| i64::from(g))
                } else {
                    0
                };
                round2(g, shift)
            })
            .collect();
        Grain { w, h, data }
    }

    fn empty() -> Self {
        Grain {
            w: 0,
            h: 0,
            data: Vec::new(),
        }
    }

    fn at(&self, y: usize, x: usize) -> i64 {
        if x < self.w && y < self.h {
            self.data.get(y * self.w + x).copied().unwrap_or(0)
        } else {
            0
        }
    }

    fn set(&mut self, y: usize, x: usize, v: i64) {
        if x < self.w
            && y < self.h
            && let Some(g) = self.data.get_mut(y * self.w + x)
        {
            *g = v;
        }
    }
}

/// `GrainMin` and `GrainMax`.
#[derive(Clone, Copy)]
struct Range {
    min: i64,
    max: i64,
}

impl Range {
    fn clip(self, v: i64) -> i64 {
        v.clamp(self.min, self.max)
    }
}

/// The generate grain process (section 7.18.3.3): `LumaGrain`, and
/// `CbGrain` and `CrGrain` unless the frame is monochrome.
fn generate(g: &FilmGrain, f: &GrainFrame, bit_depth: BitDepth, range: Range) -> [Grain; 3] {
    let seed = u32::from(g.grain_seed);
    let noise_shift = 12 - bit_depth.bits() + u32::from(g.grain_scale_shift);
    let ar_shift = u32::from(g.ar_coeff_shift_minus_6) + 6;
    let lag = isize::from(g.ar_coeff_lag);
    let mut luma = Grain::white_noise(
        LUMA_W,
        LUMA_H,
        g.num_y_points > 0,
        &mut Random(seed),
        noise_shift,
    );
    for y in 3..LUMA_H {
        for x in 3..LUMA_W - 3 {
            let mut s = 0;
            let mut pos = 0;
            for dy in -lag..=0 {
                for dx in -lag..=lag {
                    if dy == 0 && dx == 0 {
                        break;
                    }
                    let c = g
                        .ar_coeffs_y_plus_128
                        .get(pos)
                        .map_or(0, |&c| i64::from(c) - 128);
                    s += luma.at(y.wrapping_add_signed(dy), x.wrapping_add_signed(dx)) * c;
                    pos += 1;
                }
            }
            luma.set(y, x, range.clip(luma.at(y, x) + round2(s, ar_shift)));
        }
    }
    if f.mono_chrome {
        return [luma, Grain::empty(), Grain::empty()];
    }
    let (sub_x, sub_y) = (usize::from(f.sub_x), usize::from(f.sub_y));
    let chroma_w = if f.sub_x { 44 } else { 82 };
    let chroma_h = if f.sub_y { 38 } else { 73 };
    let csfl = g.chroma_scaling_from_luma;
    let mut cb = Grain::white_noise(
        chroma_w,
        chroma_h,
        g.num_cb_points > 0 || csfl,
        &mut Random(seed ^ 0xb524),
        noise_shift,
    );
    let mut cr = Grain::white_noise(
        chroma_w,
        chroma_h,
        g.num_cr_points > 0 || csfl,
        &mut Random(seed ^ 0x49d8),
        noise_shift,
    );
    for y in 3..chroma_h {
        for x in 3..chroma_w - 3 {
            let (mut s0, mut s1) = (0, 0);
            let mut pos = 0;
            for dy in -lag..=0 {
                for dx in -lag..=lag {
                    let c0 = g
                        .ar_coeffs_cb_plus_128
                        .get(pos)
                        .map_or(0, |&c| i64::from(c) - 128);
                    let c1 = g
                        .ar_coeffs_cr_plus_128
                        .get(pos)
                        .map_or(0, |&c| i64::from(c) - 128);
                    if dy == 0 && dx == 0 {
                        if g.num_y_points > 0 {
                            let luma_x = ((x - 3) << sub_x) + 3;
                            let luma_y = ((y - 3) << sub_y) + 3;
                            let mut sum = 0;
                            for i in 0..=sub_y {
                                for j in 0..=sub_x {
                                    sum += luma.at(luma_y + i, luma_x + j);
                                }
                            }
                            let avg = round2(sum, (sub_x + sub_y) as u32);
                            s0 += avg * c0;
                            s1 += avg * c1;
                        }
                        break;
                    }
                    let (ry, rx) = (y.wrapping_add_signed(dy), x.wrapping_add_signed(dx));
                    s0 += cb.at(ry, rx) * c0;
                    s1 += cr.at(ry, rx) * c1;
                    pos += 1;
                }
            }
            cb.set(y, x, range.clip(cb.at(y, x) + round2(s0, ar_shift)));
            cr.set(y, x, range.clip(cr.at(y, x) + round2(s1, ar_shift)));
        }
    }
    [luma, cb, cr]
}

/// `ScalingLut[ plane ]` (section 7.18.3.4) from the first `count`
/// points, or `None` when there are more points than values or they are
/// not in increasing order.
fn scaling_lut(values: &[u8], scalings: &[u8], count: u8) -> Option<[i64; 256]> {
    let n = usize::from(count);
    let points: Vec<(i64, i64)> = values
        .get(..n)?
        .iter()
        .zip(scalings.get(..n)?)
        .map(|(&x, &y)| (i64::from(x), i64::from(y)))
        .collect();
    let mut lut = [0i64; 256];
    let (Some(&(first_x, first_y)), Some(&(last_x, last_y))) = (points.first(), points.last())
    else {
        return Some(lut);
    };
    for v in lut.iter_mut().take(first_x as usize) {
        *v = first_y;
    }
    for pair in points.windows(2) {
        let [(x0, y0), (x1, y1)] = *pair else {
            return None;
        };
        let delta_x = x1 - x0;
        if delta_x <= 0 {
            return None;
        }
        let delta = (y1 - y0) * ((65536 + (delta_x >> 1)) / delta_x);
        for x in 0..delta_x {
            *lut.get_mut((x0 + x) as usize)? = y0 + ((x * delta + 32768) >> 16);
        }
    }
    for v in lut.iter_mut().skip(last_x as usize) {
        *v = last_y;
    }
    Some(lut)
}

/// `scale_lut( plane, index )`, for an `index` from 0 to the largest sample.
fn scale_lut(lut: &[i64; 256], index: i64, bit_depth: BitDepth) -> i64 {
    let shift = bit_depth.bits() - 8;
    let x = (index >> shift).clamp(0, 255) as usize;
    let rem = index - ((x as i64) << shift);
    let start = lut.get(x).copied().unwrap_or(0);
    if shift == 0 || x == 255 {
        start
    } else {
        let end = lut.get(x + 1).copied().unwrap_or(0);
        start + round2((end - start) * rem, shift)
    }
}

/// One plane of `noiseStripe[ lumaNum ]`: `rows` rows of `w` samples.
struct Stripe {
    w: usize,
    rows: usize,
    data: Vec<i32>,
}

impl Stripe {
    fn at(&self, i: usize, x: usize) -> i64 {
        if x < self.w && i < self.rows {
            self.data.get(i * self.w + x).map_or(0, |&v| i64::from(v))
        } else {
            0
        }
    }

    fn set(&mut self, i: usize, x: usize, v: i64) {
        if x < self.w
            && i < self.rows
            && let Some(s) = self.data.get_mut(i * self.w + x)
        {
            *s = v as i32;
        }
    }
}

/// What the add noise synthesis process reads besides the samples.
struct Synthesis<'a> {
    grain: &'a FilmGrain,
    frame: GrainFrame,
    bit_depth: BitDepth,
    range: Range,
    num_planes: usize,
    /// `LumaGrain`, `CbGrain` and `CrGrain`.
    grains: [Grain; 3],
    /// `ScalingLut`.
    luts: [[i64; 256]; 3],
    /// The 16-sample blocks across the width of half the luma plane.
    blocks: usize,
}

impl Synthesis<'_> {
    /// `(planeSubX, planeSubY)` of `plane`.
    fn sub(&self, plane: usize) -> (usize, usize) {
        if plane == 0 {
            (0, 0)
        } else {
            (usize::from(self.frame.sub_x), usize::from(self.frame.sub_y))
        }
    }

    /// `noiseStripe[ lumaNum ]` (section 7.18.3.5).
    fn stripe(&self, luma_num: usize) -> [Stripe; 3] {
        let g = self.grain;
        let mut random = Random(u32::from(g.grain_seed));
        random.0 ^= (((luma_num * 37 + 178) & 255) << 8) as u32;
        random.0 ^= ((luma_num * 173 + 105) & 255) as u32;
        let mut stripes: [Stripe; 3] = std::array::from_fn(|plane| {
            let (psx, psy) = self.sub(plane);
            let (w, rows) = if plane < self.num_planes {
                (
                    if psx == 1 {
                        16 * self.blocks + 1
                    } else {
                        32 * self.blocks + 2
                    },
                    34 >> psy,
                )
            } else {
                (0, 0)
            };
            Stripe {
                w,
                rows,
                data: vec![0; w * rows],
            }
        });
        for block in 0..self.blocks {
            let x = block * 16;
            let rand = random.number(8);
            let (offset_x, offset_y) = (rand >> 4, rand & 15);
            for (plane, (stripe, grain)) in stripes
                .iter_mut()
                .zip(&self.grains)
                .enumerate()
                .take(self.num_planes)
            {
                let (psx, psy) = self.sub(plane);
                let plane_offset_x = if psx == 1 {
                    6 + offset_x
                } else {
                    9 + offset_x * 2
                };
                let plane_offset_y = if psy == 1 {
                    6 + offset_y
                } else {
                    9 + offset_y * 2
                };
                for i in 0..34 >> psy {
                    for j in 0..34 >> psx {
                        let mut v = grain.at(plane_offset_y + i, plane_offset_x + j);
                        let col = if psx == 0 { x * 2 + j } else { x + j };
                        if g.overlap_flag && x > 0 {
                            let old = stripe.at(i, col);
                            if psx == 0 && j < 2 {
                                v = if j == 0 {
                                    old * 27 + v * 17
                                } else {
                                    old * 17 + v * 27
                                };
                                v = self.range.clip(round2(v, 5));
                            } else if psx == 1 && j == 0 {
                                v = self.range.clip(round2(old * 23 + v * 22, 5));
                            }
                        }
                        stripe.set(i, col, v);
                    }
                }
            }
        }
        stripes
    }

    /// `noiseImage[ plane ][ y ][ x ]` for the row `i` of the stripe
    /// `stripe`, blended with the stripe above it, `previous`.
    fn noise(
        &self,
        plane: usize,
        stripe: &[Stripe; 3],
        previous: Option<&[Stripe; 3]>,
        i: usize,
        x: usize,
    ) -> i64 {
        let s = stripe.get(plane).map_or(0, |s| s.at(i, x));
        let Some(previous) = previous.filter(|_| self.grain.overlap_flag) else {
            return s;
        };
        let old = |row: usize| previous.get(plane).map_or(0, |p| p.at(row, x));
        let (_, psy) = self.sub(plane);
        if psy == 0 && i < 2 {
            let old = old(i + 32);
            let v = if i == 0 {
                old * 27 + s * 17
            } else {
                old * 17 + s * 27
            };
            self.range.clip(round2(v, 5))
        } else if psy == 1 && i < 1 {
            self.range.clip(round2(old(i + 16) * 23 + s * 22, 5))
        } else {
            s
        }
    }

    /// The blending of the noise with the samples (section 7.18.3.5) for
    /// the rows of the stripe `luma_num`: chroma first, from the luma
    /// samples before their noise, then luma.
    fn add<P: Pixel>(
        &self,
        planes: &mut [PlaneMut<'_, P>],
        luma_num: usize,
        stripe: &[Stripe; 3],
        previous: Option<&[Stripe; 3]>,
    ) -> Option<()> {
        let g = self.grain;
        let GrainFrame { w, h, .. } = self.frame;
        let bits = self.bit_depth.bits();
        let (min, max_luma, max_chroma) = if g.clip_to_restricted_range {
            let max_luma = 235 << (bits - 8);
            let max_chroma = if self.frame.mc_identity {
                max_luma
            } else {
                240 << (bits - 8)
            };
            (16 << (bits - 8), max_luma, max_chroma)
        } else {
            let max = (256 << (bits - 8)) - 1;
            (0, max, max)
        };
        let scaling_shift = u32::from(g.grain_scaling_minus_8) + 8;
        let (luma, chroma) = planes.split_first_mut()?;
        if self.num_planes > 1 {
            let (sx, sy) = self.sub(1);
            let (cw, ch) = ((w + sx) >> sx, (h + sy) >> sy);
            let first = luma_num << (5 - sy);
            let csfl = g.chroma_scaling_from_luma;
            let params = [
                (g.num_cb_points, g.cb_mult, g.cb_luma_mult, g.cb_offset),
                (g.num_cr_points, g.cr_mult, g.cr_luma_mult, g.cr_offset),
            ];
            for y in first..(first + (32 >> sy)).min(ch) {
                for x in 0..cw {
                    let (luma_x, luma_y) = (x << sx, y << sy);
                    let next_x = (luma_x + 1).min(w - 1);
                    let average = if sx == 1 {
                        round2(luma.at(luma_x, luma_y) + luma.at(next_x, luma_y), 1)
                    } else {
                        luma.at(luma_x, luma_y)
                    };
                    for (k, (view, &(points, mult, luma_mult, offset))) in
                        chroma.iter_mut().zip(&params).enumerate()
                    {
                        if points == 0 && !csfl {
                            continue;
                        }
                        let plane = k + 1;
                        let orig = view.at(x, y);
                        let merged = if csfl {
                            average
                        } else {
                            let combined = average * (i64::from(luma_mult) - 128)
                                + orig * (i64::from(mult) - 128);
                            clip1(
                                (combined >> 6) + ((i64::from(offset) - 256) << (bits - 8)),
                                self.bit_depth,
                            )
                        };
                        let noise = self.noise(plane, stripe, previous, y - first, x);
                        let lut = self.luts.get(plane)?;
                        let noise = round2(
                            scale_lut(lut, merged, self.bit_depth) * noise,
                            scaling_shift,
                        );
                        let v = (orig + noise).clamp(min, max_chroma);
                        view.put(x, y, P::clip(v, self.bit_depth));
                    }
                }
            }
        }
        if g.num_y_points > 0 {
            let first = luma_num << 5;
            for y in first..(first + 32).min(h) {
                for x in 0..w {
                    let orig = luma.at(x, y);
                    let noise = self.noise(0, stripe, previous, y - first, x);
                    let noise = round2(
                        scale_lut(&self.luts[0], orig, self.bit_depth) * noise,
                        scaling_shift,
                    );
                    let v = (orig + noise).clamp(min, max_luma);
                    luma.put(x, y, P::clip(v, self.bit_depth));
                }
            }
        }
        Some(())
    }
}

/// The film grain synthesis process (section 7.18.3) on the output arrays
/// `OutY`, `OutU` and `OutV` of `frame`, which `planes` holds: one plane
/// for a monochrome frame and three otherwise. Returns `None`, writing
/// nothing, when a plane does not hold the frame's samples or a set of
/// scaling points is not in increasing order.
pub fn film_grain<P: Pixel>(
    grain: &FilmGrain,
    planes: &mut [PlaneMut<'_, P>],
    frame: GrainFrame,
    bit_depth: BitDepth,
) -> Option<()> {
    let num_planes = if frame.mono_chrome { 1 } else { 3 };
    let (sx, sy) = (usize::from(frame.sub_x), usize::from(frame.sub_y));
    let (w, h) = (frame.w, frame.h);
    if w == 0 || h == 0 || planes.len() < num_planes {
        return None;
    }
    for (plane, view) in planes.iter().enumerate().take(num_planes) {
        let (pw, ph) = if plane == 0 {
            (w, h)
        } else {
            ((w + sx) >> sx, (h + sy) >> sy)
        };
        if !view.holds(0, 0, pw, ph) {
            return None;
        }
    }
    let g = grain;
    let y_lut = scaling_lut(&g.point_y_value, &g.point_y_scaling, g.num_y_points)?;
    let luts = if g.chroma_scaling_from_luma {
        [y_lut; 3]
    } else {
        [
            y_lut,
            scaling_lut(&g.point_cb_value, &g.point_cb_scaling, g.num_cb_points)?,
            scaling_lut(&g.point_cr_value, &g.point_cr_scaling, g.num_cr_points)?,
        ]
    };
    let center = 128i64 << (bit_depth.bits() - 8);
    let range = Range {
        min: -center,
        max: (256i64 << (bit_depth.bits() - 8)) - 1 - center,
    };
    let synthesis = Synthesis {
        grain,
        frame,
        bit_depth,
        range,
        num_planes,
        grains: generate(grain, &frame, bit_depth, range),
        luts,
        blocks: w.div_ceil(2).div_ceil(16),
    };
    let mut previous = None;
    for luma_num in 0..h.div_ceil(2).div_ceil(16) {
        let stripe = synthesis.stripe(luma_num);
        synthesis.add(planes, luma_num, &stripe, previous.as_ref())?;
        previous = Some(stripe);
    }
    Some(())
}

#[cfg(test)]
mod tests;
