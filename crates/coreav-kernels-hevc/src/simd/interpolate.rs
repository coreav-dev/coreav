use super::Avx2;
use crate::{BitDepth, Error, Rect, RectMut, Sample, domain::check_rectangle};
use core::arch::x86_64::*;
use core::mem::MaybeUninit;

/// The bytes that one prefetch asks for.
const LINE: usize = 64;

const WIDTH: usize = 64;
const TAPS: usize = 8;
const BAND: usize = 32;

/// The interleaved rows of the first stage that one band of output rows needs.
const HELD: usize = BAND + TAPS - 2;
type Held = [MaybeUninit<[__m256i; 2]>; HELD];

pub(crate) const BLOCK_SCRATCH_BYTES: usize =
    core::mem::size_of::<Held>() + 2 * core::mem::size_of::<[__m256i; TAPS]>();

pub(crate) enum Block<'a, S> {
    Predictor(RectMut<'a, i32>),
    Samples(RectMut<'a, S>),
    /// Predictors less `BIAS`, for a later `Second`.
    First(RectMut<'a, i16>),
    /// The rounded average with the predictors that `First` stored.
    Second(RectMut<'a, S>, Rect<'a, i16>),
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
pub(crate) struct Source<'a, S> {
    data: &'a [S],
    stride: usize,
    width: usize,
    rows: usize,
}

impl<'a, S: Sample> Source<'a, S> {
    #[inline]
    pub(crate) fn new(
        data: &'a [S],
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
    fn at(self, y: usize, x: usize) -> *const S {
        self.data.as_ptr().wrapping_add(y * self.stride + x)
    }

    #[inline]
    fn iter(self) -> impl Iterator<Item = &'a [S]> {
        self.data
            .chunks(self.stride)
            .take(self.rows)
            .filter_map(move |row| row.get(..self.width))
    }
}

impl Avx2 {
    /// Reports whether any sample is above the bit depth's maximum.
    pub(crate) fn exceeds<S: Sample>(self, source: Source<'_, S>, depth: BitDepth) -> bool {
        S::BITS != 8 && unsafe { exceeds(source, depth.max_sample()) }
    }

    /// Asks for the cache lines of a block before filtering starts to wait for them one by one.
    #[inline(always)]
    pub(crate) fn prefetch<S: Sample>(self, source: Source<'_, S>) {
        let last = source.width - 1;
        for y in 0..source.rows {
            let mut x = 0;
            while x < last {
                unsafe { _mm_prefetch::<_MM_HINT_T0>(source.at(y, x).cast()) };
                x += LINE / size_of::<S>();
            }
            unsafe { _mm_prefetch::<_MM_HINT_T0>(source.at(y, last).cast()) };
        }
    }

    /// Filters source samples that fit `depth`.
    pub(crate) fn interpolate_block<S: Sample>(
        self,
        source: Source<'_, S>,
        x_filter: &[i32],
        y_filter: &[i32],
        depth: BitDepth,
        output: Block<'_, S>,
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
                let out = Out::new(output, depth).cast::<Rounded<S>>();
                out.prefetch();
                unsafe { block(source, filters, out) };
            }
            Block::First(output) => unsafe { block(source, filters, Out::new(output, depth)) },
            Block::Second(output, first) => {
                let out = Out {
                    first: first.data.as_ptr(),
                    first_stride: first.stride,
                    ..Out::new(output, depth).cast::<Averaged<S>>()
                };
                out.prefetch();
                unsafe { block(source, filters, out) };
            }
        }
        Ok(())
    }
}

#[target_feature(enable = "avx2")]
unsafe fn exceeds<S: Sample>(source: Source<'_, S>, maximum: u16) -> bool {
    let mut wide = _mm256_setzero_si256();
    let mut narrow = _mm_setzero_si128();
    let mut tail = 0;
    for row in source.iter() {
        let mut groups = row.chunks_exact(16);
        for group in groups.by_ref() {
            let samples = unsafe { load::<S, 16>(group.as_ptr()) };
            wide = _mm256_max_epu16(wide, samples);
        }
        let mut rest = groups.remainder().chunks_exact(8);
        for group in rest.by_ref() {
            let samples = unsafe { load::<S, 8>(group.as_ptr()) };
            narrow = _mm_max_epu16(narrow, _mm256_castsi256_si128(samples));
        }
        tail = rest
            .remainder()
            .iter()
            .fold(tail, |peak, &sample| peak.max(sample.widen()));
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
    /// How an element of sixteen bits or less is stored.
    type Stored: Sample;
}

impl Element for i32 {
    const KIND: Kind = Kind::Predictor;
    type Stored = u16;
}

/// A sample that rounds one predictor.
#[derive(Clone, Copy)]
#[repr(transparent)]
struct Rounded<S>(S);

impl<S: Sample> Element for Rounded<S> {
    const KIND: Kind = Kind::Samples;
    type Stored = S;
}

impl Element for i16 {
    const KIND: Kind = Kind::First;
    type Stored = u16;
}

/// A sample that averages two predictors.
#[derive(Clone, Copy)]
#[repr(transparent)]
struct Averaged<S>(S);

impl<S: Sample> Element for Averaged<S> {
    const KIND: Kind = Kind::Second;
    type Stored = S;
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

impl<E> Out<E> {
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

    /// The same elements under a type of the same layout.
    fn cast<T>(self) -> Out<T> {
        Out {
            data: self.data.cast(),
            stride: self.stride,
            width: self.width,
            height: self.height,
            depth: self.depth,
            first: self.first,
            first_stride: self.first_stride,
        }
    }
}

impl<E: Element> Out<E> {
    /// Asks for the cache lines of the output before the filter writes them.
    #[inline(always)]
    fn prefetch(self) {
        let last = self.width - 1;
        for y in 0..self.height {
            let mut x = 0;
            while x < last {
                unsafe { _mm_prefetch::<_MM_HINT_T0>(self.at(y, x).cast()) };
                x += LINE / size_of::<E>();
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
        let first = unsafe { load::<u16, W>(first.cast()) };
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
                unsafe { store::<E::Stored, W>(at.cast(), samples) };
            }
            Kind::First => unsafe { store::<E::Stored, W>(at.cast(), biased) },
            Kind::Second => unsafe {
                store::<E::Stored, W>(at.cast(), self.average::<W>(y, x, biased))
            },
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
                unsafe { store::<E::Stored, W>(at.cast(), samples) };
            }
            Kind::First | Kind::Second => {
                let [low, high] = offset(low, high, -(BIAS << shift), shift);
                let biased = _mm256_packs_epi32(low, high);
                let values = match E::KIND {
                    Kind::Second => unsafe { self.average::<W>(y, x, biased) },
                    _ => biased,
                };
                unsafe { store::<E::Stored, W>(at.cast(), values) };
            }
        }
    }
}

/// Loads `W` samples into the words at the low end of a vector.
#[inline]
#[target_feature(enable = "avx2")]
pub(super) unsafe fn load<S: Sample, const W: usize>(at: *const S) -> __m256i {
    if S::BITS == 8 {
        let bytes = match W {
            16 => return _mm256_cvtepu8_epi16(unsafe { _mm_loadu_si128(at.cast()) }),
            8 => unsafe { _mm_loadl_epi64(at.cast()) },
            4 => _mm_cvtsi32_si128(unsafe { at.cast::<i32>().read_unaligned() }),
            2 => _mm_cvtsi32_si128(i32::from(unsafe { at.cast::<u16>().read_unaligned() })),
            _ => _mm_cvtsi32_si128(i32::from(unsafe { at.read() }.widen())),
        };
        return _mm256_castsi128_si256(_mm_cvtepu8_epi16(bytes));
    }
    let words = match W {
        16 => return unsafe { _mm256_loadu_si256(at.cast()) },
        8 => unsafe { _mm_loadu_si128(at.cast()) },
        4 => unsafe { _mm_loadl_epi64(at.cast()) },
        2 => _mm_cvtsi32_si128(unsafe { at.cast::<i32>().read_unaligned() }),
        _ => _mm_cvtsi32_si128(i32::from(unsafe { at.read() }.widen())),
    };
    _mm256_castsi128_si256(words)
}

/// Stores the `W` words at the low end of a vector as samples, which must hold their values.
#[inline]
#[target_feature(enable = "avx2")]
pub(super) unsafe fn store<S: Sample, const W: usize>(at: *mut S, values: __m256i) {
    let words = _mm256_castsi256_si128(values);
    if S::BITS == 8 {
        let high = match W {
            16 => _mm256_extracti128_si256::<1>(values),
            _ => words,
        };
        let bytes = _mm_packus_epi16(words, high);
        return match W {
            16 => unsafe { _mm_storeu_si128(at.cast(), bytes) },
            8 => unsafe { _mm_storel_epi64(at.cast(), bytes) },
            4 => unsafe { at.cast::<i32>().write_unaligned(_mm_cvtsi128_si32(bytes)) },
            2 => unsafe {
                at.cast::<u16>()
                    .write_unaligned(_mm_cvtsi128_si32(bytes) as u16)
            },
            _ => unsafe { at.write(S::narrow(_mm_cvtsi128_si32(words) as u16)) },
        };
    }
    match W {
        16 => unsafe { _mm256_storeu_si256(at.cast(), values) },
        8 => unsafe { _mm_storeu_si128(at.cast(), words) },
        4 => unsafe { _mm_storel_epi64(at.cast(), words) },
        2 => unsafe { at.cast::<i32>().write_unaligned(_mm_cvtsi128_si32(words)) },
        _ => unsafe { at.write(S::narrow(_mm_cvtsi128_si32(words) as u16)) },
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
unsafe fn block<S: Sample, E: Element>(source: Source<'_, S>, [x, y]: [&[i32]; 2], out: Out<E>) {
    let narrow = S::BITS == 8 || out.depth.bits() == 8;
    match (x.len().max(y.len()), narrow) {
        (0, _) => unsafe { copy(source, out) },
        (4, false) => unsafe { filter::<S, E, 4, false>(source, [x, y], out) },
        (4, true) => unsafe { filter::<S, E, 4, true>(source, [x, y], out) },
        (_, false) => unsafe { filter::<S, E, 8, false>(source, [x, y], out) },
        (_, true) => unsafe { filter::<S, E, 8, true>(source, [x, y], out) },
    }
}

/// Filters a block in columns of 16, 8, 4, 2 and 1 samples, each from the first row to the last,
/// with `N` taps in every direction that has a filter, or copies it when `N` is 0. `NARROW` is for samples of 8 bits.
#[target_feature(enable = "avx2")]
unsafe fn filter<S: Sample, E: Element, const N: usize, const NARROW: bool>(
    source: Source<'_, S>,
    filters: [&[i32]; 2],
    out: Out<E>,
) {
    let filters = filters.map(|filter| <&[i32; N]>::try_from(filter).ok());
    let whole = out.width & !15;
    for x in (0..whole).step_by(16) {
        unsafe { column::<S, E, 16, N, NARROW>(source, filters, out, x) };
    }
    let mut x = whole;
    if out.width & 8 != 0 {
        unsafe { column::<S, E, 8, N, NARROW>(source, filters, out, x) };
        x += 8;
    }
    if out.width & 4 != 0 {
        unsafe { column::<S, E, 4, N, NARROW>(source, filters, out, x) };
        x += 4;
    }
    if out.width & 2 != 0 {
        unsafe { column::<S, E, 2, N, NARROW>(source, filters, out, x) };
        x += 2;
    }
    if out.width & 1 != 0 {
        unsafe { column::<S, E, 1, N, NARROW>(source, filters, out, x) };
    }
}

#[target_feature(enable = "avx2")]
unsafe fn column<S: Sample, E: Element, const W: usize, const N: usize, const NARROW: bool>(
    source: Source<'_, S>,
    filters: [Option<&[i32; N]>; 2],
    out: Out<E>,
    x: usize,
) {
    match filters {
        [Some(x_filter), Some(y_filter)] => unsafe {
            both::<S, E, W, N, NARROW>(source, [x_filter, y_filter], out, x);
        },
        [Some(filter), None] => unsafe { one::<S, E, W, N, NARROW>(source, filter, 1, out, x) },
        [None, Some(filter)] => unsafe {
            one::<S, E, W, N, NARROW>(source, filter, source.stride, out, x);
        },
        [None, None] => {}
    }
}

/// Uses samples as they are, or as predictors, one row after the other.
#[target_feature(enable = "avx2")]
unsafe fn copy<S: Sample, E: Element>(source: Source<'_, S>, out: Out<E>) {
    if matches!(E::KIND, Kind::Samples) {
        return unsafe { copy_samples(source, out) };
    }
    for y in 0..out.height {
        let mut x = 0;
        while x + 16 <= out.width {
            unsafe { copy_part::<S, E, 16>(source, out, y, x) };
            x += 16;
        }
        if out.width & 8 != 0 {
            unsafe { copy_part::<S, E, 8>(source, out, y, x) };
            x += 8;
        }
        if out.width & 4 != 0 {
            unsafe { copy_part::<S, E, 4>(source, out, y, x) };
            x += 4;
        }
        if out.width & 2 != 0 {
            unsafe { copy_part::<S, E, 2>(source, out, y, x) };
            x += 2;
        }
        if out.width & 1 != 0 {
            unsafe { copy_part::<S, E, 1>(source, out, y, x) };
        }
    }
}

#[inline]
#[target_feature(enable = "avx2")]
unsafe fn copy_part<S: Sample, E: Element, const W: usize>(
    source: Source<'_, S>,
    out: Out<E>,
    y: usize,
    x: usize,
) {
    let count = _mm_cvtsi32_si128(i32::from(out.shift()));
    let samples = unsafe { load::<S, W>(source.at(y, x)) };
    unsafe { out.words::<W>(y, x, _mm256_sll_epi16(samples, count)) };
}

/// Copies rows of samples. The last part of a row overlaps the part before it.
#[inline]
#[target_feature(enable = "avx2")]
unsafe fn copy_samples<S: Sample, E: Element>(source: Source<'_, S>, out: Out<E>) {
    let bytes = out.width * size_of::<S>();
    let rows = (0..out.height).map(|y| {
        let from: *const u8 = source.at(y, 0).cast();
        let to: *mut u8 = out.at(y, 0).cast();
        (from, to)
    });
    if bytes >= 32 {
        for (from, to) in rows {
            let mut x = 0;
            while x < bytes {
                let at = x.min(bytes - 32);
                unsafe {
                    let part = _mm256_loadu_si256(from.wrapping_add(at).cast());
                    _mm256_storeu_si256(to.wrapping_add(at).cast(), part);
                }
                x += 32;
            }
        }
    } else if bytes >= 16 {
        for (from, to) in rows {
            unsafe { copy_ends::<__m128i>(from, to, bytes) };
        }
    } else if bytes >= 8 {
        for (from, to) in rows {
            unsafe { copy_ends::<u64>(from, to, bytes) };
        }
    } else if bytes >= 4 {
        for (from, to) in rows {
            unsafe { copy_ends::<u32>(from, to, bytes) };
        }
    } else if bytes >= 2 {
        for (from, to) in rows {
            unsafe { copy_ends::<u16>(from, to, bytes) };
        }
    } else {
        for (from, to) in rows {
            unsafe { copy_ends::<u8>(from, to, bytes) };
        }
    }
}

/// Copies `bytes` bytes, at least one `T` and at most two, as the first and the last `T`.
#[inline]
#[target_feature(enable = "avx2")]
unsafe fn copy_ends<T: Copy>(from: *const u8, to: *mut u8, bytes: usize) {
    let last = bytes - size_of::<T>();
    unsafe {
        let ends: [T; 2] = [0, last].map(|at| from.wrapping_add(at).cast::<T>().read_unaligned());
        to.cast::<T>().write_unaligned(ends[0]);
        to.wrapping_add(last).cast::<T>().write_unaligned(ends[1]);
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
unsafe fn narrow_sums<S: Sample, const W: usize, const N: usize>(
    at: *const S,
    step: usize,
    taps: &[__m256i; N],
) -> __m256i {
    let mut sum = _mm256_setzero_si256();
    for (index, &tap) in taps.iter().enumerate() {
        let samples = unsafe { load::<S, W>(at.wrapping_add(index * step)) };
        sum = _mm256_add_epi16(sum, _mm256_mullo_epi16(samples, tap));
    }
    sum
}

/// Repeats every two adjacent taps in all the byte pairs of a vector.
#[inline]
#[target_feature(enable = "avx2")]
fn byte_pairs<const N: usize>(filter: &[i32; N]) -> [__m256i; TAPS / 2] {
    let mut pairs = [_mm256_setzero_si256(); TAPS / 2];
    for (pair, taps) in pairs.iter_mut().zip(filter.chunks_exact(2)) {
        if let [a, b] = *taps {
            *pair = _mm256_set1_epi16(i16::from_le_bytes([a as u8, b as u8]));
        }
    }
    pairs
}

/// For every pair of taps, the shuffle that gathers the two bytes that each of `W` outputs
/// multiplies, from the bytes that `row_bytes` loads.
#[expect(clippy::indexing_slicing, reason = "compile-time table construction")]
const fn gather<const W: usize, const N: usize>() -> [[u8; 32]; TAPS / 2] {
    let half = half::<W, N>();
    let second = (W + N).saturating_sub(1 + half);
    let mut masks = [[0x80; 32]; TAPS / 2];
    let mut pair = 0;
    while pair < N / 2 {
        let mut output = 0;
        while output < W {
            let mut side = 0;
            while side < 2 {
                let byte = output + 2 * pair + side;
                let at = if W == 16 {
                    if output < 8 { byte } else { byte - second }
                } else if byte < half {
                    byte
                } else {
                    byte - second + half
                };
                masks[pair][2 * output + side] = at as u8;
                side += 1;
            }
            output += 1;
        }
        pair += 1;
    }
    masks
}

/// How many bytes each of the two loads of `row_bytes` takes.
const fn half<const W: usize, const N: usize>() -> usize {
    match W + N - 1 {
        17.. => 16,
        9..=16 => 8,
        _ => 4,
    }
}

struct Gather<const W: usize, const N: usize>;

impl<const W: usize, const N: usize> Gather<W, N> {
    const MASKS: [[u8; 32]; TAPS / 2] = gather::<W, N>();
}

/// Loads the `W + N - 1` bytes at `at` in two overlapping halves and no byte beyond them.
#[inline]
#[target_feature(enable = "avx2")]
unsafe fn row_bytes<const W: usize, const N: usize>(at: *const u8) -> __m256i {
    let half = half::<W, N>();
    let end = at.wrapping_add((W + N).saturating_sub(1 + half));
    match half {
        16 => unsafe {
            let first = _mm256_castsi128_si256(_mm_loadu_si128(at.cast()));
            _mm256_inserti128_si256::<1>(first, _mm_loadu_si128(end.cast()))
        },
        8 => unsafe {
            let first = _mm_loadl_epi64(at.cast());
            let bytes = _mm_unpacklo_epi64(first, _mm_loadl_epi64(end.cast()));
            _mm256_castsi128_si256(bytes)
        },
        _ => unsafe {
            let first = _mm_cvtsi32_si128(at.cast::<i32>().read_unaligned());
            let second = _mm_cvtsi32_si128(end.cast::<i32>().read_unaligned());
            _mm256_castsi128_si256(_mm_unpacklo_epi32(first, second))
        },
    }
}

/// `narrow_sums` across a row of bytes. The sum of two products lies between -11 * 255 and
/// 58 * 255 for the taps of H.265, so it never saturates.
#[inline]
#[target_feature(enable = "avx2")]
unsafe fn across_bytes<const W: usize, const N: usize>(
    at: *const u8,
    pairs: &[__m256i; TAPS / 2],
) -> __m256i {
    let bytes = unsafe { row_bytes::<W, N>(at) };
    let mut sum = _mm256_setzero_si256();
    for (mask, &taps) in Gather::<W, N>::MASKS.iter().zip(pairs).take(N / 2) {
        let mask = unsafe { _mm256_loadu_si256(mask.as_ptr().cast()) };
        sum = _mm256_add_epi16(
            sum,
            _mm256_maddubs_epi16(_mm256_shuffle_epi8(bytes, mask), taps),
        );
    }
    sum
}

/// Loads `W` bytes into the low end of a vector.
#[inline]
#[target_feature(enable = "avx2")]
unsafe fn load_bytes<const W: usize>(at: *const u8) -> __m128i {
    match W {
        16 => unsafe { _mm_loadu_si128(at.cast()) },
        8 => unsafe { _mm_loadl_epi64(at.cast()) },
        _ => _mm_cvtsi32_si128(unsafe { at.cast::<i32>().read_unaligned() }),
    }
}

/// Filters a column of bytes down. Every two adjacent rows are interleaved once and serve all
/// the output rows that need them.
#[inline]
#[target_feature(enable = "avx2")]
unsafe fn down_bytes<S: Sample, E: Element, const W: usize, const N: usize>(
    source: Source<'_, S>,
    filter: &[i32; N],
    out: Out<E>,
    x: usize,
) {
    let taps = byte_pairs(filter);
    let row = |y: usize| unsafe { load_bytes::<W>(source.at(y, x).cast()) };
    let mut last = row(0);
    let mut held = [_mm256_setzero_si256(); TAPS - 1];
    for y in 0..out.height + N - 2 {
        let next = row(y + 1);
        let low = _mm256_castsi128_si256(_mm_unpacklo_epi8(last, next));
        let pair = match W {
            16 => _mm256_inserti128_si256::<1>(low, _mm_unpackhi_epi8(last, next)),
            _ => low,
        };
        last = next;
        let [_, a, b, c, d, e, f] = held;
        held = [a, b, c, d, e, f, pair];
        let Some(y) = y.checked_sub(N - 2) else {
            continue;
        };
        let mut sum = _mm256_setzero_si256();
        for (&rows, &taps) in held.iter().skip(TAPS - N).step_by(2).zip(&taps) {
            sum = _mm256_add_epi16(sum, _mm256_maddubs_epi16(rows, taps));
        }
        unsafe { out.words::<W>(y, x, sum) };
    }
}

/// The sums of `N` samples, `step` apart, times their taps, interleaved by 128-bit lane.
#[inline]
#[target_feature(enable = "avx2")]
unsafe fn wide_sums<S: Sample, const W: usize, const N: usize>(
    at: *const S,
    step: usize,
    taps: &[__m256i; N],
) -> [__m256i; 2] {
    let mut sums = [_mm256_setzero_si256(); 2];
    for (index, pair) in taps.chunks_exact(2).enumerate() {
        let [a, b] = [0, 1].map(|tap| (2 * index + tap) * step);
        let (a, b) = unsafe {
            (
                load::<S, W>(at.wrapping_add(a)),
                load::<S, W>(at.wrapping_add(b)),
            )
        };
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
unsafe fn one<S: Sample, E: Element, const W: usize, const N: usize, const NARROW: bool>(
    source: Source<'_, S>,
    filter: &[i32; N],
    step: usize,
    out: Out<E>,
    x: usize,
) {
    if S::BITS == 8 && W >= 4 {
        if step != 1 {
            return unsafe { down_bytes::<S, E, W, N>(source, filter, out, x) };
        }
        let pairs = byte_pairs(filter);
        for y in 0..out.height {
            let at = source.at(y, x).cast();
            unsafe { out.words::<W>(y, x, across_bytes::<W, N>(at, &pairs)) };
        }
        return;
    }
    let taps = repeat(filter);
    for y in 0..out.height {
        let at = source.at(y, x);
        if NARROW {
            unsafe { out.words::<W>(y, x, narrow_sums::<S, W, N>(at, step, &taps)) };
        } else {
            let sums = unsafe { wide_sums::<S, W, N>(at, step, &taps) };
            unsafe { out.sums::<W>(y, x, sums, out.depth.bits() - 8) };
        }
    }
}

/// Filters a column across and then down, up to `BAND` output rows at a time. Every two adjacent
/// rows of the first stage are interleaved once and serve all the output rows that need them.
#[inline]
#[target_feature(enable = "avx2")]
unsafe fn both<S: Sample, E: Element, const W: usize, const N: usize, const NARROW: bool>(
    source: Source<'_, S>,
    [x_filter, y_filter]: [&[i32; N]; 2],
    out: Out<E>,
    x: usize,
) {
    let (x_taps, y_taps) = (repeat(x_filter), repeat(y_filter));
    let x_pairs = byte_pairs(x_filter);
    let count = _mm_cvtsi32_si128(i32::from(out.depth.bits() - 8));
    let line = |row: usize| {
        let at = source.at(row, x);
        if S::BITS == 8 && W >= 4 {
            unsafe { across_bytes::<W, N>(at.cast(), &x_pairs) }
        } else if NARROW {
            unsafe { narrow_sums::<S, W, N>(at, 1, &x_taps) }
        } else {
            let [low, high] = unsafe { wide_sums::<S, W, N>(at, 1, &x_taps) };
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
    let samples = [0u8; 5 * 20 + 9];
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
