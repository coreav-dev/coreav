use super::Avx2;
use crate::{BitDepth, Error, Rect, RectMut, domain::check_rectangle};
use core::arch::x86_64::*;

const WIDTH: usize = 64;
const TAPS: usize = 8;

pub(crate) const BLOCK_SCRATCH_BYTES: usize =
    core::mem::size_of::<[__m256i; TAPS]>() + 2 * core::mem::size_of::<[__m256i; TAPS / 2]>();

pub(crate) enum Block<'a> {
    Predictor(RectMut<'a, i32>),
    Samples(RectMut<'a, u16>),
    /// Predictors less `BIAS`, for a later `Second`.
    First(RectMut<'a, i16>),
    /// The rounded average with the predictors that `First` stored.
    Second(RectMut<'a, u16>, Rect<'a, i16>),
}

/// Moves every predictor, which lies between -16880 and 33247, into the range of `i16`.
const BIAS: i32 = 8192;

/// Views the storage of `i32` predictors as twice as many `i16` values.
pub(crate) fn halves(values: &mut [i32]) -> &mut [i16] {
    unsafe { core::slice::from_raw_parts_mut(values.as_mut_ptr().cast(), 2 * values.len()) }
}

/// Views the storage of `i32` predictors as twice as many `i16` values.
pub(crate) fn halves_ref(values: &[i32]) -> &[i16] {
    unsafe { core::slice::from_raw_parts(values.as_ptr().cast(), 2 * values.len()) }
}

/// `rows` rows of `width` samples whose starts are `stride` samples apart, all inside `data`.
#[derive(Clone, Copy)]
pub(crate) struct Source<'a> {
    data: &'a [u16],
    stride: usize,
    width: usize,
    rows: usize,
}

impl<'a> Source<'a> {
    #[inline]
    pub(crate) fn new(
        data: &'a [u16],
        stride: usize,
        width: usize,
        rows: usize,
    ) -> Result<Self, Error> {
        check_rectangle(data.len(), stride, width, rows)?;
        Ok(Self {
            data,
            stride,
            width,
            rows,
        })
    }

    #[inline]
    fn iter(self) -> impl Iterator<Item = &'a [u16]> {
        self.data
            .chunks(self.stride)
            .take(self.rows)
            .filter_map(move |row| row.get(..self.width))
    }
}

impl Avx2 {
    /// Reports whether any sample is above the bit depth's maximum.
    pub(crate) fn exceeds(self, source: Source<'_>, depth: BitDepth) -> bool {
        unsafe { exceeds(source, depth.max_sample()) }
    }

    /// Asks for the cache lines of a block before filtering starts to wait for them one by one.
    #[inline(always)]
    pub(crate) fn prefetch(self, source: Source<'_>) {
        let fetch = |at: usize| {
            let line = source.data.as_ptr().wrapping_add(at);
            unsafe { _mm_prefetch::<_MM_HINT_T0>(line.cast()) };
        };
        for row in 0..source.rows {
            let start = row * source.stride;
            for x in (0..source.width - 1).step_by(32) {
                fetch(start + x);
            }
            fetch(start + source.width - 1);
        }
    }

    /// Filters source samples that fit `depth`.
    pub(crate) fn interpolate_block(
        self,
        source: Source<'_>,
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
            Block::First(output) => (output.width, output.height),
            Block::Second(output, first) => {
                if first.width != output.width || first.height != output.height {
                    return Err(Error::Rectangle);
                }
                (output.width, output.height)
            }
        };
        if !matches!(x_filter.len(), 0 | 4 | 8)
            || !matches!(y_filter.len(), 0 | 4 | 8)
            || !(4..=6).contains(&internal_shift)
            || first_shift != 6 - internal_shift
            || width > WIDTH
        {
            return Err(Error::Buffer);
        }
        if source.width != width + x_filter.len().saturating_sub(1)
            || source.rows != height + y_filter.len().saturating_sub(1)
        {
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
        let maximum = i32::from(depth.max_sample());
        match output {
            Block::Predictor(output) => {
                let out = Out::new(output, internal_shift, maximum);
                unsafe { block(source, taps, out) };
            }
            Block::Samples(output) => {
                let out = Out::new(output, internal_shift, maximum);
                unsafe { block(source, taps, out) };
            }
            Block::First(output) => {
                let out = Out::new(output, internal_shift, maximum);
                unsafe { block(source, taps, out) };
            }
            Block::Second(output, first) => {
                let out = Out {
                    data: output.data.as_mut_ptr().cast::<Averaged>(),
                    stride: output.stride,
                    width,
                    shift: internal_shift,
                    maximum,
                    first: first.data.as_ptr(),
                    first_stride: first.stride,
                };
                unsafe { block(source, taps, out) };
            }
        }
        Ok(())
    }
}

#[target_feature(enable = "avx2")]
unsafe fn exceeds(source: Source<'_>, maximum: u16) -> bool {
    let mut wide = _mm256_setzero_si256();
    let mut narrow = _mm_setzero_si128();
    let mut tail = 0;
    for row in source.iter() {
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

impl Taps {
    /// The shifts after a horizontal filter with `X` pairs of taps and after a vertical one.
    #[inline]
    #[target_feature(enable = "avx2")]
    fn shifts<const X: usize>(self) -> (__m128i, __m128i) {
        let first = _mm_cvtsi32_si128(i32::from(self.first_shift));
        let second = if X == 0 { first } else { _mm_cvtsi32_si128(6) };
        (first, second)
    }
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

enum Kind {
    Predictor,
    Samples,
    First,
    Second,
}

trait Element: Copy {
    const KIND: Kind;
}

impl Element for i32 {
    const KIND: Kind = Kind::Predictor;
}

impl Element for u16 {
    const KIND: Kind = Kind::Samples;
}

impl Element for i16 {
    const KIND: Kind = Kind::First;
}

/// A sample that averages two predictors.
#[derive(Clone, Copy)]
#[repr(transparent)]
struct Averaged(u16);

impl Element for Averaged {
    const KIND: Kind = Kind::Second;
}

#[derive(Clone, Copy)]
struct Out<E> {
    data: *mut E,
    stride: usize,
    width: usize,
    shift: u8,
    maximum: i32,
    first: *const i16,
    first_stride: usize,
}

impl<E: Element> Out<E> {
    fn new(output: RectMut<'_, E>, shift: u8, maximum: i32) -> Self {
        Self {
            data: output.data.as_mut_ptr(),
            stride: output.stride,
            width: output.width,
            shift,
            maximum,
            first: core::ptr::null(),
            first_stride: 0,
        }
    }

    #[inline]
    fn first(self, y: usize, x: usize) -> *const i16 {
        self.first.wrapping_add(y * self.first_stride + x)
    }

    /// Averages two predictors that are both short of `BIAS`. A saturated sum is outside the
    /// sample range on the same side as the exact one.
    #[inline]
    #[target_feature(enable = "avx2")]
    unsafe fn average16(self, a: __m256i, b: __m256i) -> __m256i {
        let count = _mm_cvtsi32_si128(i32::from(self.shift) + 1);
        let sum = _mm256_adds_epi16(_mm256_adds_epi16(a, b), _mm256_set1_epi16(1 << self.shift));
        let bias = _mm256_set1_epi16(((2 * BIAS) >> (self.shift + 1)) as i16);
        let value = _mm256_add_epi16(_mm256_sra_epi16(sum, count), bias);
        let maximum = _mm256_set1_epi16(self.maximum as i16);
        _mm256_min_epi16(_mm256_max_epi16(value, _mm256_setzero_si256()), maximum)
    }

    #[inline]
    #[target_feature(enable = "avx2")]
    unsafe fn average8(self, a: __m128i, b: __m128i) -> __m128i {
        let (a, b) = (_mm256_castsi128_si256(a), _mm256_castsi128_si256(b));
        _mm256_castsi256_si128(unsafe { self.average16(a, b) })
    }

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

    /// Stores sixteen values whose halves are interleaved by 128-bit lane, as unpacking leaves them.
    #[inline]
    #[target_feature(enable = "avx2")]
    unsafe fn sixteen(self, y: usize, x: usize, low: __m256i, high: __m256i) {
        let at = self.data.wrapping_add(y * self.stride + x);
        let bias = _mm256_set1_epi32(BIAS);
        let packed = _mm256_packs_epi32(_mm256_sub_epi32(low, bias), _mm256_sub_epi32(high, bias));
        match E::KIND {
            Kind::Predictor => unsafe {
                self.eight(y, x, _mm256_permute2x128_si256::<0x20>(low, high));
                self.eight(y, x + 8, _mm256_permute2x128_si256::<0x31>(low, high));
            },
            Kind::Samples => {
                let (low, high) = unsafe { (self.finish8(low), self.finish8(high)) };
                unsafe { _mm256_storeu_si256(at.cast(), _mm256_packus_epi32(low, high)) };
            }
            Kind::First => unsafe { _mm256_storeu_si256(at.cast(), packed) },
            Kind::Second => unsafe {
                let first = _mm256_loadu_si256(self.first(y, x).cast());
                _mm256_storeu_si256(at.cast(), self.average16(first, packed));
            },
        }
    }

    #[inline]
    #[target_feature(enable = "avx2")]
    unsafe fn eight(self, y: usize, x: usize, values: __m256i) {
        let at = self.data.wrapping_add(y * self.stride + x);
        let biased = _mm256_sub_epi32(values, _mm256_set1_epi32(BIAS));
        let biased = _mm256_permute4x64_epi64::<0x08>(_mm256_packs_epi32(biased, biased));
        let biased = _mm256_castsi256_si128(biased);
        match E::KIND {
            Kind::Predictor => unsafe { _mm256_storeu_si256(at.cast(), values) },
            Kind::Samples => {
                let values = unsafe { self.finish8(values) };
                let packed = _mm256_permute4x64_epi64::<0x08>(_mm256_packus_epi32(values, values));
                unsafe { _mm_storeu_si128(at.cast(), _mm256_castsi256_si128(packed)) };
            }
            Kind::First => unsafe { _mm_storeu_si128(at.cast(), biased) },
            Kind::Second => unsafe {
                let first = _mm_loadu_si128(self.first(y, x).cast());
                _mm_storeu_si128(at.cast(), self.average8(first, biased));
            },
        }
    }

    #[inline]
    #[target_feature(enable = "avx2")]
    unsafe fn four(self, y: usize, x: usize, values: __m128i) {
        let at = self.data.wrapping_add(y * self.stride + x);
        let biased = _mm_sub_epi32(values, _mm_set1_epi32(BIAS));
        let biased = _mm_packs_epi32(biased, biased);
        match E::KIND {
            Kind::Predictor => unsafe { _mm_storeu_si128(at.cast(), values) },
            Kind::Samples => {
                let values = unsafe { self.finish8(_mm256_castsi128_si256(values)) };
                let values = _mm256_castsi256_si128(values);
                unsafe { _mm_storel_epi64(at.cast(), _mm_packus_epi32(values, values)) };
            }
            Kind::First => unsafe { _mm_storel_epi64(at.cast(), biased) },
            Kind::Second => unsafe {
                let first = _mm_loadl_epi64(self.first(y, x).cast());
                _mm_storel_epi64(at.cast(), self.average8(first, biased));
            },
        }
    }

    #[inline]
    #[target_feature(enable = "avx2")]
    unsafe fn one(self, y: usize, x: usize, value: i32) {
        let at = self.data.wrapping_add(y * self.stride + x);
        match E::KIND {
            Kind::Predictor => unsafe { at.cast::<i32>().write(value) },
            Kind::Samples => {
                let value = (value + (1 << (self.shift - 1))) >> self.shift;
                unsafe { at.cast::<u16>().write(value.clamp(0, self.maximum) as u16) };
            }
            Kind::First => unsafe { at.cast::<i16>().write((value - BIAS) as i16) },
            Kind::Second => {
                let first = i32::from(unsafe { self.first(y, x).read() }) + BIAS;
                let value = (first + value + (1 << self.shift)) >> (self.shift + 1);
                unsafe { at.cast::<u16>().write(value.clamp(0, self.maximum) as u16) };
            }
        }
    }
}

#[target_feature(enable = "avx2")]
unsafe fn block<E: Element>(source: Source<'_>, taps: Taps, out: Out<E>) {
    match (taps.x_pairs, taps.y_pairs) {
        (0, 0) => {
            for (y, row) in source.iter().enumerate() {
                unsafe { copy_row(row, out, y, taps.internal_shift) };
            }
        }
        (2, 0) => unsafe { filter::<E, 2, 0>(source, taps, out) },
        (4, 0) => unsafe { filter::<E, 4, 0>(source, taps, out) },
        (0, 2) => unsafe { filter::<E, 0, 2>(source, taps, out) },
        (0, 4) => unsafe { filter::<E, 0, 4>(source, taps, out) },
        (2, 2) => unsafe { filter::<E, 2, 2>(source, taps, out) },
        (2, 4) => unsafe { filter::<E, 2, 4>(source, taps, out) },
        (4, 2) => unsafe { filter::<E, 4, 2>(source, taps, out) },
        _ => unsafe { filter::<E, 4, 4>(source, taps, out) },
    }
}

/// Filters a block in columns of 16, 8, 4 and 1 samples, each from the first row to the last,
/// with `X` pairs of horizontal taps and `Y` pairs of vertical taps.
#[target_feature(enable = "avx2")]
unsafe fn filter<E: Element, const X: usize, const Y: usize>(
    source: Source<'_>,
    taps: Taps,
    out: Out<E>,
) {
    let mut x = 0;
    while x + 16 <= out.width {
        unsafe { column16::<E, X, Y>(source, taps, out, x) };
        x += 16;
    }
    if x + 8 <= out.width {
        unsafe { column8::<E, X, Y, true>(source, taps, out, x) };
        x += 8;
    }
    if x + 4 <= out.width {
        unsafe { column8::<E, X, Y, false>(source, taps, out, x) };
        x += 4;
    }
    for x in x..out.width {
        unsafe { column1::<E, X, Y>(source, taps, out, x) };
    }
}

#[target_feature(enable = "avx2")]
unsafe fn column16<E: Element, const X: usize, const Y: usize>(
    source: Source<'_>,
    taps: Taps,
    out: Out<E>,
    x: usize,
) {
    let weights_x = taps.x.map(|weight| _mm256_set1_epi32(weight));
    let weights_y = taps.y.map(|weight| _mm256_set1_epi32(weight));
    let (first, second) = taps.shifts::<X>();
    let mut held = [_mm256_setzero_si256(); TAPS];
    for index in 0..source.rows {
        let at = source.data.as_ptr().cast::<i16>();
        let at = at.wrapping_add(index * source.stride + x);
        let line = if X == 0 {
            unsafe { _mm256_loadu_si256(at.cast()) }
        } else {
            let mut low = _mm256_setzero_si256();
            let mut high = _mm256_setzero_si256();
            for (pair, &weight) in weights_x.iter().enumerate().take(X) {
                let a = unsafe { _mm256_loadu_si256(at.wrapping_add(2 * pair).cast()) };
                let b = unsafe { _mm256_loadu_si256(at.wrapping_add(2 * pair + 1).cast()) };
                let (l, h) = (_mm256_unpacklo_epi16(a, b), _mm256_unpackhi_epi16(a, b));
                low = _mm256_add_epi32(low, _mm256_madd_epi16(l, weight));
                high = _mm256_add_epi32(high, _mm256_madd_epi16(h, weight));
            }
            let (low, high) = (_mm256_sra_epi32(low, first), _mm256_sra_epi32(high, first));
            if Y == 0 {
                unsafe { out.sixteen(index, x, low, high) };
                continue;
            }
            _mm256_packs_epi32(low, high)
        };
        let [_, b, c, d, e, f, g, h] = held;
        held = [b, c, d, e, f, g, h, line];
        let Some(y) = (index + 1).checked_sub(2 * Y) else {
            continue;
        };
        let mut low = _mm256_setzero_si256();
        let mut high = _mm256_setzero_si256();
        let pairs = held.chunks_exact(2).skip(TAPS / 2 - Y);
        for (pair, &weight) in pairs.zip(&weights_y) {
            if let [a, b] = *pair {
                let (l, h) = (_mm256_unpacklo_epi16(a, b), _mm256_unpackhi_epi16(a, b));
                low = _mm256_add_epi32(low, _mm256_madd_epi16(l, weight));
                high = _mm256_add_epi32(high, _mm256_madd_epi16(h, weight));
            }
        }
        let (low, high) = (
            _mm256_sra_epi32(low, second),
            _mm256_sra_epi32(high, second),
        );
        unsafe { out.sixteen(y, x, low, high) };
    }
}

/// Filters eight columns, or four when `EIGHT` is false.
#[target_feature(enable = "avx2")]
unsafe fn column8<E: Element, const X: usize, const Y: usize, const EIGHT: bool>(
    source: Source<'_>,
    taps: Taps,
    out: Out<E>,
    x: usize,
) {
    let weights_x = taps.x.map(|weight| _mm_set1_epi32(weight));
    let weights_y = taps.y.map(|weight| _mm_set1_epi32(weight));
    let (first, second) = taps.shifts::<X>();
    let mut held = [_mm_setzero_si128(); TAPS];
    for index in 0..source.rows {
        let at = source.data.as_ptr().cast::<i16>();
        let at = at.wrapping_add(index * source.stride + x);
        let line = if X == 0 {
            unsafe { load::<EIGHT>(at) }
        } else {
            let mut low = _mm_setzero_si128();
            let mut high = _mm_setzero_si128();
            for (pair, &weight) in weights_x.iter().enumerate().take(X) {
                let a = unsafe { load::<EIGHT>(at.wrapping_add(2 * pair)) };
                let b = unsafe { load::<EIGHT>(at.wrapping_add(2 * pair + 1)) };
                let (l, h) = (_mm_unpacklo_epi16(a, b), _mm_unpackhi_epi16(a, b));
                low = _mm_add_epi32(low, _mm_madd_epi16(l, weight));
                if EIGHT {
                    high = _mm_add_epi32(high, _mm_madd_epi16(h, weight));
                }
            }
            let (low, high) = (_mm_sra_epi32(low, first), _mm_sra_epi32(high, first));
            if Y == 0 {
                unsafe { put::<E, EIGHT>(out, index, x, low, high) };
                continue;
            }
            _mm_packs_epi32(low, high)
        };
        let [_, b, c, d, e, f, g, h] = held;
        held = [b, c, d, e, f, g, h, line];
        let Some(y) = (index + 1).checked_sub(2 * Y) else {
            continue;
        };
        let mut low = _mm_setzero_si128();
        let mut high = _mm_setzero_si128();
        let pairs = held.chunks_exact(2).skip(TAPS / 2 - Y);
        for (pair, &weight) in pairs.zip(&weights_y) {
            if let [a, b] = *pair {
                let (l, h) = (_mm_unpacklo_epi16(a, b), _mm_unpackhi_epi16(a, b));
                low = _mm_add_epi32(low, _mm_madd_epi16(l, weight));
                if EIGHT {
                    high = _mm_add_epi32(high, _mm_madd_epi16(h, weight));
                }
            }
        }
        let (low, high) = (_mm_sra_epi32(low, second), _mm_sra_epi32(high, second));
        unsafe { put::<E, EIGHT>(out, y, x, low, high) };
    }
}

#[inline]
#[target_feature(enable = "avx2")]
unsafe fn load<const EIGHT: bool>(at: *const i16) -> __m128i {
    if EIGHT {
        unsafe { _mm_loadu_si128(at.cast()) }
    } else {
        unsafe { _mm_loadl_epi64(at.cast()) }
    }
}

#[inline]
#[target_feature(enable = "avx2")]
unsafe fn put<E: Element, const EIGHT: bool>(
    out: Out<E>,
    y: usize,
    x: usize,
    low: __m128i,
    high: __m128i,
) {
    if EIGHT {
        unsafe { out.eight(y, x, _mm256_set_m128i(high, low)) };
    } else {
        unsafe { out.four(y, x, low) };
    }
}

#[target_feature(enable = "avx2")]
unsafe fn column1<E: Element, const X: usize, const Y: usize>(
    source: Source<'_>,
    taps: Taps,
    out: Out<E>,
    x: usize,
) {
    let apply = |values: &[i32], weights: &[i32; 4]| -> i32 {
        let pairs = values.chunks_exact(2).zip(weights);
        pairs
            .map(|(pair, &weight)| match *pair {
                [a, b] => a * i32::from(weight as i16) + b * (weight >> 16),
                _ => 0,
            })
            .sum()
    };
    let mut held = [0; TAPS];
    for (index, row) in source.iter().enumerate() {
        let mut values = [0; TAPS];
        for (value, &sample) in values.iter_mut().zip(row.iter().skip(x)).take(2 * X.max(1)) {
            *value = i32::from(sample);
        }
        let line = if X == 0 {
            values[0]
        } else {
            apply(&values, &taps.x) >> taps.first_shift
        };
        if Y == 0 {
            unsafe { out.one(index, x, line) };
            continue;
        }
        let [_, b, c, d, e, f, g, h] = held;
        held = [b, c, d, e, f, g, h, line];
        if let Some(y) = (index + 1).checked_sub(2 * Y) {
            let shift = if X == 0 { taps.first_shift } else { 6 };
            let sum = apply(held.get(TAPS - 2 * Y..).unwrap_or(&[]), &taps.y);
            unsafe { out.one(y, x, sum >> shift) };
        }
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
        let biased = _mm_sub_epi16(_mm_sll_epi16(samples, count), _mm_set1_epi16(BIAS as i16));
        match E::KIND {
            Kind::Predictor => {
                let wide = _mm256_sll_epi32(_mm256_cvtepu16_epi32(samples), count);
                unsafe { _mm256_storeu_si256(at.cast(), wide) };
            }
            Kind::Samples => unsafe { _mm_storeu_si128(at.cast(), samples) },
            Kind::First => unsafe { _mm_storeu_si128(at.cast(), biased) },
            Kind::Second => unsafe {
                let first = _mm_loadu_si128(out.first(y, x).cast());
                _mm_storeu_si128(at.cast(), out.average8(first, biased));
            },
        }
        x += 8;
    }
    if x + 4 <= width {
        let samples = unsafe { _mm_loadl_epi64(row.as_ptr().add(x).cast()) };
        let values = _mm_sll_epi32(_mm_cvtepu16_epi32(samples), count);
        unsafe { out.four(y, x, values) };
        x += 4;
    }
    for (x, &sample) in row.iter().enumerate().take(width).skip(x) {
        unsafe { out.one(y, x, i32::from(sample) << shift) };
    }
}

#[test]
fn a_source_must_lie_inside_its_samples() {
    let samples = [0; 5 * 20 + 9];
    let source = |length: usize, stride, width, rows| {
        Source::new(&samples[..length], stride, width, rows).is_ok()
    };
    assert!(source(5 * 20 + 9, 20, 9, 6));
    assert!(!source(5 * 20 + 8, 20, 9, 6));
    assert!(!source(5 * 20 + 9, 20, 9, 7));
    assert!(!source(5 * 20 + 9, 20, 10, 6));
    assert!(!source(5 * 20 + 9, 8, 9, 6));
    assert!(!source(5 * 20 + 9, usize::MAX, 9, 6));
    assert!(!source(5 * 20 + 9, 20, 0, 6));
    assert!(!source(5 * 20 + 9, 20, 9, 0));
}
