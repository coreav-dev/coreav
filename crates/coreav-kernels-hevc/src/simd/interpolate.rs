use super::Avx2;
use crate::{BitDepth, Error, Rect, RectMut, domain::check_rectangle};
use core::arch::x86_64::*;
use core::mem::MaybeUninit;

const WIDTH: usize = 64;
const TAPS: usize = 8;
const BAND: usize = 32;

/// The interleaved rows of the first stage that one band of output rows needs.
const HELD: usize = BAND + TAPS - 2;
type Held = [MaybeUninit<[__m256i; 2]>; HELD];

pub(crate) const BLOCK_SCRATCH_BYTES: usize =
    core::mem::size_of::<Held>() + 2 * core::mem::size_of::<[__m256i; TAPS]>();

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
    fn at(self, y: usize, x: usize) -> *const u16 {
        self.data.as_ptr().wrapping_add(y * self.stride + x)
    }

    /// A row on its own.
    #[inline]
    fn row(self, y: usize) -> Self {
        Self {
            data: self.data.get(y * self.stride..).unwrap_or(&[]),
            rows: 1,
            ..self
        }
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
        let last = source.width - 1;
        for y in 0..source.rows {
            let mut x = 0;
            while x < last {
                unsafe { _mm_prefetch::<_MM_HINT_T0>(source.at(y, x).cast()) };
                x += 32;
            }
            unsafe { _mm_prefetch::<_MM_HINT_T0>(source.at(y, last).cast()) };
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
        let taps = x_filter.len().max(y_filter.len());
        if !matches!(taps, 0 | 4 | 8)
            || [x_filter, y_filter]
                .iter()
                .any(|v| v.len() % taps.max(1) != 0)
            || width > WIDTH
            || source.width != width + x_filter.len().saturating_sub(1)
            || source.rows != height + y_filter.len().saturating_sub(1)
        {
            return Err(Error::Buffer);
        }
        let filters = [x_filter, y_filter];
        match output {
            Block::Predictor(output) => unsafe { block(source, filters, Out::new(output, depth)) },
            Block::Samples(output) => {
                let out = Out::new(output, depth);
                out.prefetch();
                unsafe { block(source, filters, out) };
            }
            Block::First(output) => unsafe { block(source, filters, Out::new(output, depth)) },
            Block::Second(output, first) => {
                let out = Out {
                    data: output.data.as_mut_ptr().cast::<Averaged>(),
                    stride: output.stride,
                    width,
                    height,
                    depth,
                    first: first.data.as_ptr(),
                    first_stride: first.stride,
                };
                out.prefetch();
                unsafe { block(source, filters, out) };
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
    height: usize,
    depth: BitDepth,
    first: *const i16,
    first_stride: usize,
}

impl<E: Element> Out<E> {
    fn new(output: RectMut<'_, E>, depth: BitDepth) -> Self {
        Self {
            data: output.data.as_mut_ptr(),
            stride: output.stride,
            width: output.width,
            height: output.height,
            depth,
            first: core::ptr::null(),
            first_stride: 0,
        }
    }

    /// A row on its own.
    #[inline]
    fn row(self, y: usize) -> Self {
        Self {
            data: self.at(y, 0),
            height: 1,
            first: self.first.wrapping_add(y * self.first_stride),
            ..self
        }
    }

    /// Asks for the cache lines of the output before the filter writes them.
    #[inline(always)]
    fn prefetch(self) {
        let last = self.width - 1;
        for y in 0..self.height {
            let mut x = 0;
            while x < last {
                unsafe { _mm_prefetch::<_MM_HINT_T0>(self.at(y, x).cast()) };
                x += 32;
            }
            unsafe { _mm_prefetch::<_MM_HINT_T0>(self.at(y, last).cast()) };
        }
    }

    /// The bits that a predictor has beyond a sample.
    #[inline]
    fn shift(self) -> u8 {
        14 - self.depth.bits()
    }

    #[inline]
    fn at(self, y: usize, x: usize) -> *mut E {
        self.data.wrapping_add(y * self.stride + x)
    }

    /// Averages held predictors and others that are both short of `BIAS`. A saturated sum is
    /// outside the sample range on the same side as the exact one.
    #[inline]
    #[target_feature(enable = "avx2")]
    unsafe fn average<const W: usize>(self, y: usize, x: usize, values: __m256i) -> __m256i {
        let first = self.first.wrapping_add(y * self.first_stride + x);
        let first = unsafe { load::<W>(first.cast()) };
        let shift = self.shift() + 1;
        let rounding = _mm256_set1_epi16(1 << (shift - 1));
        let sum = _mm256_adds_epi16(_mm256_adds_epi16(first, values), rounding);
        let value = _mm256_sra_epi16(sum, _mm_cvtsi32_si128(i32::from(shift)));
        let bias = _mm256_set1_epi16(((2 * BIAS) >> shift) as i16);
        self.clamp(_mm256_add_epi16(value, bias))
    }

    #[inline]
    #[target_feature(enable = "avx2")]
    fn clamp(self, values: __m256i) -> __m256i {
        let maximum = _mm256_set1_epi16(self.depth.max_sample() as i16);
        _mm256_min_epi16(_mm256_max_epi16(values, _mm256_setzero_si256()), maximum)
    }

    /// Stores `W` predictors that fit `i16`.
    #[inline]
    #[target_feature(enable = "avx2")]
    unsafe fn words<const W: usize>(self, y: usize, x: usize, values: __m256i) {
        let at = self.at(y, x);
        let biased = _mm256_sub_epi16(values, _mm256_set1_epi16(BIAS as i16));
        match E::KIND {
            Kind::Predictor => {
                let low = _mm256_srai_epi32::<16>(_mm256_unpacklo_epi16(values, values));
                let high = _mm256_srai_epi32::<16>(_mm256_unpackhi_epi16(values, values));
                unsafe { store_wide::<W>(at.cast(), low, high) };
            }
            Kind::Samples => {
                let rounded = _mm256_add_epi16(values, _mm256_set1_epi16(1 << (self.shift() - 1)));
                let count = _mm_cvtsi32_si128(i32::from(self.shift()));
                let samples = self.clamp(_mm256_sra_epi16(rounded, count));
                unsafe { store::<W>(at.cast(), samples) };
            }
            Kind::First => unsafe { store::<W>(at.cast(), biased) },
            Kind::Second => unsafe { store::<W>(at.cast(), self.average::<W>(y, x, biased)) },
        }
    }

    /// Stores `W` predictors that are sums still to be shifted right by `shift`, with the halves
    /// interleaved by 128-bit lane as unpacking leaves them. Rounding to samples needs one shift,
    /// because dropping low bits twice gives the same value as dropping them together.
    #[inline]
    #[target_feature(enable = "avx2")]
    unsafe fn sums<const W: usize>(self, y: usize, x: usize, [low, high]: [__m256i; 2], shift: u8) {
        let at = self.at(y, x);
        let offset = |low, high, offset: i32, shift: u8| {
            let offset = _mm256_set1_epi32(offset);
            let count = _mm_cvtsi32_si128(i32::from(shift));
            let shifted = |sum| _mm256_sra_epi32(_mm256_add_epi32(sum, offset), count);
            [shifted(low), shifted(high)]
        };
        match E::KIND {
            Kind::Predictor => {
                let [low, high] = offset(low, high, 0, shift);
                unsafe { store_wide::<W>(at.cast(), low, high) };
            }
            Kind::Samples => {
                let shift = shift + self.shift();
                let [low, high] = offset(low, high, 1 << (shift - 1), shift);
                let maximum = _mm256_set1_epi16(self.depth.max_sample() as i16);
                let samples = _mm256_min_epu16(_mm256_packus_epi32(low, high), maximum);
                unsafe { store::<W>(at.cast(), samples) };
            }
            Kind::First | Kind::Second => {
                let [low, high] = offset(low, high, -(BIAS << shift), shift);
                let biased = _mm256_packs_epi32(low, high);
                let values = match E::KIND {
                    Kind::Second => unsafe { self.average::<W>(y, x, biased) },
                    _ => biased,
                };
                unsafe { store::<W>(at.cast(), values) };
            }
        }
    }
}

/// Loads `W` words into the low end of a vector.
#[inline]
#[target_feature(enable = "avx2")]
unsafe fn load<const W: usize>(at: *const u16) -> __m256i {
    let narrow = match W {
        16 => return unsafe { _mm256_loadu_si256(at.cast()) },
        8 => unsafe { _mm_loadu_si128(at.cast()) },
        4 => unsafe { _mm_loadl_epi64(at.cast()) },
        2 => _mm_cvtsi32_si128(unsafe { at.cast::<i32>().read_unaligned() }),
        _ => _mm_cvtsi32_si128(i32::from(unsafe { at.read() })),
    };
    _mm256_castsi128_si256(narrow)
}

/// Stores the `W` words at the low end of a vector.
#[inline]
#[target_feature(enable = "avx2")]
unsafe fn store<const W: usize>(at: *mut u16, values: __m256i) {
    let narrow = _mm256_castsi256_si128(values);
    match W {
        16 => unsafe { _mm256_storeu_si256(at.cast(), values) },
        8 => unsafe { _mm_storeu_si128(at.cast(), narrow) },
        4 => unsafe { _mm_storel_epi64(at.cast(), narrow) },
        2 => unsafe { at.cast::<i32>().write_unaligned(_mm_cvtsi128_si32(narrow)) },
        _ => unsafe { at.write(_mm_cvtsi128_si32(narrow) as u16) },
    }
}

/// Stores `W` values whose halves are interleaved by 128-bit lane.
#[inline]
#[target_feature(enable = "avx2")]
unsafe fn store_wide<const W: usize>(at: *mut i32, low: __m256i, high: __m256i) {
    let first = _mm256_permute2x128_si256::<0x20>(low, high);
    match W {
        16 => unsafe {
            _mm256_storeu_si256(at.cast(), first);
            let second = _mm256_permute2x128_si256::<0x31>(low, high);
            _mm256_storeu_si256(at.wrapping_add(8).cast(), second);
        },
        8 => unsafe { _mm256_storeu_si256(at.cast(), first) },
        4 => unsafe { _mm_storeu_si128(at.cast(), _mm256_castsi256_si128(low)) },
        2 => unsafe { _mm_storel_epi64(at.cast(), _mm256_castsi256_si128(low)) },
        _ => unsafe { at.write(_mm256_cvtsi256_si32(low)) },
    }
}

#[target_feature(enable = "avx2")]
unsafe fn block<E: Element>(source: Source<'_>, [x, y]: [&[i32]; 2], out: Out<E>) {
    let narrow = out.depth.bits() == 8;
    match (x.len().max(y.len()), narrow) {
        (0, _) => {
            for row in 0..out.height {
                unsafe { filter::<E, 0, false>(source.row(row), [x, y], out.row(row)) };
            }
        }
        (4, false) => unsafe { filter::<E, 4, false>(source, [x, y], out) },
        (4, true) => unsafe { filter::<E, 4, true>(source, [x, y], out) },
        (_, false) => unsafe { filter::<E, 8, false>(source, [x, y], out) },
        (_, true) => unsafe { filter::<E, 8, true>(source, [x, y], out) },
    }
}

/// Filters a block in columns of 16, 8, 4, 2 and 1 samples, each from the first row to the last,
/// with `N` taps in every direction that has a filter, or copies it when `N` is 0. `NARROW` is for samples of 8 bits.
#[target_feature(enable = "avx2")]
unsafe fn filter<E: Element, const N: usize, const NARROW: bool>(
    source: Source<'_>,
    filters: [&[i32]; 2],
    out: Out<E>,
) {
    let filters = filters.map(|filter| <&[i32; N]>::try_from(filter).ok());
    let whole = out.width & !15;
    for x in (0..whole).step_by(16) {
        unsafe { column::<E, 16, N, NARROW>(source, filters, out, x) };
    }
    let mut x = whole;
    if out.width & 8 != 0 {
        unsafe { column::<E, 8, N, NARROW>(source, filters, out, x) };
        x += 8;
    }
    if out.width & 4 != 0 {
        unsafe { column::<E, 4, N, NARROW>(source, filters, out, x) };
        x += 4;
    }
    if out.width & 2 != 0 {
        unsafe { column::<E, 2, N, NARROW>(source, filters, out, x) };
        x += 2;
    }
    if out.width & 1 != 0 {
        unsafe { column::<E, 1, N, NARROW>(source, filters, out, x) };
    }
}

#[target_feature(enable = "avx2")]
unsafe fn column<E: Element, const W: usize, const N: usize, const NARROW: bool>(
    source: Source<'_>,
    filters: [Option<&[i32; N]>; 2],
    out: Out<E>,
    x: usize,
) {
    if N == 0 {
        return unsafe { copy::<E, W>(source, out, x) };
    }
    match filters {
        [Some(x_filter), Some(y_filter)] => unsafe {
            both::<E, W, N, NARROW>(source, [x_filter, y_filter], out, x);
        },
        [Some(filter), None] => unsafe { one::<E, W, N, NARROW>(source, filter, 1, out, x) },
        [None, Some(filter)] => unsafe {
            one::<E, W, N, NARROW>(source, filter, source.stride, out, x);
        },
        [None, None] => {}
    }
}

/// Uses samples as they are, or as predictors.
#[inline]
#[target_feature(enable = "avx2")]
unsafe fn copy<E: Element, const W: usize>(source: Source<'_>, out: Out<E>, x: usize) {
    let count = _mm_cvtsi32_si128(i32::from(out.shift()));
    for y in 0..out.height {
        let samples = unsafe { load::<W>(source.at(y, x)) };
        match E::KIND {
            Kind::Samples => unsafe { store::<W>(out.at(y, x).cast(), samples) },
            _ => unsafe { out.words::<W>(y, x, _mm256_sll_epi16(samples, count)) },
        }
    }
}

/// Repeats every tap in all the words of a vector.
#[inline]
#[target_feature(enable = "avx2")]
fn repeat<const N: usize>(filter: &[i32; N]) -> [__m256i; N] {
    let mut taps = [_mm256_setzero_si256(); N];
    for (tap, &value) in taps.iter_mut().zip(filter) {
        *tap = _mm256_set1_epi16(value as i16);
    }
    taps
}

/// The sums of `N` samples, `step` apart, times their taps. For samples of 8 bits every sum lies
/// between -24 * 255 and 88 * 255 and so survives the wrapping of partial sums.
#[inline]
#[target_feature(enable = "avx2")]
unsafe fn narrow_sums<const W: usize, const N: usize>(
    at: *const u16,
    step: usize,
    taps: &[__m256i; N],
) -> __m256i {
    let mut sum = _mm256_setzero_si256();
    for (index, &tap) in taps.iter().enumerate() {
        let samples = unsafe { load::<W>(at.wrapping_add(index * step)) };
        sum = _mm256_add_epi16(sum, _mm256_mullo_epi16(samples, tap));
    }
    sum
}

/// The sums of `N` samples, `step` apart, times their taps, interleaved by 128-bit lane.
#[inline]
#[target_feature(enable = "avx2")]
unsafe fn wide_sums<const W: usize, const N: usize>(
    at: *const u16,
    step: usize,
    taps: &[__m256i; N],
) -> [__m256i; 2] {
    let mut sums = [_mm256_setzero_si256(); 2];
    for (index, pair) in taps.chunks_exact(2).enumerate() {
        let [a, b] = [0, 1].map(|tap| (2 * index + tap) * step);
        let (a, b) = unsafe { (load::<W>(at.wrapping_add(a)), load::<W>(at.wrapping_add(b))) };
        add_pair(&mut sums, interleave(a, b), pair);
    }
    sums
}

#[inline]
#[target_feature(enable = "avx2")]
fn interleave(a: __m256i, b: __m256i) -> [__m256i; 2] {
    [_mm256_unpacklo_epi16(a, b), _mm256_unpackhi_epi16(a, b)]
}

/// Adds two interleaved rows times their two taps.
#[inline]
#[target_feature(enable = "avx2")]
fn add_pair(sums: &mut [__m256i; 2], rows: [__m256i; 2], taps: &[__m256i]) {
    if let [a, b] = *taps {
        let taps = _mm256_unpacklo_epi16(a, b);
        for (sum, row) in sums.iter_mut().zip(rows) {
            *sum = _mm256_add_epi32(*sum, _mm256_madd_epi16(row, taps));
        }
    }
}

/// Filters a column in one direction, over samples that are `step` apart.
#[inline]
#[target_feature(enable = "avx2")]
unsafe fn one<E: Element, const W: usize, const N: usize, const NARROW: bool>(
    source: Source<'_>,
    filter: &[i32; N],
    step: usize,
    out: Out<E>,
    x: usize,
) {
    let taps = repeat(filter);
    for y in 0..out.height {
        let at = source.at(y, x);
        if NARROW {
            unsafe { out.words::<W>(y, x, narrow_sums::<W, N>(at, step, &taps)) };
        } else {
            let sums = unsafe { wide_sums::<W, N>(at, step, &taps) };
            unsafe { out.sums::<W>(y, x, sums, out.depth.bits() - 8) };
        }
    }
}

/// Filters a column across and then down, up to `BAND` output rows at a time. Every two adjacent
/// rows of the first stage are interleaved once and serve all the output rows that need them.
#[inline]
#[target_feature(enable = "avx2")]
unsafe fn both<E: Element, const W: usize, const N: usize, const NARROW: bool>(
    source: Source<'_>,
    [x_filter, y_filter]: [&[i32; N]; 2],
    out: Out<E>,
    x: usize,
) {
    let (x_taps, y_taps) = (repeat(x_filter), repeat(y_filter));
    let count = _mm_cvtsi32_si128(i32::from(out.depth.bits() - 8));
    let line = |row: usize| {
        let at = source.at(row, x);
        if NARROW {
            unsafe { narrow_sums::<W, N>(at, 1, &x_taps) }
        } else {
            let [low, high] = unsafe { wide_sums::<W, N>(at, 1, &x_taps) };
            _mm256_packs_epi32(_mm256_sra_epi32(low, count), _mm256_sra_epi32(high, count))
        }
    };
    let mut held: Held = [const { MaybeUninit::uninit() }; HELD];
    let mut last = line(0);
    let mut ready = 0;
    for start in (0..out.height).step_by(BAND) {
        if start > 0 {
            ready = N - 2;
            held.copy_within(BAND..BAND + ready, 0);
        }
        let rows = BAND.min(out.height - start);
        let Some(pairs) = held.get_mut(..rows + N - 2) else {
            return;
        };
        for (index, pair) in pairs.iter_mut().enumerate().skip(ready) {
            let next = line(start + index + 1);
            pair.write(interleave(last, next));
            last = next;
        }
        for (y, pairs) in pairs.windows(N - 1).enumerate() {
            let mut sums = [_mm256_setzero_si256(); 2];
            for (rows, taps) in pairs.iter().step_by(2).zip(y_taps.chunks_exact(2)) {
                add_pair(&mut sums, unsafe { rows.assume_init() }, taps);
            }
            unsafe { out.sums::<W>(start + y, x, sums, 6) };
        }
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
