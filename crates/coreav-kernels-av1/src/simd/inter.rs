//! Block inter prediction (section 7.11.3.4) from a reference of the
//! frame's own size.

use core::arch::x86_64::*;

use super::{Avx2, Rows, copy, load, load_half, load_samples, store, store_half, store_quarter};
use crate::compound::{COMPOUND_BIAS, inter_rounds};
use crate::sealed::Samples;
use crate::tables::SUBPEL_FILTERS;
use crate::{BitDepth, InterBlock, Pixel, Plane};

/// The columns predicted at once.
const LANES: usize = 16;

/// The samples of a row that [`LANES`] columns read: from 3 before the first
/// to as many as a vector loads.
const REACH: usize = LANES + 8;

impl Avx2 {
    /// [`crate::block_inter_prediction`] of a `block` the caller checked,
    /// whose steps are both 1024.
    pub(crate) fn block_inter_prediction<P: Pixel>(
        self,
        reference: &Plane<'_, P>,
        block: &InterBlock,
        bit_depth: BitDepth,
        pred: &mut [i16],
    ) -> Option<()> {
        // SAFETY: `self` proves that the CPU has AVX2.
        unsafe { predict(reference, block, bit_depth, pred) }
    }
}

/// The reference samples a prediction reads: rows `stride` apart, the first
/// 3 rows above the block and starting 3 columns left of it, each with the
/// 7 columns more than the block's that the filter reads and as many as a
/// vector loads past them.
struct Window<'a, P> {
    data: &'a [P],
    stride: usize,
}

/// The filter of one direction at the block's fraction.
#[derive(Clone, Copy)]
struct Filter {
    taps: [i16; 8],
    /// The taps before the first pair used: the outer taps that are 0 are
    /// left out in pairs, one from each end.
    first: usize,
}

impl Filter {
    fn new(kernel: usize, position: i64) -> Option<Self> {
        let fraction = ((position >> 6) & 15) as usize;
        let taps = *SUBPEL_FILTERS.get(kernel)?.get(fraction)?;
        let ends = taps.iter().zip(taps.iter().rev());
        let first = ends.take(3).take_while(|&(&a, &b)| a == 0 && b == 0);
        Some(Filter {
            first: first.count(),
            taps,
        })
    }

    /// The pairs of taps used, or 0 for a whole sample position.
    fn pairs(&self) -> usize {
        if self.taps == [0, 0, 0, 128, 0, 0, 0, 0] {
            0
        } else {
            4 - self.first
        }
    }

    /// The pairs of taps used, those of a whole sample position included.
    fn pair(&self, k: usize) -> [i16; 2] {
        let used = self.taps.get(self.first + 2 * k..);
        used.and_then(|t| t.first_chunk())
            .copied()
            .unwrap_or_default()
    }
}

#[target_feature(enable = "avx2")]
fn predict<P: Pixel>(
    reference: &Plane<'_, P>,
    block: &InterBlock,
    bit_depth: BitDepth,
    pred: &mut [i16],
) -> Option<()> {
    let mut padded = Vec::new();
    let window = window(reference, block, &mut padded)?;
    let horizontal = Filter::new(block.filter[1].kernel(block.w), block.x)?;
    let vertical = Filter::new(block.filter[0].kernel(block.h), block.y)?;
    let rounds = inter_rounds(bit_depth, block.compound);
    let bias = if block.compound { COMPOUND_BIAS } else { 0 } as i32;
    let size = (block.w, block.h);
    macro_rules! run {
        ($($h:literal)*) => {
            match horizontal.pairs() {
                $($h => match vertical.pairs() {
                    0 => run::<P, $h, 0>(&window, &horizontal, &vertical, size, rounds, bias, pred),
                    1 => run::<P, $h, 1>(&window, &horizontal, &vertical, size, rounds, bias, pred),
                    2 => run::<P, $h, 2>(&window, &horizontal, &vertical, size, rounds, bias, pred),
                    3 => run::<P, $h, 3>(&window, &horizontal, &vertical, size, rounds, bias, pred),
                    _ => run::<P, $h, 4>(&window, &horizontal, &vertical, size, rounds, bias, pred),
                },)*
                _ => return None,
            }
        };
    }
    run!(0 1 2 3 4);
    Some(())
}

impl<P: Pixel> Window<'_, P> {
    /// What the [`LANES`] columns from `x` read of the rows from `first`.
    #[inline]
    fn columns(&self, x: usize, first: usize) -> Rows<'_, P, REACH> {
        Rows::new(self.data, first * self.stride + x, self.stride)
    }
}

/// The window of `block`: the reference itself when every sample the block
/// reads is inside the picture and every sample a vector loads is inside
/// the plane, or else a copy in `padded` with the picture's edges repeated.
fn window<'a, P: Pixel>(
    reference: &Plane<'a, P>,
    block: &InterBlock,
    padded: &'a mut Vec<P>,
) -> Option<Window<'a, P>> {
    let cols = block.w.next_multiple_of(LANES) + 8;
    let rows = block.h + 7;
    let (x, y) = ((block.x >> 10) - 3, (block.y >> 10) - 3);
    let (last_x, last_y) = (block.last_x as i64, block.last_y as i64);
    if x >= 0 && y >= 0 && x + block.w as i64 + 6 <= last_x && y + rows as i64 - 1 <= last_y {
        let stride = reference.stride;
        let data = reference.data.get(y as usize * stride + x as usize..)?;
        if (rows - 1) * stride + cols <= data.len() {
            return Some(Window { data, stride });
        }
    }
    padded.reserve_exact(rows * cols);
    let left = (-x).clamp(0, cols as i64) as usize;
    let from = x.clamp(0, last_x) as usize;
    for r in 0..rows {
        let row = (y + r as i64).clamp(0, last_y) as usize;
        let row = reference.data.get(row * reference.stride..)?;
        let row = row.get(..=block.last_x)?;
        let end = padded.len() + cols;
        padded.resize(padded.len() + left, *row.first()?);
        let inside = row.get(from..)?;
        padded.extend_from_slice(inside.get(..(cols - left).min(inside.len()))?);
        padded.resize(end, *row.last()?);
    }
    Some(Window {
        data: padded,
        stride: cols,
    })
}

/// The horizontal filter with its constants in registers.
#[derive(Clone, Copy)]
struct Horizontal<const PAIRS: usize> {
    /// For 8-bit samples, the bytes of a load each pair of taps weighs.
    shuffles: [__m256i; PAIRS],
    /// Each pair of taps: halved and in bytes for 8-bit samples, which every
    /// tap being even allows, or else in 16 bits.
    taps: [__m256i; PAIRS],
    round: __m256i,
    shift: __m128i,
}

impl<const PAIRS: usize> Horizontal<PAIRS> {
    #[inline]
    #[target_feature(enable = "avx2")]
    fn new<P: Pixel>(filter: &Filter, round0: u32) -> Self {
        let zero = _mm256_setzero_si256();
        let (mut shuffles, mut taps) = ([zero; PAIRS], [zero; PAIRS]);
        let windows = _mm256_broadcastsi128_si256(_mm_setr_epi8(
            0, 1, 1, 2, 2, 3, 3, 4, 4, 5, 5, 6, 6, 7, 7, 8,
        ));
        let eight = matches!(P::samples(&[]), Samples::Eight(_));
        for (k, (shuffle, taps)) in shuffles.iter_mut().zip(&mut taps).enumerate() {
            let offset = _mm256_set1_epi8((filter.first + 2 * k) as i8);
            *shuffle = _mm256_add_epi8(windows, offset);
            *taps = if eight {
                let [a, b] = filter.pair(k);
                _mm256_set1_epi16(((a >> 1) & 0xff) | (b >> 1) << 8)
            } else {
                pair_of_words(filter.pair(k))
            };
        }
        let (round, shift) = match (PAIRS, eight) {
            (0, _) => (zero, 7 - round0),
            (_, true) => (_mm256_set1_epi16(1 << (round0 - 2)), round0 - 1),
            (_, false) => (_mm256_set1_epi32(1 << (round0 - 1)), round0),
        };
        Horizontal {
            shuffles,
            taps,
            round,
            shift: _mm_cvtsi32_si128(shift as i32),
        }
    }

    /// The first tap used.
    const FIRST: usize = 4 - PAIRS;

    /// 16 columns of `intermediate[ r ]` from what they read.
    #[inline]
    #[target_feature(enable = "avx2")]
    fn row<P: Pixel>(&self, reach: &[P; REACH]) -> __m256i {
        if PAIRS == 0 {
            return _mm256_sll_epi16(load_samples(reach, 3), self.shift);
        }
        match P::samples(reach) {
            Samples::Eight(data) => {
                let samples = _mm256_set_m128i(load_half(data, 8), load_half(data, 0));
                let mut sum = self.round;
                for (&shuffle, &taps) in self.shuffles.iter().zip(&self.taps) {
                    let pairs = _mm256_shuffle_epi8(samples, shuffle);
                    sum = _mm256_add_epi16(sum, _mm256_maddubs_epi16(pairs, taps));
                }
                // The columns are 0 to 7 in the low half and 8 to 15 in the
                // high half already.
                _mm256_sra_epi16(sum, self.shift)
            }
            Samples::High(data) => {
                let (mut low, mut high) = (self.round, self.round);
                for (k, &taps) in self.taps.iter().enumerate() {
                    let a = load(data, Self::FIRST + 2 * k);
                    let b = load(data, Self::FIRST + 2 * k + 1);
                    let (l, h) = (_mm256_unpacklo_epi16(a, b), _mm256_unpackhi_epi16(a, b));
                    low = _mm256_add_epi32(low, _mm256_madd_epi16(l, taps));
                    high = _mm256_add_epi32(high, _mm256_madd_epi16(h, taps));
                }
                let (low, high) = (
                    _mm256_sra_epi32(low, self.shift),
                    _mm256_sra_epi32(high, self.shift),
                );
                _mm256_packs_epi32(low, high)
            }
        }
    }
}

#[inline]
#[target_feature(enable = "avx2")]
fn pair_of_words([a, b]: [i16; 2]) -> __m256i {
    _mm256_set1_epi32(i32::from(a as u16) | i32::from(b) << 16)
}

/// The 16-bit values of `a` each before the one of `b`, by halves of 128 bits.
#[inline]
#[target_feature(enable = "avx2")]
fn interleaved(a: __m256i, b: __m256i) -> [__m256i; 2] {
    [_mm256_unpacklo_epi16(a, b), _mm256_unpackhi_epi16(a, b)]
}

/// The prediction with `H` pairs of horizontal and `V` pairs of vertical
/// taps, each 0 for a whole sample position, whose filter only scales.
#[target_feature(enable = "avx2")]
fn run<P: Pixel, const H: usize, const V: usize>(
    window: &Window<'_, P>,
    horizontal: &Filter,
    vertical: &Filter,
    (w, h): (usize, usize),
    (round0, round1): (u32, u32),
    bias: i32,
    pred: &mut [i16],
) {
    let across = Horizontal::<H>::new::<P>(horizontal, round0);
    let mut down = [_mm256_setzero_si256(); V];
    for (k, taps) in down.iter_mut().enumerate() {
        *taps = pair_of_words(vertical.pair(k));
    }
    for x in (0..w).step_by(LANES) {
        let left = w - x;
        let to = pred.get_mut(x..w * h).unwrap_or_default().chunks_mut(w);
        if V == 0 {
            // The vertical filter is 128 times one row: only the rounding of
            // both filters is left, less the 7 bits of the 128.
            let shift = _mm_cvtsi32_si128(round1 as i32 - 7);
            let round = ((1i32 << round1) >> 8) - (bias << (round1 - 7));
            let round = _mm256_set1_epi16(round as i16);
            let rows = window.columns(x, 3);
            for (to, reach) in to.zip(rows) {
                let row = _mm256_add_epi16(across.row(reach), round);
                store_columns(to, left, _mm256_sra_epi16(row, shift));
            }
            continue;
        }
        let shift = _mm_cvtsi32_si128(round1 as i32);
        let round = _mm256_set1_epi32((1 << (round1 - 1)) - (bias << round1));
        // The rows of `intermediate`, each interleaved with the next: row `r`
        // of the prediction weighs those of `r`, `r + 2` and so on.
        let mut pairs = [[_mm256_setzero_si256(); 2]; 8];
        let mut reaches = window.columns(x, vertical.first);
        let mut above = _mm256_setzero_si256();
        if let Some(reach) = reaches.next() {
            above = across.row(reach);
        }
        for (reach, pair) in reaches.by_ref().take(2 * V - 2).zip(&mut pairs) {
            let row = across.row(reach);
            *pair = interleaved(above, row);
            above = row;
        }
        for (r, (to, reach)) in to.zip(reaches).enumerate() {
            let row = across.row(reach);
            if let Some(pair) = pairs.get_mut((r + 2 * V - 2) & 7) {
                *pair = interleaved(above, row);
            }
            above = row;
            let (mut low, mut high) = (round, round);
            for (k, &taps) in down.iter().enumerate() {
                let [l, h] = pairs.get((r + 2 * k) & 7).copied().unwrap_or([taps; 2]);
                low = _mm256_add_epi32(low, _mm256_madd_epi16(l, taps));
                high = _mm256_add_epi32(high, _mm256_madd_epi16(h, taps));
            }
            let (low, high) = (_mm256_sra_epi32(low, shift), _mm256_sra_epi32(high, shift));
            // Packing undoes the interleaving: both are within each half.
            store_columns(to, left, _mm256_packs_epi32(low, high));
        }
    }
}

/// Sets the `left`, or 16, first values of `to` to those of `columns`.
#[inline]
#[target_feature(enable = "avx2")]
fn store_columns(to: &mut [i16], left: usize, columns: __m256i) {
    match left {
        LANES.. => store(to, 0, columns),
        8 => store_half(to, 0, _mm256_castsi256_si128(columns)),
        4 => store_quarter(to, 0, _mm256_castsi256_si128(columns)),
        _ => {
            let mut row = [0; LANES];
            store(&mut row, 0, columns);
            copy(to.get_mut(..left).unwrap_or_default(), &row);
        }
    }
}
