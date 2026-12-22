use super::Avx2;
use crate::{Error, RectMut};
use core::arch::x86_64::*;

const RING: usize = 8;
const WIDTH: usize = 64;

impl Avx2 {
    pub(crate) fn interpolate_block(
        self,
        sources: &[&[u16]],
        x_filter: &[i32],
        y_filter: &[i32],
        first_shift: u8,
        internal_shift: u8,
        output: RectMut<'_, i32>,
    ) -> Result<(), Error> {
        let (width, height) = (output.width, output.height);
        if !matches!(x_filter.len(), 0 | 4 | 8)
            || !matches!(y_filter.len(), 0 | 4 | 8)
            || first_shift > 2
            || internal_shift > 6
            || width > WIDTH
        {
            return Err(Error::Buffer);
        }
        let source_width = width + x_filter.len().saturating_sub(1);
        let source_rows = height + y_filter.len().saturating_sub(1);
        if sources.len() != source_rows || sources.iter().any(|row| row.len() != source_width) {
            return Err(Error::Buffer);
        }
        let taps = Taps {
            x: pairs(x_filter),
            x_pairs: x_filter.len() / 2,
            y: pairs(y_filter),
            y_pairs: y_filter.len() / 2,
            first_shift,
            internal_shift,
        };
        unsafe { block(sources, taps, output) };
        Ok(())
    }
}

#[derive(Clone, Copy)]
struct Taps {
    x: [i32; 4],
    x_pairs: usize,
    y: [i32; 4],
    y_pairs: usize,
    first_shift: u8,
    internal_shift: u8,
}

fn pairs(filter: &[i32]) -> [i32; 4] {
    let mut packed = [0; 4];
    for (value, pair) in packed.iter_mut().zip(filter.chunks_exact(2)) {
        if let [low, high] = *pair {
            *value = ((low as u32 & 0xffff) | ((high as u32 & 0xffff) << 16)) as i32;
        }
    }
    packed
}

#[target_feature(enable = "avx2")]
unsafe fn block(sources: &[&[u16]], taps: Taps, output: RectMut<'_, i32>) {
    match (taps.x_pairs, taps.y_pairs) {
        (0, 0) => {
            for (y, row) in sources.iter().enumerate() {
                unsafe {
                    copy_row(
                        row,
                        output.data.as_mut_ptr().add(y * output.stride),
                        output.width,
                        taps.internal_shift,
                    )
                };
            }
        }
        (2, 0) => unsafe { horizontal::<2>(sources, taps, output) },
        (4, 0) => unsafe { horizontal::<4>(sources, taps, output) },
        (0, 2) => unsafe { vertical::<2>(sources, taps, output) },
        (0, 4) => unsafe { vertical::<4>(sources, taps, output) },
        (2, 2) => unsafe { two_axis::<2, 2>(sources, taps, output) },
        (2, 4) => unsafe { two_axis::<2, 4>(sources, taps, output) },
        (4, 2) => unsafe { two_axis::<4, 2>(sources, taps, output) },
        _ => unsafe { two_axis::<4, 4>(sources, taps, output) },
    }
}

#[target_feature(enable = "avx2")]
unsafe fn horizontal<const P: usize>(sources: &[&[u16]], taps: Taps, output: RectMut<'_, i32>) {
    let destination = output.data.as_mut_ptr();
    for (y, row) in sources.iter().enumerate() {
        let sums = Sums::<_, P>::horizontal(row, taps.x);
        unsafe {
            sums.store_i32(
                destination.add(y * output.stride),
                output.width,
                taps.first_shift,
            )
        };
    }
}

#[target_feature(enable = "avx2")]
unsafe fn vertical<const P: usize>(sources: &[&[u16]], taps: Taps, output: RectMut<'_, i32>) {
    let destination = output.data.as_mut_ptr();
    for (y, rows) in sources.windows(2 * P).enumerate() {
        let sums = Sums::<_, P>::vertical(rows, taps.y);
        unsafe {
            sums.store_i32(
                destination.add(y * output.stride),
                output.width,
                taps.first_shift,
            )
        };
    }
}

#[target_feature(enable = "avx2")]
unsafe fn two_axis<const X: usize, const Y: usize>(
    sources: &[&[u16]],
    taps: Taps,
    output: RectMut<'_, i32>,
) {
    let width = output.width;
    let destination = output.data.as_mut_ptr();
    let mut ring = [[0i16; WIDTH]; RING];
    for (index, row) in sources.iter().enumerate() {
        let Some(slot) = ring.get_mut(index % RING) else {
            return;
        };
        let sums = Sums::<_, X>::horizontal(row, taps.x);
        unsafe { sums.store_i16(slot, width, taps.first_shift) };
        let Some(y) = (index + 1).checked_sub(2 * Y) else {
            continue;
        };
        let mut rows: [&[i16]; RING] = [&[]; RING];
        for (j, row) in rows.iter_mut().enumerate().take(2 * Y) {
            *row = ring
                .get((y + j) % RING)
                .and_then(|row| row.get(..width))
                .unwrap_or(&[]);
        }
        let sums = Sums::<_, Y>::vertical(rows.get(..2 * Y).unwrap_or(&[]), taps.y);
        unsafe { sums.store_i32(destination.add(y * output.stride), width, 6) };
    }
}

#[target_feature(enable = "avx2")]
unsafe fn copy_row(row: &[u16], destination: *mut i32, width: usize, shift: u8) {
    let count = _mm_cvtsi32_si128(i32::from(shift));
    let mut x = 0;
    while x + 8 <= width {
        let samples = _mm256_cvtepu16_epi32(unsafe { _mm_loadu_si128(row.as_ptr().add(x).cast()) });
        unsafe { _mm256_storeu_si256(destination.add(x).cast(), _mm256_sll_epi32(samples, count)) };
        x += 8;
    }
    for (offset, &sample) in row.iter().enumerate().take(width).skip(x) {
        unsafe { destination.add(offset).write(i32::from(sample) << shift) };
    }
}

trait Sample: Copy {
    fn widen(self) -> i32;
}

impl Sample for u16 {
    fn widen(self) -> i32 {
        i32::from(self)
    }
}

impl Sample for i16 {
    fn widen(self) -> i32 {
        i32::from(self)
    }
}

enum Sums<'a, T, const P: usize> {
    Horizontal {
        row: &'a [T],
        weights: [i32; 4],
    },
    Vertical {
        rows: &'a [&'a [T]],
        weights: [i32; 4],
    },
}

impl<'a, T: Sample, const P: usize> Sums<'a, T, P> {
    fn horizontal(row: &'a [T], weights: [i32; 4]) -> Self {
        Self::Horizontal { row, weights }
    }

    fn vertical(rows: &'a [&'a [T]], weights: [i32; 4]) -> Self {
        Self::Vertical { rows, weights }
    }

    fn pairs(&self) -> usize {
        P
    }

    fn weight(&self, pair: usize) -> i32 {
        let (Self::Horizontal { weights, .. } | Self::Vertical { weights, .. }) = self;
        weights.get(pair).copied().unwrap_or(0)
    }

    fn sources(&self, pair: usize, x: usize) -> (*const i16, *const i16) {
        match self {
            Self::Horizontal { row, .. } => {
                let base = row.as_ptr().cast::<i16>();
                (
                    base.wrapping_add(x + 2 * pair),
                    base.wrapping_add(x + 2 * pair + 1),
                )
            }
            Self::Vertical { rows, .. } => {
                let row = |index: usize| {
                    rows.get(index).map_or(core::ptr::null(), |row| {
                        row.as_ptr().cast::<i16>().wrapping_add(x)
                    })
                };
                (row(2 * pair), row(2 * pair + 1))
            }
        }
    }

    fn scalar(&self, x: usize) -> i32 {
        let mut sum = 0;
        for pair in 0..self.pairs() {
            let weight = self.weight(pair);
            let (low, high) = (weight as i16 as i32, weight >> 16);
            let (first, second) = match self {
                Self::Horizontal { row, .. } => (
                    row.get(x + 2 * pair).map_or(0, |v| v.widen()),
                    row.get(x + 2 * pair + 1).map_or(0, |v| v.widen()),
                ),
                Self::Vertical { rows, .. } => (
                    rows.get(2 * pair)
                        .and_then(|r| r.get(x))
                        .map_or(0, |v| v.widen()),
                    rows.get(2 * pair + 1)
                        .and_then(|r| r.get(x))
                        .map_or(0, |v| v.widen()),
                ),
            };
            sum += low * first + high * second;
        }
        sum
    }

    #[inline]
    #[target_feature(enable = "avx2")]
    unsafe fn sixteen(&self, x: usize) -> (__m256i, __m256i) {
        let mut low = _mm256_setzero_si256();
        let mut high = _mm256_setzero_si256();
        for pair in 0..self.pairs() {
            let (first, second) = self.sources(pair, x);
            let a = unsafe { _mm256_loadu_si256(first.cast()) };
            let b = unsafe { _mm256_loadu_si256(second.cast()) };
            let weight = _mm256_set1_epi32(self.weight(pair));
            low = _mm256_add_epi32(low, _mm256_madd_epi16(_mm256_unpacklo_epi16(a, b), weight));
            high = _mm256_add_epi32(high, _mm256_madd_epi16(_mm256_unpackhi_epi16(a, b), weight));
        }
        (low, high)
    }

    #[inline]
    #[target_feature(enable = "avx2")]
    unsafe fn eight(&self, x: usize) -> (__m128i, __m128i) {
        let mut low = _mm_setzero_si128();
        let mut high = _mm_setzero_si128();
        for pair in 0..self.pairs() {
            let (first, second) = self.sources(pair, x);
            let a = unsafe { _mm_loadu_si128(first.cast()) };
            let b = unsafe { _mm_loadu_si128(second.cast()) };
            let weight = _mm_set1_epi32(self.weight(pair));
            low = _mm_add_epi32(low, _mm_madd_epi16(_mm_unpacklo_epi16(a, b), weight));
            high = _mm_add_epi32(high, _mm_madd_epi16(_mm_unpackhi_epi16(a, b), weight));
        }
        (low, high)
    }

    #[inline]
    #[target_feature(enable = "avx2")]
    unsafe fn four(&self, x: usize) -> __m128i {
        let mut sum = _mm_setzero_si128();
        for pair in 0..self.pairs() {
            let (first, second) = self.sources(pair, x);
            let a = unsafe { _mm_loadl_epi64(first.cast()) };
            let b = unsafe { _mm_loadl_epi64(second.cast()) };
            let weight = _mm_set1_epi32(self.weight(pair));
            sum = _mm_add_epi32(sum, _mm_madd_epi16(_mm_unpacklo_epi16(a, b), weight));
        }
        sum
    }

    #[target_feature(enable = "avx2")]
    unsafe fn store_i32(&self, destination: *mut i32, width: usize, shift: u8) {
        let count = _mm_cvtsi32_si128(i32::from(shift));
        let mut x = 0;
        while x + 16 <= width {
            let (low, high) = unsafe { self.sixteen(x) };
            let (low, high) = (_mm256_sra_epi32(low, count), _mm256_sra_epi32(high, count));
            unsafe {
                _mm256_storeu_si256(
                    destination.add(x).cast(),
                    _mm256_permute2x128_si256::<0x20>(low, high),
                );
                _mm256_storeu_si256(
                    destination.add(x + 8).cast(),
                    _mm256_permute2x128_si256::<0x31>(low, high),
                );
            }
            x += 16;
        }
        if x + 8 <= width {
            let (low, high) = unsafe { self.eight(x) };
            unsafe {
                _mm_storeu_si128(destination.add(x).cast(), _mm_sra_epi32(low, count));
                _mm_storeu_si128(destination.add(x + 4).cast(), _mm_sra_epi32(high, count));
            }
            x += 8;
        }
        if x + 4 <= width {
            let sum = unsafe { self.four(x) };
            unsafe { _mm_storeu_si128(destination.add(x).cast(), _mm_sra_epi32(sum, count)) };
            x += 4;
        }
        for x in x..width {
            unsafe { destination.add(x).write(self.scalar(x) >> shift) };
        }
    }

    #[target_feature(enable = "avx2")]
    unsafe fn store_i16(&self, destination: &mut [i16; WIDTH], width: usize, shift: u8) {
        let count = _mm_cvtsi32_si128(i32::from(shift));
        let pointer = destination.as_mut_ptr();
        let mut x = 0;
        while x + 16 <= width {
            let (low, high) = unsafe { self.sixteen(x) };
            let packed =
                _mm256_packs_epi32(_mm256_sra_epi32(low, count), _mm256_sra_epi32(high, count));
            unsafe { _mm256_storeu_si256(pointer.add(x).cast(), packed) };
            x += 16;
        }
        if x + 8 <= width {
            let (low, high) = unsafe { self.eight(x) };
            let packed = _mm_packs_epi32(_mm_sra_epi32(low, count), _mm_sra_epi32(high, count));
            unsafe { _mm_storeu_si128(pointer.add(x).cast(), packed) };
            x += 8;
        }
        if x + 4 <= width {
            let sum = _mm_sra_epi32(unsafe { self.four(x) }, count);
            unsafe { _mm_storel_epi64(pointer.add(x).cast(), _mm_packs_epi32(sum, sum)) };
            x += 4;
        }
        for (x, value) in destination.iter_mut().enumerate().take(width).skip(x) {
            *value = (self.scalar(x) >> shift) as i16;
        }
    }
}
