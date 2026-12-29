//! The loop restoration filters (section 7.17): the Wiener filter
//! process, the self guided filter process with its box filters, and the
//! get source sample process they read through.

#[cfg(all(target_arch = "x86_64", not(feature = "scalar")))]
use crate::simd::Avx2;
use crate::tables::{
    FILTER_BITS, SGRPROJ_MTABLE_BITS, SGRPROJ_PRJ_BITS, SGRPROJ_RECIP_BITS, SGRPROJ_RST_BITS,
    SGRPROJ_SGR_BITS,
};
use crate::{BitDepth, Pixel, Plane, PlaneMut, clip1, round2};

/// What the loop restoration of one stripe of one plane reads: the get
/// source sample process (section 7.17.6).
#[derive(Clone, Copy, Debug)]
pub struct Source<'a, P> {
    /// `UpscaledCurrFrame[ plane ]`: the deblocked samples.
    pub curr: Plane<'a, P>,
    /// `UpscaledCdefFrame[ plane ]`: the samples CDEF filtered.
    pub cdef: Plane<'a, P>,
    /// `PlaneEndX`.
    pub plane_end_x: usize,
    /// `PlaneEndY`.
    pub plane_end_y: usize,
    /// `StripeStartY`, which is negative for the first stripe.
    pub stripe_start_y: isize,
    /// `StripeEndY`.
    pub stripe_end_y: isize,
}

impl<P: Pixel> Source<'_, P> {
    /// Whether every sample the get source sample process can return lies
    /// inside both planes.
    fn holds(&self) -> bool {
        let (w, h) = (self.plane_end_x + 1, self.plane_end_y + 1);
        self.curr.holds(0, 0, w, h)
            && self.cdef.holds(0, 0, w, h)
            && self.stripe_start_y <= self.plane_end_y as isize + 2
            && self.stripe_end_y >= -2
    }

    /// `get_source_sample( plane, x, y )`.
    fn get(&self, x: isize, y: isize) -> i64 {
        let x = x.clamp(0, self.plane_end_x as isize) as usize;
        let y = y.min(self.plane_end_y as isize).max(0);
        if y < self.stripe_start_y {
            self.curr.at(x, y.max(self.stripe_start_y - 2) as usize)
        } else if y > self.stripe_end_y {
            self.curr.at(x, y.min(self.stripe_end_y + 2) as usize)
        } else {
            self.cdef.at(x, y as usize)
        }
    }
}

/// A block of a restoration unit: its position and size in the plane, all
/// of it inside one stripe and one unit.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Block {
    /// `x`.
    pub x: usize,
    /// `y`.
    pub y: usize,
    /// `w`, at most 256.
    pub w: usize,
    /// `h`, at most 64.
    pub h: usize,
    /// The row of the plane written that is row `y` of the planes read.
    pub to_y: usize,
}

const MAX_W: usize = 256;
const MAX_H: usize = 64;

fn checks<P: Pixel>(src: &Source<'_, P>, dst: &PlaneMut<'_, P>, b: Block) -> bool {
    b.w <= MAX_W
        && b.h <= MAX_H
        && src.holds()
        && dst.holds(b.x, b.to_y, b.w, b.h)
        && src.cdef.holds(b.x, b.y, b.w, b.h)
}

/// The Wiener coefficient process (section 7.17.5).
pub(crate) fn wiener_coefficients(coeff: [i32; 3]) -> [i64; 7] {
    let mut filter = [0i64; 7];
    filter[3] = 128;
    for (i, &c) in coeff.iter().enumerate() {
        let c = i64::from(c);
        if let Some(f) = filter.get_mut(i) {
            *f = c;
        }
        if let Some(f) = filter.get_mut(6 - i) {
            *f = c;
        }
        filter[3] -= 2 * c;
    }
    filter
}

/// The Wiener filter process (section 7.17.4) for `b`, with
/// `LrWiener[ plane ][ unitRow ][ unitCol ]` as `coeffs` (vertical, then
/// horizontal), written to `dst` (`LrFrame[ plane ]`). Returns `None`,
/// writing nothing, when the block or the samples it reads are outside the
/// planes.
pub fn wiener_filter<P: Pixel>(
    src: &Source<'_, P>,
    dst: &mut PlaneMut<'_, P>,
    b: Block,
    coeffs: [[i32; 3]; 2],
    bit_depth: BitDepth,
) -> Option<()> {
    if !checks(src, dst, b) {
        return None;
    }
    if b.w == 0 || b.h == 0 {
        return Some(());
    }
    #[cfg(all(target_arch = "x86_64", not(feature = "scalar")))]
    if let Some(avx2) = Avx2::detect()
        && let Some(()) = avx2.wiener_filter(src, dst, b, coeffs, bit_depth)
    {
        return Some(());
    }
    let bits = bit_depth.bits();
    let inter_round0: u32 = if bits == 12 { 5 } else { 3 };
    let inter_round1: u32 = if bits == 12 { 9 } else { 11 };
    let filter_bits = FILTER_BITS as u32;
    let vfilter = wiener_coefficients(coeffs[0]);
    let hfilter = wiener_coefficients(coeffs[1]);
    let offset = 1i64 << (bits + filter_bits - inter_round0 - 1);
    let limit = (1i64 << (bits + 1 + filter_bits - inter_round0)) - 1;
    let mut intermediate = vec![0i64; (b.h + 6) * b.w];
    for (r, row) in intermediate.chunks_exact_mut(b.w).enumerate() {
        for (c, out) in row.iter_mut().enumerate() {
            let mut s = 0;
            for (t, &f) in hfilter.iter().enumerate() {
                s += f * src.get((b.x + c + t) as isize - 3, (b.y + r) as isize - 3);
            }
            *out = round2(s, inter_round0).clamp(-offset, limit - offset);
        }
    }
    for r in 0..b.h {
        for c in 0..b.w {
            let mut s = 0;
            for (t, &f) in vfilter.iter().enumerate() {
                s += f * intermediate.get((r + t) * b.w + c).copied().unwrap_or(0);
            }
            let v = clip1(round2(s, inter_round1), bit_depth);
            dst.put(b.x + c, b.to_y + r, P::clip(v, bit_depth));
        }
    }
    Some(())
}

/// The self guided filter process (section 7.17.2) for `b`, with
/// `Sgr_Params[ LrSgrSet[ plane ][ unitRow ][ unitCol ] ]` as `params` and
/// `LrSgrXqd[ plane ][ unitRow ][ unitCol ]` as `xqd`, written to `dst`
/// (`LrFrame[ plane ]`). Returns `None`, writing nothing, when the block or
/// the samples it reads are outside the planes.
pub fn self_guided_filter<P: Pixel>(
    src: &Source<'_, P>,
    dst: &mut PlaneMut<'_, P>,
    b: Block,
    params: [i32; 4],
    xqd: [i32; 2],
    bit_depth: BitDepth,
) -> Option<()> {
    if !checks(src, dst, b) {
        return None;
    }
    if b.w == 0 || b.h == 0 {
        return Some(());
    }
    #[cfg(all(target_arch = "x86_64", not(feature = "scalar")))]
    if let Some(avx2) = Avx2::detect()
        && let Some(()) = avx2.self_guided_filter(src, dst, b, params, xqd, bit_depth)
    {
        return Some(());
    }
    let flt0 = box_filter(src, b, params[0], params[1], 0, bit_depth);
    let flt1 = box_filter(src, b, params[2], params[3], 1, bit_depth);
    let w0 = i64::from(xqd[0]);
    let w1 = i64::from(xqd[1]);
    let w2 = (1 << SGRPROJ_PRJ_BITS) - w0 - w1;
    for i in 0..b.h {
        for j in 0..b.w {
            let u = src.cdef.at(b.x + j, b.y + i) << SGRPROJ_RST_BITS;
            let mut v = w1 * u;
            v += w0
                * flt0
                    .as_ref()
                    .map_or(u, |f| f.get(i * b.w + j).copied().unwrap_or(0));
            v += w2
                * flt1
                    .as_ref()
                    .map_or(u, |f| f.get(i * b.w + j).copied().unwrap_or(0));
            let s = round2(v, (SGRPROJ_RST_BITS + SGRPROJ_PRJ_BITS) as u32);
            dst.put(b.x + j, b.to_y + i, P::clip(clip1(s, bit_depth), bit_depth));
        }
    }
    Some(())
}

/// The box filter process (section 7.17.3) with radius `r` and `eps`:
/// `F`, row by row, or `None` when `r` is 0.
fn box_filter<P: Pixel>(
    src: &Source<'_, P>,
    b: Block,
    r: i32,
    eps: i32,
    pass: usize,
    bit_depth: BitDepth,
) -> Option<Vec<i64>> {
    if r == 0 {
        return None;
    }
    let r = r as isize;
    let shift = bit_depth.bits() - 8;
    let n = ((2 * r + 1) * (2 * r + 1)) as i64;
    let n2e = n * n * i64::from(eps);
    let s = ((1i64 << SGRPROJ_MTABLE_BITS) + n2e / 2) / n2e.max(1);
    let one_over_n = ((1i64 << SGRPROJ_RECIP_BITS) + n / 2) / n;
    let (aw, ah) = (b.w + 2, b.h + 2);
    let mut a_arr = vec![0i64; aw * ah];
    let mut b_arr = vec![0i64; aw * ah];
    for i in 0..ah {
        for j in 0..aw {
            let (mut a, mut sum) = (0i64, 0i64);
            for dy in -r..=r {
                for dx in -r..=r {
                    let c = src.get((b.x + j) as isize - 1 + dx, (b.y + i) as isize - 1 + dy);
                    a += c * c;
                    sum += c;
                }
            }
            let a = round2(a, 2 * shift);
            let d = round2(sum, shift);
            let p = (a * n - d * d).max(0);
            let z = round2(p * s, SGRPROJ_MTABLE_BITS as u32);
            let a2 = if z >= 255 {
                256
            } else if z == 0 {
                1
            } else {
                ((z << SGRPROJ_SGR_BITS) + z / 2) / (z + 1)
            };
            let b2 = ((1 << SGRPROJ_SGR_BITS) - a2) * sum * one_over_n;
            if let Some(v) = a_arr.get_mut(i * aw + j) {
                *v = a2;
            }
            if let Some(v) = b_arr.get_mut(i * aw + j) {
                *v = round2(b2, SGRPROJ_RECIP_BITS as u32);
            }
        }
    }
    let mut f = vec![0i64; b.w * b.h];
    for i in 0..b.h {
        let shift = if pass == 0 && i & 1 == 1 { 4 } else { 5 };
        for j in 0..b.w {
            let (mut a, mut sum) = (0i64, 0i64);
            for dy in 0..3usize {
                for dx in 0..3usize {
                    let weight = if pass == 0 {
                        if (i + dy) & 1 == 0 {
                            if dx == 1 { 6 } else { 5 }
                        } else {
                            0
                        }
                    } else if dx == 1 || dy == 1 {
                        4
                    } else {
                        3
                    };
                    let k = (i + dy) * aw + j + dx;
                    a += weight * a_arr.get(k).copied().unwrap_or(0);
                    sum += weight * b_arr.get(k).copied().unwrap_or(0);
                }
            }
            let v = a * src.cdef.at(b.x + j, b.y + i) + sum;
            if let Some(out) = f.get_mut(i * b.w + j) {
                *out = round2(v, (SGRPROJ_SGR_BITS + shift - SGRPROJ_RST_BITS) as u32);
            }
        }
    }
    Some(f)
}

#[cfg(test)]
mod tests;
