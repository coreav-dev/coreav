//! The film grain synthesis process (section 7.18.3): the random number
//! process, the generate grain process, the scaling lookup initialization
//! process and the add noise synthesis process.

#[cfg(all(target_arch = "x86_64", not(feature = "scalar")))]
use crate::simd::Avx2;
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
    data: Vec<i16>,
}

impl Grain {
    /// White noise (section 7.18.3.3): `Round2` by `shift` of a Gaussian
    /// sequence entry per sample when `on`, drawn row by row, else 0.
    fn white_noise(w: usize, h: usize, on: bool, random: &mut Random, shift: u32) -> Self {
        let mut data = vec![0; w * h];
        if on {
            for g in &mut data {
                let drawn = GAUSSIAN_SEQUENCE.get(random.number(11));
                *g = round2(drawn.map_or(0, |&g| i64::from(g)), shift) as i16;
            }
        }
        Grain { w, data }
    }

    fn empty() -> Self {
        Grain {
            w: 0,
            data: Vec::new(),
        }
    }

    /// The `n` samples from column `x` of row `y`.
    fn row(&self, y: usize, x: usize, n: usize) -> &[i16] {
        let at = y * self.w + x;
        self.data.get(at..at + n).unwrap_or_default()
    }

    /// The auto-regressive filter of section 7.18.3.3 in place: adds to each
    /// sample but those of the first 3 rows and the 3 columns at each side
    /// the ones before it, up to `lag` rows and columns away, weighed by
    /// `coeffs`. `luma( y, sums )` adds the part of a row's sums that comes
    /// from another plane.
    fn filter(
        &mut self,
        coeffs: &[u8],
        lag: usize,
        shift: u32,
        range: Range,
        luma: impl Fn(usize, &mut [i32]),
    ) {
        let lag = lag.min(3);
        let across = 2 * lag + 1;
        let (above, before) = coeffs.split_at(coeffs.len().min(lag * across));
        let w = self.w;
        let mut sums = [0; LUMA_W - 6];
        for y in 3..self.data.len() / w.max(1) {
            sums.fill(0);
            let inside = sums.get_mut(..w - 6).unwrap_or_default();
            luma(y, inside);
            if lag > 0 {
                for (row, weights) in (y - lag..y).zip(above.chunks_exact(across)) {
                    let from = self.data.get(row * w + 3 - lag..).unwrap_or_default();
                    add_weighed(inside, from, weights);
                }
            }
            let rest = self.data.get_mut(y * w..).unwrap_or_default();
            for (x, &sum) in (3..).zip(&*inside) {
                let near = rest.get(x - lag..x).unwrap_or_default();
                let near = near.iter().zip(before);
                let sum = sum + near.map(|(&g, &c)| weighed(g, c)).sum::<i32>();
                if let Some(g) = rest.get_mut(x) {
                    *g = range.clip(i32::from(*g) + ((sum + (1 << (shift - 1))) >> shift));
                }
            }
        }
    }
}

/// `grain` by the weight whose sum with 128 is `coeff`.
fn weighed(grain: i16, coeff: u8) -> i32 {
    i32::from(grain) * (i32::from(coeff) - 128)
}

/// Adds to each of `sums` as many samples of `from` as there are `coeffs`,
/// weighed by them, from one sample after the last on.
fn add_weighed(sums: &mut [i32], from: &[i16], coeffs: &[u8]) {
    for (k, &coeff) in coeffs.iter().enumerate() {
        let from = from.get(k..).unwrap_or_default();
        for (sum, &g) in sums.iter_mut().zip(from) {
            *sum += weighed(g, coeff);
        }
    }
}

/// `GrainMin` and `GrainMax`.
#[derive(Clone, Copy)]
struct Range {
    min: i16,
    max: i16,
}

impl Range {
    fn clip(self, v: i32) -> i16 {
        v.clamp(self.min.into(), self.max.into()) as i16
    }
}

/// The generate grain process (section 7.18.3.3): `LumaGrain`, and
/// `CbGrain` and `CrGrain` unless the frame is monochrome.
fn generate(g: &FilmGrain, f: &GrainFrame, bit_depth: BitDepth, range: Range) -> [Grain; 3] {
    let seed = u32::from(g.grain_seed);
    let noise_shift = 12 - bit_depth.bits() + u32::from(g.grain_scale_shift);
    let ar_shift = u32::from(g.ar_coeff_shift_minus_6) + 6;
    let lag = usize::from(g.ar_coeff_lag);
    let mut luma = Grain::white_noise(
        LUMA_W,
        LUMA_H,
        g.num_y_points > 0,
        &mut Random(seed),
        noise_shift,
    );
    let coeffs = &g.ar_coeffs_y_plus_128;
    luma.filter(coeffs, lag, ar_shift, range, |_, _| {});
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
    for (chroma, coeffs) in [
        (&mut cb, &g.ar_coeffs_cb_plus_128),
        (&mut cr, &g.ar_coeffs_cr_plus_128),
    ] {
        // The weight of the luma grain comes after those of the plane's own.
        let of_luma = coeffs
            .get(2 * lag * (lag + 1))
            .map_or(0, |&c| i32::from(c) - 128);
        chroma.filter(coeffs, lag, ar_shift, range, |y, sums| {
            if g.num_y_points == 0 {
                return;
            }
            let first = luma.row(((y - 3) << sub_y) + 3, 3, LUMA_W - 3);
            let second = luma.row(((y - 3) << sub_y) + 3 + sub_y, 3, LUMA_W - 3);
            let steps = first.chunks(1 << sub_x).zip(second.chunks(1 << sub_x));
            for (sum, (first, second)) in sums.iter_mut().zip(steps) {
                let mut total: i32 = first.iter().map(|&g| i32::from(g)).sum();
                if sub_y == 1 {
                    total += second.iter().map(|&g| i32::from(g)).sum::<i32>();
                }
                let average = (total + ((1 << (sub_x + sub_y)) >> 1)) >> (sub_x + sub_y);
                *sum += average * of_luma;
            }
        });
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

/// `scale_lut( plane, index )` for every `index`, at that index.
pub(crate) type Scaling = [i16; 4096];

fn scaling(lut: &[i64; 256], bit_depth: BitDepth) -> Box<Scaling> {
    let mut all = Box::new([0; 4096]);
    for (index, v) in all.iter_mut().enumerate().take(1 << bit_depth.bits()) {
        *v = scale_lut(lut, index as i64, bit_depth) as i16;
    }
    all
}

/// One plane of `noiseStripe[ lumaNum ]`: rows of `w` samples.
struct Stripe {
    w: usize,
    data: Vec<i16>,
}

impl Stripe {
    /// The row `i`, or nothing past the last.
    fn row(&self, i: usize) -> &[i16] {
        let at = i * self.w;
        self.data.get(at..at + self.w).unwrap_or_default()
    }
}

/// `noise` where two blocks or stripes of it overlap: `old` and `new`
/// weighted by `weights`.
fn overlap(old: i16, new: i16, weights: (i32, i32), range: Range) -> i16 {
    range.clip((i32::from(old) * weights.0 + i32::from(new) * weights.1 + 16) >> 5)
}

/// The weights of the 2 overlapping rows or columns of a plane that is not
/// subsampled in that direction, or of the 1 of a plane that is.
fn overlap_weights(subsampled: usize) -> &'static [(i32, i32)] {
    if subsampled == 0 {
        &[(27, 17), (17, 27)]
    } else {
        &[(23, 22)]
    }
}

/// How the index into `ScalingLut` of a chroma sample is made of the sample
/// and of the average of the luma samples it covers.
#[derive(Clone, Copy)]
pub(crate) struct Merge {
    /// `cb_luma_mult - 128` or `cr_luma_mult - 128`.
    pub(crate) luma_mult: i16,
    /// `cb_mult - 128` or `cr_mult - 128`.
    pub(crate) mult: i16,
    /// `cb_offset - 256` or `cr_offset - 256`, at the bit depth.
    pub(crate) offset: i32,
}

/// Turns `index`, the luma averages of a row, into the row's indexes into
/// `ScalingLut`.
fn merge<P: Pixel>(index: &mut [u16], row: &[P], by: Merge, bit_depth: BitDepth) {
    #[cfg(all(target_arch = "x86_64", not(feature = "scalar")))]
    if let Some(avx2) = Avx2::detect() {
        return avx2.merge_grain_index(index, row, by, bit_depth);
    }
    for (index, sample) in index.iter_mut().zip(row) {
        let combined =
            i64::from(*index) * i64::from(by.luma_mult) + sample.get() * i64::from(by.mult);
        *index = clip1((combined >> 6) + i64::from(by.offset), bit_depth) as u16;
    }
}

/// How noise is scaled and added to the samples of a plane.
#[derive(Clone, Copy)]
pub(crate) struct Blend<'a> {
    pub(crate) scaling: &'a Scaling,
    /// `ScalingShift`.
    pub(crate) shift: u32,
    /// The range the samples are clamped to.
    pub(crate) min: i64,
    pub(crate) max: i64,
}

/// Adds the `noise` to the samples of `row`, scaled by the entries of
/// `ScalingLut` at `index`.
fn add_noise<P: Pixel>(
    row: &mut [P],
    index: &[u16],
    noise: &[i16],
    by: Blend<'_>,
    bit_depth: BitDepth,
) {
    #[cfg(all(target_arch = "x86_64", not(feature = "scalar")))]
    if let (8..=15, Some(avx2)) = (by.shift, Avx2::detect()) {
        return avx2.add_noise(row, index, noise, by);
    }
    for ((sample, &index), &noise) in row.iter_mut().zip(index).zip(noise) {
        let scale = by.scaling.get(usize::from(index)).copied().unwrap_or(0);
        let noise = round2(i64::from(scale) * i64::from(noise), by.shift);
        let v = (sample.get() + noise).clamp(by.min, by.max);
        *sample = P::clip(v, bit_depth);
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
    /// `ScalingLut`, as [`Scaling`].
    luts: [Box<Scaling>; 3],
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
            let (w, rows) = if plane >= self.num_planes {
                (0, 0)
            } else if psx == 1 {
                (16 * self.blocks + 1, 34 >> psy)
            } else {
                (32 * self.blocks + 2, 34 >> psy)
            };
            Stripe {
                w,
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
                let (n, first) = (34 >> psx, (x * 2) >> psx);
                let overlapping = if g.overlap_flag && x > 0 {
                    overlap_weights(psx)
                } else {
                    &[]
                };
                for i in 0..34 >> psy {
                    let new = grain.row(plane_offset_y + i, plane_offset_x, n);
                    let at = i * stripe.w + first;
                    let old = stripe.data.get_mut(at..at + n).unwrap_or_default();
                    let edge = overlapping.len().min(old.len()).min(new.len());
                    let (old_edge, old) = old.split_at_mut(edge);
                    let (new_edge, new) = new.split_at(edge);
                    let edges = old_edge.iter_mut().zip(new_edge).zip(overlapping);
                    for ((old, &new), &weights) in edges {
                        *old = overlap(*old, new, weights, self.range);
                    }
                    if old.len() == new.len() {
                        old.copy_from_slice(new);
                    }
                }
            }
        }
        stripes
    }

    /// `noiseImage[ plane ][ y ]` for the row `i` of the stripe `stripe`,
    /// blended in `blended` with the stripe above it, `previous`, where the
    /// two overlap.
    fn noise<'a>(
        &self,
        plane: usize,
        stripe: &'a [Stripe; 3],
        previous: Option<&[Stripe; 3]>,
        i: usize,
        blended: &'a mut Vec<i16>,
    ) -> &'a [i16] {
        let new = stripe.get(plane).map_or(&[][..], |s| s.row(i));
        let (_, psy) = self.sub(plane);
        let previous = previous.filter(|_| self.grain.overlap_flag);
        let (Some(previous), Some(&weights)) = (previous, overlap_weights(psy).get(i)) else {
            return new;
        };
        let old = previous
            .get(plane)
            .map_or(&[][..], |p| p.row(i + (32 >> psy)));
        blended.clear();
        blended.extend(
            old.iter()
                .zip(new)
                .map(|(&old, &new)| overlap(old, new, weights, self.range)),
        );
        blended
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
        let blend = |plane: usize, max: i64| {
            Some(Blend {
                scaling: self.luts.get(plane)?,
                shift: u32::from(g.grain_scaling_minus_8) + 8,
                min,
                max,
            })
        };
        let (luma, chroma) = planes.split_first_mut()?;
        let mut blended = Vec::new();
        let mut index = Vec::new();
        if self.num_planes > 1 {
            let (sx, sy) = self.sub(1);
            let (cw, ch) = ((w + sx) >> sx, (h + sy) >> sy);
            let first = luma_num << (5 - sy);
            let csfl = g.chroma_scaling_from_luma;
            let params = [
                (g.num_cb_points, g.cb_mult, g.cb_luma_mult, g.cb_offset),
                (g.num_cr_points, g.cr_mult, g.cr_luma_mult, g.cr_offset),
            ];
            let mut averages = Vec::new();
            for y in first..(first + (32 >> sy)).min(ch) {
                averages.clear();
                let row = luma.row_mut(0, y << sy, w);
                if sx == 1 {
                    let pairs = row.chunks_exact(2);
                    let alone = pairs.remainder().iter().map(|p| p.get() as u16);
                    averages.extend(pairs.map(|pair| match pair {
                        [first, second] => round2(first.get() + second.get(), 1) as u16,
                        _ => 0,
                    }));
                    averages.extend(alone);
                } else {
                    averages.extend(row.iter().map(|p| p.get() as u16));
                }
                for (k, (view, &(points, mult, luma_mult, offset))) in
                    chroma.iter_mut().zip(&params).enumerate()
                {
                    if points == 0 && !csfl {
                        continue;
                    }
                    let row = view.row_mut(0, y, cw);
                    index.clone_from(&averages);
                    if !csfl {
                        let by = Merge {
                            luma_mult: i16::from(luma_mult) - 128,
                            mult: i16::from(mult) - 128,
                            offset: (i32::from(offset) - 256) << (bits - 8),
                        };
                        merge(&mut index, row, by, self.bit_depth);
                    }
                    let noise = self.noise(k + 1, stripe, previous, y - first, &mut blended);
                    let by = blend(k + 1, max_chroma)?;
                    add_noise(row, &index, noise, by, self.bit_depth);
                }
            }
        }
        if g.num_y_points > 0 {
            let first = luma_num << 5;
            for y in first..(first + 32).min(h) {
                let row = luma.row_mut(0, y, w);
                index.clear();
                index.extend(row.iter().map(|p| p.get() as u16));
                let noise = self.noise(0, stripe, previous, y - first, &mut blended);
                add_noise(row, &index, noise, blend(0, max_luma)?, self.bit_depth);
            }
        }
        Some(())
    }
}

/// The most bytes [`film_grain`] allocates while it runs on `frame`: the
/// grain arrays, the scaling tables, two noise stripes and three rows.
pub fn film_grain_bytes(frame: GrainFrame) -> usize {
    let planes = if frame.mono_chrome { 1 } else { 3 };
    let samples = 2 * LUMA_W * LUMA_H * 3;
    let tables = 3 * size_of::<Scaling>();
    let row = 2 * frame.w.next_multiple_of(32).saturating_add(2);
    samples + tables + row.saturating_mul(2 * 34 * planes + 3 * 2)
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
    let center = 128i16 << (bit_depth.bits() - 8);
    let range = Range {
        min: -center,
        max: center - 1,
    };
    let synthesis = Synthesis {
        grain,
        frame,
        bit_depth,
        range,
        num_planes,
        grains: generate(grain, &frame, bit_depth, range),
        luts: luts.map(|lut| scaling(&lut, bit_depth)),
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
