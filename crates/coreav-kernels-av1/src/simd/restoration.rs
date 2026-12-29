//! The loop restoration filters (section 7.17): the Wiener filter, and the
//! self guided filter with its box filters.

use core::arch::x86_64::*;

use super::{Avx2, clip, load, load_half, store, store_row};
use crate::restoration::{Block, Source, wiener_coefficients};
use crate::sealed::Samples;
use crate::tables::{
    FILTER_BITS, SGRPROJ_MTABLE_BITS, SGRPROJ_PRJ_BITS, SGRPROJ_RECIP_BITS, SGRPROJ_RST_BITS,
    SGRPROJ_SGR_BITS,
};
use crate::{BitDepth, Pixel, PlaneMut};

/// The samples both filters read beyond the block on each side.
const BORDER: usize = 3;
/// The 16-bit and the 32-bit elements of a vector.
const WORDS: usize = 16;
const LONGS: usize = 8;

impl Avx2 {
    /// [`crate::wiener_filter`] of a block the caller checked, or `None`,
    /// with nothing written, for a coefficient of more than 7 bits, which no
    /// stream has.
    pub(crate) fn wiener_filter<P: Pixel>(
        self,
        src: &Source<'_, P>,
        dst: &mut PlaneMut<'_, P>,
        b: Block,
        coeffs: [[i32; 3]; 2],
        bit_depth: BitDepth,
    ) -> Option<()> {
        if coeffs.iter().flatten().any(|c| !(-64..64).contains(c)) {
            return None;
        }
        let window = Window::new(src, b)?;
        let [vertical, horizontal] = coeffs.map(|c| wiener_coefficients(c).map(|f| f as i16));
        // SAFETY: `self` proves that the CPU has AVX2.
        unsafe { wiener(&window, dst, b, vertical, horizontal, bit_depth) }
        Some(())
    }

    /// [`crate::self_guided_filter`] of a block the caller checked, or
    /// `None`, with nothing written, for parameters or a block no stream has.
    pub(crate) fn self_guided_filter<P: Pixel>(
        self,
        src: &Source<'_, P>,
        dst: &mut PlaneMut<'_, P>,
        b: Block,
        params: [i32; 4],
        xqd: [i32; 2],
        bit_depth: BitDepth,
    ) -> Option<()> {
        let [r0, eps0, r1, eps1] = params;
        let passes = [(r0, eps0), (r1, eps1)];
        if passes
            .iter()
            .any(|&(r, eps)| !(0..=2).contains(&r) || (r > 0 && !(1..=255).contains(&eps)))
            || xqd.iter().any(|w| !(-128..=128).contains(w))
        {
            return None;
        }
        // The filter also takes the block's samples as CDEF left them, which
        // are the window's when the block is inside its stripe and the plane.
        let (top, bottom) = (b.y as isize, (b.y + b.h) as isize);
        if b.x + b.w > src.plane_end_x + 1
            || b.y + b.h > src.plane_end_y + 1
            || top < src.stripe_start_y
            || bottom > src.stripe_end_y + 1
        {
            return None;
        }
        let window = Window::new(src, b)?;
        // SAFETY: `self` proves that the CPU has AVX2.
        unsafe { self_guided(&window, dst, b, passes, xqd, bit_depth) }
        Some(())
    }
}

/// The samples of the get source sample process (section 7.17.6) for a
/// block and [`BORDER`] samples around it, in rows `stride` apart that have
/// room for a vector to load past the last.
struct Window {
    data: Vec<u16>,
    stride: usize,
}

impl Window {
    fn new<P: Pixel>(src: &Source<'_, P>, b: Block) -> Option<Self> {
        let cols = b.w + 2 * BORDER;
        let stride = b.w.next_multiple_of(WORDS) + WORDS;
        let mut data = vec![0; stride * (b.h + 2 * BORDER)];
        let last_x = src.plane_end_x;
        // The columns left of the plane, and the first one inside.
        let left = BORDER.saturating_sub(b.x);
        let from = (b.x + left - BORDER).min(last_x);
        for (r, to) in data.chunks_exact_mut(stride).enumerate() {
            let y = (b.y + r) as isize - BORDER as isize;
            let y = y.min(src.plane_end_y as isize).max(0);
            let (plane, y) = if y < src.stripe_start_y {
                (&src.curr, y.max(src.stripe_start_y - 2))
            } else if y > src.stripe_end_y {
                (&src.curr, y.min(src.stripe_end_y + 2))
            } else {
                (&src.cdef, y)
            };
            let at = usize::try_from(y).ok()?.checked_mul(plane.stride)?;
            let row = plane.data.get(at..)?.get(..=last_x)?;
            let (before, to) = to.get_mut(..cols)?.split_at_mut_checked(left)?;
            let inside = row.get(from..)?;
            let inside = inside.get(..to.len().min(inside.len()))?;
            let (within, after) = to.split_at_mut_checked(inside.len())?;
            before.fill(row.first()?.get() as u16);
            match P::samples(inside) {
                Samples::Eight(inside) => {
                    for (to, &from) in within.iter_mut().zip(inside) {
                        *to = u16::from(from);
                    }
                }
                Samples::High(inside) => within.copy_from_slice(inside),
            }
            after.fill(row.last()?.get() as u16);
        }
        Some(Window { data, stride })
    }

    /// Where the row `y` rows below the first of the window starts.
    fn row(&self, y: usize) -> usize {
        y * self.stride
    }
}

#[inline]
#[target_feature(enable = "avx2")]
fn count(shift: u32) -> __m128i {
    _mm_cvtsi32_si128(shift as i32)
}

/// `Round2( v, shift )` of signed 32-bit elements, with `round` half of the
/// divisor.
#[inline]
#[target_feature(enable = "avx2")]
fn round(v: __m256i, round: __m256i, shift: __m128i) -> __m256i {
    _mm256_sra_epi32(_mm256_add_epi32(v, round), shift)
}

/// A vector of pairs of the 16-bit values `a` and `b`.
#[inline]
#[target_feature(enable = "avx2")]
fn pair(a: i16, b: i16) -> __m256i {
    _mm256_set1_epi32(i32::from(a) & 0xffff | i32::from(b) << 16)
}

/// The sums of the products of 7 vectors of 16-bit values with `taps`,
/// rounded by `shift` and saturated to 16 bits.
#[inline]
#[target_feature(enable = "avx2")]
fn seven_taps(v: [__m256i; 7], taps: [__m256i; 4], half: __m256i, shift: __m128i) -> __m256i {
    let [a, b, c, d, e, f, g] = v;
    let zero = _mm256_setzero_si256();
    let (mut low, mut high) = (half, half);
    for ((a, b), tap) in [(a, b), (c, d), (e, f), (g, zero)].into_iter().zip(taps) {
        low = _mm256_add_epi32(low, _mm256_madd_epi16(_mm256_unpacklo_epi16(a, b), tap));
        high = _mm256_add_epi32(high, _mm256_madd_epi16(_mm256_unpackhi_epi16(a, b), tap));
    }
    _mm256_packs_epi32(_mm256_sra_epi32(low, shift), _mm256_sra_epi32(high, shift))
}

#[inline]
#[target_feature(enable = "avx2")]
fn tap_pairs([a, b, c, d, e, f, g]: [i16; 7]) -> [__m256i; 4] {
    [pair(a, b), pair(c, d), pair(e, f), pair(g, 0)]
}

#[target_feature(enable = "avx2")]
fn wiener<P: Pixel>(
    window: &Window,
    dst: &mut PlaneMut<'_, P>,
    b: Block,
    vertical: [i16; 7],
    horizontal: [i16; 7],
    bit_depth: BitDepth,
) {
    let bits = bit_depth.bits();
    let (round0, round1) = if bits == 12 { (5, 9) } else { (3, 11) };
    let filter_bits = FILTER_BITS as u32;
    let offset = 1i32 << (bits + filter_bits - round0 - 1);
    let limit = (1i32 << (bits + 1 + filter_bits - round0)) - 1;
    let lowest = _mm256_set1_epi16(-offset as i16);
    let highest = _mm256_set1_epi16((limit - offset) as i16);

    let stride = b.w.next_multiple_of(WORDS);
    let mut intermediate = vec![0i16; stride * (b.h + 2 * BORDER)];
    let taps = tap_pairs(horizontal);
    let (half, shift) = (_mm256_set1_epi32(1 << (round0 - 1)), count(round0));
    for y in 0..b.h + 2 * BORDER {
        let from = window.row(y);
        for x in (0..b.w).step_by(WORDS) {
            let at = |k: usize| load(&window.data, from + x + k);
            let v = [at(0), at(1), at(2), at(3), at(4), at(5), at(6)];
            let v = seven_taps(v, taps, half, shift);
            let v = _mm256_min_epi16(_mm256_max_epi16(v, lowest), highest);
            store(&mut intermediate, y * stride + x, v);
        }
    }

    let taps = tap_pairs(vertical);
    let (half, shift) = (_mm256_set1_epi32(1 << (round1 - 1)), count(round1));
    let max = _mm256_set1_epi16(bit_depth.max() as i16);
    for y in 0..b.h {
        let row = dst.row_mut(b.x, b.to_y + y, b.w);
        for (to, x) in row.chunks_mut(WORDS).zip((0..).step_by(WORDS)) {
            let at = |k: usize| load(&intermediate, (y + k) * stride + x);
            let v = [at(0), at(1), at(2), at(3), at(4), at(5), at(6)];
            store_row(to, clip(seven_taps(v, taps, half, shift), max));
        }
    }
}

/// Rows of 32-bit values `stride` apart, with room for a vector to load
/// past the last value of each.
struct Longs {
    data: Vec<i32>,
    stride: usize,
}

impl Longs {
    fn new(w: usize, h: usize) -> Self {
        let stride = w.next_multiple_of(LONGS) + LONGS;
        Longs {
            data: vec![0; stride * h],
            stride,
        }
    }

    #[inline]
    #[target_feature(enable = "avx2")]
    fn load(&self, x: usize, y: usize) -> __m256i {
        load(&self.data, y * self.stride + x)
    }

    #[inline]
    #[target_feature(enable = "avx2")]
    fn store(&mut self, x: usize, y: usize, v: __m256i) {
        store(&mut self.data, y * self.stride + x, v);
    }
}

#[target_feature(enable = "avx2")]
fn self_guided<P: Pixel>(
    window: &Window,
    dst: &mut PlaneMut<'_, P>,
    b: Block,
    [first, second]: [(i32, i32); 2],
    [w0, w1]: [i32; 2],
    bit_depth: BitDepth,
) {
    let flt0 = box_filter::<0>(window, b, first, bit_depth);
    let flt1 = box_filter::<1>(window, b, second, bit_depth);
    let w2 = (1 << SGRPROJ_PRJ_BITS) - w0 - w1;
    let [w0, w1, w2] = [w0, w1, w2].map(|w| _mm256_set1_epi32(w));
    let bits = (SGRPROJ_RST_BITS + SGRPROJ_PRJ_BITS) as u32;
    let (half, shift) = (_mm256_set1_epi32(1 << (bits - 1)), count(bits));
    let up = count(SGRPROJ_RST_BITS as u32);
    let max = _mm256_set1_epi16(bit_depth.max() as i16);
    for y in 0..b.h {
        let from = window.row(y + BORDER) + BORDER;
        let row = dst.row_mut(b.x, b.to_y + y, b.w);
        for (to, x) in row.chunks_mut(WORDS).zip((0..).step_by(WORDS)) {
            let filtered = |x: usize| {
                let u = _mm256_cvtepu16_epi32(load_half(&window.data, from + x));
                let u = _mm256_sll_epi32(u, up);
                let f0 = flt0.as_ref().map_or(u, |f| f.load(x, y));
                let f1 = flt1.as_ref().map_or(u, |f| f.load(x, y));
                let v = _mm256_add_epi32(
                    _mm256_mullo_epi32(w1, u),
                    _mm256_add_epi32(_mm256_mullo_epi32(w0, f0), _mm256_mullo_epi32(w2, f1)),
                );
                round(v, half, shift)
            };
            let v = _mm256_packs_epi32(filtered(x), filtered(x + LONGS));
            store_row(to, clip(_mm256_permute4x64_epi64::<0b11_01_10_00>(v), max));
        }
    }
}

/// The sum of `N` vectors from `x` on, each one value after the last.
#[inline]
#[target_feature(enable = "avx2")]
fn across<const N: usize>(row: &[i32], x: usize) -> __m256i {
    let mut sum = load(row, x);
    for k in 1..N {
        sum = _mm256_add_epi32(sum, load(row, x + k));
    }
    sum
}

/// The box filter process (section 7.17.3): `F`, or `None` when the radius
/// is 0.
#[target_feature(enable = "avx2")]
fn box_filter<const PASS: usize>(
    window: &Window,
    b: Block,
    (r, eps): (i32, i32),
    bit_depth: BitDepth,
) -> Option<Longs> {
    let (a2, b2) = match r {
        0 => return None,
        1 => box_sums::<PASS, 3>(window, b, eps, bit_depth),
        _ => box_sums::<PASS, 5>(window, b, eps, bit_depth),
    };
    let mut f = Longs::new(b.w, b.h);
    for y in 0..b.h {
        let odd = PASS == 0 && y & 1 == 1;
        let bits = (SGRPROJ_SGR_BITS - SGRPROJ_RST_BITS) as u32 + if odd { 4 } else { 5 };
        let (half, shift) = (_mm256_set1_epi32(1 << (bits - 1)), count(bits));
        let from = window.row(y + BORDER) + BORDER;
        for x in (0..b.w).step_by(LONGS) {
            let weighted = |t: &Longs| {
                // The values beside, and the one at, the middle column.
                let row = |y: usize| {
                    let sides = _mm256_add_epi32(t.load(x, y), t.load(x + 2, y));
                    (sides, t.load(x + 1, y))
                };
                // 5 * sides + 6 * middle, or 4 * all - corners.
                let five = |(sides, middle): (__m256i, __m256i)| {
                    let all = _mm256_add_epi32(sides, middle);
                    let four = _mm256_slli_epi32::<2>(all);
                    _mm256_add_epi32(_mm256_add_epi32(four, all), middle)
                };
                if odd {
                    five(row(y + 1))
                } else {
                    let ((s0, m0), (s2, m2)) = (row(y), row(y + 2));
                    let (sides, middles) = (_mm256_add_epi32(s0, s2), _mm256_add_epi32(m0, m2));
                    if PASS == 0 {
                        five((sides, middles))
                    } else {
                        let (s1, m1) = row(y + 1);
                        let cross = _mm256_add_epi32(middles, _mm256_add_epi32(s1, m1));
                        let all = _mm256_slli_epi32::<2>(_mm256_add_epi32(cross, sides));
                        _mm256_sub_epi32(all, sides)
                    }
                }
            };
            let sample = _mm256_cvtepu16_epi32(load_half(&window.data, from + x));
            let v = _mm256_add_epi32(_mm256_mullo_epi32(weighted(&a2), sample), weighted(&b2));
            f.store(x, y, round(v, half, shift));
        }
    }
    Some(f)
}

/// The arrays `A` and `B` of the box filter process as its second loop reads
/// them, with `N` the side of a box. In pass 0 only the even rows are read,
/// so only those are made.
#[inline]
#[target_feature(enable = "avx2")]
fn box_sums<const PASS: usize, const N: usize>(
    window: &Window,
    b: Block,
    eps: i32,
    bit_depth: BitDepth,
) -> (Longs, Longs) {
    let (w, h) = (b.w + 2, b.h + 2);
    let (mut a2, mut b2) = (Longs::new(w, h), Longs::new(w, h));
    let depth = bit_depth.bits() - 8;
    let n = (N * N) as i32;
    let n2e = n * n * eps;
    let s = ((1 << SGRPROJ_MTABLE_BITS) + n2e / 2) / n2e;
    // From here on z is at least 255, and all such values give the same.
    let enough = (255 << SGRPROJ_MTABLE_BITS) / s + 1;
    let one_over_n = ((1 << SGRPROJ_RECIP_BITS) + n / 2) / n;
    let [n, s, enough, one_over_n] = [n, s, enough, one_over_n].map(|v| _mm256_set1_epi32(v));
    let one = _mm256_set1_epi32(1);
    let (largest_z, a_one) = (
        _mm256_set1_epi32(255),
        _mm256_set1_epi32(1 << SGRPROJ_SGR_BITS),
    );
    let half = |bits: u32| _mm256_set1_epi32((1 << bits) >> 1);
    let (depth_half, square_half) = (half(depth), half(2 * depth));
    let (depth, square_depth) = (count(depth), count(2 * depth));
    let (table_half, table_bits) = (
        half(SGRPROJ_MTABLE_BITS as u32),
        count(SGRPROJ_MTABLE_BITS as u32),
    );
    let (recip_half, recip_bits) = (
        half(SGRPROJ_RECIP_BITS as u32),
        count(SGRPROJ_RECIP_BITS as u32),
    );

    let cols = b.w + 2 * BORDER;
    let mut sums = vec![0i32; cols.next_multiple_of(LONGS) + LONGS];
    let mut squares = sums.clone();
    // The first column and row of the box around the first of `A`.
    let first = BORDER - 1 - N / 2;
    for y in (0..h).step_by(if PASS == 0 { 2 } else { 1 }) {
        for x in (0..cols).step_by(LONGS) {
            let (mut sum, mut square) = (_mm256_setzero_si256(), _mm256_setzero_si256());
            for k in (0..N).step_by(2) {
                let row = window.row(y + first + k) + x;
                let one_row = load_half(&window.data, row);
                let next = if k + 1 < N {
                    load_half(&window.data, row + window.stride)
                } else {
                    _mm_setzero_si128()
                };
                let pairs = _mm256_set_m128i(
                    _mm_unpackhi_epi16(one_row, next),
                    _mm_unpacklo_epi16(one_row, next),
                );
                let ones = _mm256_set1_epi16(1);
                sum = _mm256_add_epi32(sum, _mm256_madd_epi16(pairs, ones));
                square = _mm256_add_epi32(square, _mm256_madd_epi16(pairs, pairs));
            }
            store(&mut sums, x, sum);
            store(&mut squares, x, square);
        }
        for x in (0..w).step_by(LONGS) {
            let sum = across::<N>(&sums, x + first);
            let a = round(across::<N>(&squares, x + first), square_half, square_depth);
            let d = round(sum, depth_half, depth);
            let p = _mm256_sub_epi32(_mm256_mullo_epi32(a, n), _mm256_mullo_epi32(d, d));
            let p = _mm256_min_epi32(_mm256_max_epi32(p, _mm256_setzero_si256()), enough);
            let z = round(_mm256_mullo_epi32(p, s), table_half, table_bits);
            let z = _mm256_min_epi32(z, largest_z);
            // ( ( z << 8 ) + z / 2 ) / ( z + 1 ), whose fraction is 0 or at
            // least 1 / 256 away from a whole number, so a division of
            // floats rounds down to the same; then 1 for 0, and 256, one
            // more than that gives, for 255.
            let dividend = _mm256_add_epi32(
                _mm256_slli_epi32::<{ SGRPROJ_SGR_BITS as i32 }>(z),
                _mm256_srli_epi32::<1>(z),
            );
            let quotient = _mm256_div_ps(
                _mm256_cvtepi32_ps(dividend),
                _mm256_cvtepi32_ps(_mm256_add_epi32(z, one)),
            );
            let a = _mm256_max_epi32(_mm256_cvttps_epi32(quotient), one);
            let a = _mm256_sub_epi32(a, _mm256_cmpeq_epi32(z, largest_z));
            a2.store(x, y, a);
            // Less than 2^32 at every depth, so this has no sign.
            let v = _mm256_mullo_epi32(_mm256_sub_epi32(a_one, a), sum);
            let v = _mm256_add_epi32(_mm256_mullo_epi32(v, one_over_n), recip_half);
            b2.store(x, y, _mm256_srl_epi32(v, recip_bits));
        }
    }
    (a2, b2)
}
