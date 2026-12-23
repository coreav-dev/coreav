use super::Avx2;
use crate::{BitDepth, Error, RectMut};
use core::arch::x86_64::*;

const RING: usize = 8;
const WIDTH: usize = 64;

pub(crate) const BLOCK_SCRATCH_BYTES: usize =
    core::mem::size_of::<[[i16; WIDTH]; RING]>() + core::mem::size_of::<[&[i16]; RING]>();

pub(crate) enum Block<'a> {
    Predictor(RectMut<'a, i32>),
    Samples(RectMut<'a, u16>),
}

impl Avx2 {
    /// Reports whether any sample is above the bit depth's maximum.
    pub(crate) fn exceeds(self, rows: &[&[u16]], depth: BitDepth) -> bool {
        unsafe { exceeds(rows, depth.max_sample()) }
    }

    /// Asks for the cache lines of a block before filtering starts to wait for them one by one.
    #[inline(always)]
    pub(crate) fn prefetch(self, rows: &[&[u16]]) {
        for row in rows {
            let [Some(first), Some(last)] = [row.first(), row.last()] else {
                continue;
            };
            unsafe {
                _mm_prefetch::<_MM_HINT_T0>(core::ptr::from_ref(first).cast());
                _mm_prefetch::<_MM_HINT_T0>(core::ptr::from_ref(last).cast());
            }
            if row.len() > 33 {
                for line in row.iter().skip(32).step_by(32) {
                    unsafe { _mm_prefetch::<_MM_HINT_T0>(core::ptr::from_ref(line).cast()) };
                }
            }
        }
    }

    /// Filters source samples that fit `depth`.
    pub(crate) fn interpolate_block(
        self,
        sources: &[&[u16]],
        x_filter: &[i32],
        y_filter: &[i32],
        depth: BitDepth,
        output: Block<'_>,
    ) -> Result<(), Error> {
        let first_shift = depth.bits() - 8;
        let internal_shift = 14 - depth.bits();
        let (width, height) = match &output {
            Block::Predictor(output) => (output.width, output.height),
            Block::Samples(output) => (output.width, output.height),
        };
        if !matches!(x_filter.len(), 0 | 4 | 8)
            || !matches!(y_filter.len(), 0 | 4 | 8)
            || !(4..=6).contains(&internal_shift)
            || first_shift != 6 - internal_shift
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
        match output {
            Block::Predictor(output) => {
                let out = Out {
                    data: output.data.as_mut_ptr(),
                    stride: output.stride,
                    width,
                    shift: internal_shift,
                    maximum: 0,
                };
                unsafe { block(sources, taps, out) };
            }
            Block::Samples(output) => {
                let out = Out {
                    data: output.data.as_mut_ptr(),
                    stride: output.stride,
                    width,
                    shift: internal_shift,
                    maximum: (1 << (14 - internal_shift)) - 1,
                };
                unsafe { block(sources, taps, out) };
            }
        }
        Ok(())
    }
}

#[target_feature(enable = "avx2")]
unsafe fn exceeds(rows: &[&[u16]], maximum: u16) -> bool {
    let mut wide = _mm256_setzero_si256();
    let mut narrow = _mm_setzero_si128();
    let mut tail = 0;
    for row in rows {
        let mut groups = row.chunks_exact(16);
        for group in groups.by_ref() {
            let samples = unsafe { _mm256_loadu_si256(group.as_ptr().cast()) };
            wide = _mm256_max_epu16(wide, samples);
        }
        let mut rest = groups.remainder().chunks_exact(8);
        for group in rest.by_ref() {
            let samples = unsafe { _mm_loadu_si128(group.as_ptr().cast()) };
            narrow = _mm_max_epu16(narrow, samples);
        }
        tail = rest
            .remainder()
            .iter()
            .fold(tail, |peak, &sample| peak.max(sample));
    }
    let peak = _mm_max_epu16(
        narrow,
        _mm_max_epu16(
            _mm256_castsi256_si128(wide),
            _mm256_extracti128_si256::<1>(wide),
        ),
    );
    let limit = _mm_set1_epi16(maximum as i16);
    _mm_movemask_epi8(_mm_cmpeq_epi16(_mm_max_epu16(peak, limit), limit)) != 0xffff
        || tail > maximum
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

trait Element: Copy {
    const SAMPLES: bool;
}

impl Element for i32 {
    const SAMPLES: bool = false;
}

impl Element for u16 {
    const SAMPLES: bool = true;
}

#[derive(Clone, Copy)]
struct Out<E> {
    data: *mut E,
    stride: usize,
    width: usize,
    shift: u8,
    maximum: i32,
}

impl<E: Element> Out<E> {
    #[inline]
    #[target_feature(enable = "avx2")]
    unsafe fn finish8(self, values: __m256i) -> __m256i {
        let rounded = _mm256_add_epi32(values, _mm256_set1_epi32(1 << (self.shift - 1)));
        let shifted = _mm256_sra_epi32(rounded, _mm_cvtsi32_si128(i32::from(self.shift)));
        _mm256_min_epi32(
            _mm256_max_epi32(shifted, _mm256_setzero_si256()),
            _mm256_set1_epi32(self.maximum),
        )
    }

    #[inline]
    #[target_feature(enable = "avx2")]
    unsafe fn eight(self, y: usize, x: usize, values: __m256i) {
        let at = self.data.wrapping_add(y * self.stride + x);
        if E::SAMPLES {
            let values = unsafe { self.finish8(values) };
            let packed = _mm256_permute4x64_epi64::<0x08>(_mm256_packus_epi32(values, values));
            unsafe { _mm_storeu_si128(at.cast(), _mm256_castsi256_si128(packed)) };
        } else {
            unsafe { _mm256_storeu_si256(at.cast(), values) };
        }
    }

    #[inline]
    #[target_feature(enable = "avx2")]
    unsafe fn four(self, y: usize, x: usize, values: __m128i) {
        let at = self.data.wrapping_add(y * self.stride + x);
        if E::SAMPLES {
            let values = unsafe { self.finish8(_mm256_castsi128_si256(values)) };
            let values = _mm256_castsi256_si128(values);
            unsafe { _mm_storel_epi64(at.cast(), _mm_packus_epi32(values, values)) };
        } else {
            unsafe { _mm_storeu_si128(at.cast(), values) };
        }
    }

    #[inline]
    #[target_feature(enable = "avx2")]
    unsafe fn one(self, y: usize, x: usize, value: i32) {
        let at = self.data.wrapping_add(y * self.stride + x);
        if E::SAMPLES {
            let value = ((value + (1 << (self.shift - 1))) >> self.shift).clamp(0, self.maximum);
            unsafe { at.cast::<u16>().write(value as u16) };
        } else {
            unsafe { at.cast::<i32>().write(value) };
        }
    }
}

#[target_feature(enable = "avx2")]
unsafe fn block<E: Element>(sources: &[&[u16]], taps: Taps, out: Out<E>) {
    match (taps.x_pairs, taps.y_pairs) {
        (0, 0) => {
            for (y, row) in sources.iter().enumerate() {
                unsafe { copy_row(row, out, y, taps.internal_shift) };
            }
        }
        (2, 0) => unsafe { horizontal::<E, 2>(sources, taps, out) },
        (4, 0) => unsafe { horizontal::<E, 4>(sources, taps, out) },
        (0, 2) => unsafe { vertical::<E, 2>(sources, taps, out) },
        (0, 4) => unsafe { vertical::<E, 4>(sources, taps, out) },
        (2, 2) => unsafe { two_axis::<E, 2, 2>(sources, taps, out) },
        (2, 4) => unsafe { two_axis::<E, 2, 4>(sources, taps, out) },
        (4, 2) => unsafe { two_axis::<E, 4, 2>(sources, taps, out) },
        _ => unsafe { two_axis::<E, 4, 4>(sources, taps, out) },
    }
}

#[target_feature(enable = "avx2")]
unsafe fn horizontal<E: Element, const P: usize>(sources: &[&[u16]], taps: Taps, out: Out<E>) {
    for (y, row) in sources.iter().enumerate() {
        let sums = Sums::<_, P>::horizontal(row, taps.x);
        unsafe { sums.store(out, y, taps.first_shift) };
    }
}

#[target_feature(enable = "avx2")]
unsafe fn vertical<E: Element, const P: usize>(sources: &[&[u16]], taps: Taps, out: Out<E>) {
    for (y, rows) in sources.windows(2 * P).enumerate() {
        let sums = Sums::<_, P>::vertical(rows, taps.y);
        unsafe { sums.store(out, y, taps.first_shift) };
    }
}

#[target_feature(enable = "avx2")]
unsafe fn two_axis<E: Element, const X: usize, const Y: usize>(
    sources: &[&[u16]],
    taps: Taps,
    out: Out<E>,
) {
    let width = out.width;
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
        unsafe { sums.store(out, y, 6) };
    }
}

#[target_feature(enable = "avx2")]
unsafe fn copy_row<E: Element>(row: &[u16], out: Out<E>, y: usize, shift: u8) {
    let count = _mm_cvtsi32_si128(i32::from(shift));
    let width = out.width;
    let mut x = 0;
    while x + 8 <= width {
        let samples = unsafe { _mm_loadu_si128(row.as_ptr().add(x).cast()) };
        let at = out.data.wrapping_add(y * out.stride + x);
        if E::SAMPLES {
            unsafe { _mm_storeu_si128(at.cast(), samples) };
        } else {
            let wide = _mm256_sll_epi32(_mm256_cvtepu16_epi32(samples), count);
            unsafe { _mm256_storeu_si256(at.cast(), wide) };
        }
        x += 8;
    }
    for (x, &sample) in row.iter().enumerate().take(width).skip(x) {
        let at = out.data.wrapping_add(y * out.stride + x);
        if E::SAMPLES {
            unsafe { at.cast::<u16>().write(sample) };
        } else {
            unsafe { at.cast::<i32>().write(i32::from(sample) << shift) };
        }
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
        for pair in 0..P {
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
        for pair in 0..P {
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
        for pair in 0..P {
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
        for pair in 0..P {
            let (first, second) = self.sources(pair, x);
            let a = unsafe { _mm_loadl_epi64(first.cast()) };
            let b = unsafe { _mm_loadl_epi64(second.cast()) };
            let weight = _mm_set1_epi32(self.weight(pair));
            sum = _mm_add_epi32(sum, _mm_madd_epi16(_mm_unpacklo_epi16(a, b), weight));
        }
        sum
    }

    #[inline]
    #[target_feature(enable = "avx2")]
    unsafe fn store<E: Element>(&self, out: Out<E>, y: usize, shift: u8) {
        let count = _mm_cvtsi32_si128(i32::from(shift));
        let width = out.width;
        let mut x = 0;
        while x + 16 <= width {
            let (low, high) = unsafe { self.sixteen(x) };
            let (low, high) = (_mm256_sra_epi32(low, count), _mm256_sra_epi32(high, count));
            unsafe {
                out.eight(y, x, _mm256_permute2x128_si256::<0x20>(low, high));
                out.eight(y, x + 8, _mm256_permute2x128_si256::<0x31>(low, high));
            }
            x += 16;
        }
        if x + 8 <= width {
            let (low, high) = unsafe { self.eight(x) };
            let values = _mm256_set_m128i(_mm_sra_epi32(high, count), _mm_sra_epi32(low, count));
            unsafe { out.eight(y, x, values) };
            x += 8;
        }
        if x + 4 <= width {
            let sum = unsafe { self.four(x) };
            unsafe { out.four(y, x, _mm_sra_epi32(sum, count)) };
            x += 4;
        }
        for x in x..width {
            unsafe { out.one(y, x, self.scalar(x) >> shift) };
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
