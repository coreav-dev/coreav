use crate::{BitDepth, Component, Error, Rect, RectMut, Sample, domain::check_rectangle};

static LUMA_FILTERS: [[i32; 8]; 3] = [
    [-1, 4, -10, 58, 17, -5, 1, 0],
    [-1, 4, -11, 40, 40, -11, 4, -1],
    [0, 1, -5, 17, 58, -10, 4, -1],
];
static CHROMA_FILTERS: [[i32; 4]; 7] = [
    [-2, 58, 10, -2],
    [-4, 54, 16, -2],
    [-6, 46, 28, -4],
    [-4, 36, 36, -4],
    [-4, 28, 46, -6],
    [-2, 16, 54, -4],
    [-2, 10, 58, -2],
];

/// A checked full coded reference component, without cropped or extended borders.
#[derive(Clone, Copy, Debug)]
pub struct RefPlane<'a, S> {
    data: &'a [S],
    stride: usize,
    width: usize,
    height: usize,
    checked: Option<BitDepth>,
    #[cfg(hevc_thread_diagnostics)]
    read_observer: Option<fn(usize, usize)>,
}

impl<'a, S: Sample> RefPlane<'a, S> {
    /// Checks positive dimensions up to i32::MAX, stride and the last active sample.
    /// Sample depth is checked only over the interpolation support at invocation.
    pub fn new(data: &'a [S], stride: usize, width: usize, height: usize) -> Result<Self, Error> {
        Self::prefix(data, stride, width, height, height)
    }

    #[doc(hidden)]
    #[inline]
    pub fn prefix(
        data: &'a [S],
        stride: usize,
        width: usize,
        height: usize,
        rows: usize,
    ) -> Result<Self, Error> {
        if height > i32::MAX as usize {
            return Err(Error::Buffer);
        }
        if rows > height {
            return Err(Error::Rectangle);
        }
        check_rectangle(data.len(), stride, width, rows)?;
        Ok(Self {
            data,
            stride,
            width,
            height,
            checked: None,
            #[cfg(hevc_thread_diagnostics)]
            read_observer: None,
        })
    }

    /// States that every sample was already checked against `depth`, so interpolation at that
    /// depth does not check its support again.
    ///
    /// A false statement gives wrong samples, never an access outside the plane.
    #[doc(hidden)]
    pub fn checked_for(mut self, depth: BitDepth) -> Self {
        self.checked = Some(depth);
        self
    }

    fn fits(&self, depth: BitDepth) -> bool {
        self.checked == Some(depth)
    }

    #[cfg(hevc_thread_diagnostics)]
    #[doc(hidden)]
    pub fn diagnostic_reads(mut self, observer: fn(usize, usize)) -> Self {
        self.read_observer = Some(observer);
        self
    }
}

/// A resolved signed motion vector, without reference-list or candidate syntax.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct MotionVector {
    /// Horizontal quarter-luma or eighth-chroma displacement.
    pub x: i16,
    /// Vertical quarter-luma or eighth-chroma displacement.
    pub y: i16,
}

/// Resolved Main/Main10 interpolation controls for one reference list and component.
#[derive(Clone, Copy, Debug)]
pub struct InterPrediction {
    /// Component sample depth.
    pub depth: BitDepth,
    /// Luma or 4:2:0 chroma interpolation rules.
    pub component: Component,
    /// Coded destination origin in full component samples, not cropped coordinates.
    pub x: usize,
    /// Coded destination origin in full component samples, not cropped coordinates.
    pub y: usize,
    /// Quarter-luma or eighth-chroma displacement; equal numerically for 4:2:0.
    pub motion: MotionVector,
}

#[doc(hidden)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct InterSupport {
    start: [i64; 2],
    phase: [i16; 2],
    first: [usize; 2],
    last: [usize; 2],
}

impl InterSupport {
    pub fn rows(self) -> core::ops::RangeInclusive<usize> {
        self.first[1]..=self.last[1]
    }

    /// The horizontal and vertical filters; no coefficients at a full-sample position.
    #[inline]
    fn filters(&self, component: Component) -> Result<[&'static [i32]; 2], Error> {
        let [x, y] = self.phase.map(|phase| match phase {
            0 => Ok(&[][..]),
            _ => coefficients(component, phase),
        });
        Ok([x?, y?])
    }
}

impl InterPrediction {
    /// The last reference row that a block of `height` rows reads.
    #[doc(hidden)]
    pub fn last_row(self, reference_height: usize, height: usize) -> usize {
        let (bits, reach) = match self.component {
            Component::Luma => (2, 4),
            Component::Chroma => (3, 2),
        };
        let below = if self.motion.y & ((1 << bits) - 1) == 0 {
            0
        } else {
            reach
        };
        let last = self.y as i64 + i64::from(self.motion.y >> bits) + height as i64 - 1 + below;
        last.min(reference_height as i64 - 1).max(0) as usize
    }

    #[doc(hidden)]
    #[inline]
    pub fn support(
        self,
        reference_width: usize,
        reference_height: usize,
        width: usize,
        height: usize,
    ) -> Result<InterSupport, Error> {
        if self.x > i32::MAX as usize
            || self.y > i32::MAX as usize
            || reference_width == 0
            || reference_height == 0
            || reference_width > i32::MAX as usize
            || reference_height > i32::MAX as usize
        {
            return Err(Error::Buffer);
        }
        let (bits, first_tap, taps, limit) = match self.component {
            Component::Luma => (2, -3_i64, 8_i64, 64),
            Component::Chroma => (3, -1_i64, 4_i64, 32),
        };
        if width == 0 || height == 0 || width > limit || height > limit {
            return Err(Error::Rectangle);
        }
        let axis = |origin: usize, motion: i16, output: usize, reference: usize| {
            let phase = motion & ((1 << bits) - 1);
            let base = origin as i64 + i64::from(motion >> bits);
            let start = base + if phase == 0 { 0 } else { first_tap };
            let end = base + output as i64 - 1 + if phase == 0 { 0 } else { first_tap + taps - 1 };
            let limit = reference as i64 - 1;
            let [first, last] = [start, end].map(|at| at.clamp(0, limit) as usize);
            (start, phase, first, last)
        };
        let (xs, xp, xf, xl) = axis(self.x, self.motion.x, width, reference_width);
        let (ys, yp, yf, yl) = axis(self.y, self.motion.y, height, reference_height);
        Ok(InterSupport {
            start: [xs, ys],
            phase: [xp, yp],
            first: [xf, yf],
            last: [xl, yl],
        })
    }
}

#[inline]
fn coefficients(component: Component, phase: i16) -> Result<&'static [i32], Error> {
    let index = usize::try_from(phase - 1).map_err(|_| Error::Buffer)?;
    match component {
        Component::Luma => LUMA_FILTERS.get(index).map(|v| v.as_slice()),
        Component::Chroma => CHROMA_FILTERS.get(index).map(|v| v.as_slice()),
    }
    .ok_or(Error::Buffer)
}

pub(crate) struct InterScratch<S> {
    columns: [usize; 71],
    source: [S; 71],
    rows: [[i32; 64]; 8],
}

pub(crate) fn horizontal_row<S: Sample>(
    source: &[S],
    filter: &[i32],
    shift: u8,
    output: &mut [i32],
) -> Result<(), Error> {
    for (x, value) in output.iter_mut().enumerate() {
        let mut sum = 0;
        for (i, &coefficient) in filter.iter().enumerate() {
            sum += coefficient * i32::from(source.get(x + i).ok_or(Error::Buffer)?.widen());
        }
        *value = sum >> shift;
    }
    Ok(())
}

pub(crate) fn vertical_row(
    rows: &[&[i32]],
    filter: &[i32],
    output: &mut [i32],
) -> Result<(), Error> {
    for (x, value) in output.iter_mut().enumerate() {
        let mut sum = 0;
        for (&row, &coefficient) in rows.iter().zip(filter) {
            sum += coefficient * *row.get(x).ok_or(Error::Buffer)?;
        }
        *value = sum >> 6;
    }
    Ok(())
}

/// Interpolates H.265 8.5.3.3.3, equations 8-214–8-261 and Tables 8-8/8-9.
///
/// The output is the reusable signed, uncentred normative internal predictor:
/// integer samples are scaled by 2^(14-depth), with no rounding or clipping.
/// i32 is necessary: two-axis luma interpolation can exceed i16 at both depths.
/// The maximum absolute coefficient sum is 112, so even the conservative
/// two-axis bound 112*112*1023/256 fits i32. Fixed scratch caches eight rows.
/// Luma rectangles are at most 64x64 and chroma rectangles at most 32x32.
/// Origins must fit i32. Each tap replicates the full coded picture edge.
/// All samples in the clipped rectangular filter support are depth-checked
/// before any write. Output padding and outputs on rejected inputs are unchanged.
pub fn interpolate_inter<S: Sample>(
    config: InterPrediction,
    reference: RefPlane<'_, S>,
    output: RectMut<'_, i32>,
) -> Result<(), Error> {
    interpolate(config, reference, output, true, None)
}

/// Uses the first 512 caller-owned i32 samples as an eight-row interpolation ring.
///
/// The samples may contain arbitrary previous values. Every active temporary is
/// overwritten before use; workspace beyond 512 samples and output padding stay unchanged.
pub fn interpolate_inter_with_rows<S: Sample>(
    config: InterPrediction,
    reference: RefPlane<'_, S>,
    output: RectMut<'_, i32>,
    rows: &mut [i32],
) -> Result<(), Error> {
    let rows = rows.get_mut(..512).ok_or(Error::Buffer)?;
    interpolate(config, reference, output, true, Some(rows))
}

#[cfg(any(test, feature = "test-support"))]
#[doc(hidden)]
pub fn interpolate_inter_scalar<S: Sample>(
    config: InterPrediction,
    reference: RefPlane<'_, S>,
    output: RectMut<'_, i32>,
) -> Result<(), Error> {
    interpolate(config, reference, output, false, None)
}

/// Interpolates one predictor and rounds and clips it to samples with the
/// default weighting of H.265 equation 8-262.
///
/// The result equals `interpolate_inter_with_rows` into `predictor` followed by
/// `predict_uni`, including every rejection. `predictor` must hold the output's
/// width times height values and `rows` at least 512; both may be overwritten.
/// Output padding and outputs on rejected inputs are unchanged.
pub fn predict_inter_uni<S: Sample>(
    config: InterPrediction,
    reference: RefPlane<'_, S>,
    output: RectMut<'_, S>,
    predictor: &mut [i32],
    rows: &mut [i32],
) -> Result<(), Error> {
    let rows = rows.get_mut(..512).ok_or(Error::Buffer)?;
    let length = output
        .width
        .checked_mul(output.height)
        .ok_or(Error::Buffer)?;
    let predictor = predictor.get_mut(..length).ok_or(Error::Buffer)?;
    interpolate_into(
        config,
        reference,
        Target::Samples(output, predictor),
        true,
        Some(rows),
    )
}

/// The first of the two predictors that `predict_inter_second` averages.
#[derive(Debug)]
pub struct FirstPredictor<'a> {
    values: &'a [i32],
    width: usize,
    height: usize,
    depth: BitDepth,
    #[cfg(all(not(feature = "scalar"), target_arch = "x86_64"))]
    packed: bool,
}

/// Interpolates the first of two equally weighted predictors.
///
/// `predictor` must hold `width` times `height` values and `rows` at least 512; both may be
/// overwritten, also on rejected inputs. The form of the held values is private.
pub fn predict_inter_first<'a, S: Sample>(
    config: InterPrediction,
    reference: RefPlane<'_, S>,
    [width, height]: [usize; 2],
    predictor: &'a mut [i32],
    rows: &mut [i32],
) -> Result<FirstPredictor<'a>, Error> {
    let length = width.checked_mul(height).ok_or(Error::Buffer)?;
    let predictor = predictor.get_mut(..length).ok_or(Error::Buffer)?;
    #[cfg(all(not(feature = "scalar"), target_arch = "x86_64"))]
    if crate::simd::Avx2::detect().is_some() {
        let output = RectMut::new(crate::simd::halves(predictor), width, width, height)?;
        interpolate_into(config, reference, Target::First(output), true, None)?;
        return Ok(FirstPredictor {
            values: predictor,
            width,
            height,
            depth: config.depth,
            packed: true,
        });
    }
    let output = RectMut::new(predictor, width, width, height)?;
    interpolate_inter_with_rows(config, reference, output, rows)?;
    Ok(FirstPredictor {
        values: predictor,
        width,
        height,
        depth: config.depth,
        #[cfg(all(not(feature = "scalar"), target_arch = "x86_64"))]
        packed: false,
    })
}

/// Interpolates a second predictor and averages, rounds and clips both to samples with H.265
/// equation 8-264.
///
/// The result equals two calls of `interpolate_inter_with_rows` followed by `predict_bi`,
/// including every rejection. `predictor` must hold the output's width times height values and
/// `rows` at least 512; both may be overwritten. Output padding and outputs on rejected inputs
/// are unchanged.
pub fn predict_inter_second<S: Sample>(
    config: InterPrediction,
    reference: RefPlane<'_, S>,
    first: FirstPredictor<'_>,
    output: RectMut<'_, S>,
    predictor: &mut [i32],
    rows: &mut [i32],
) -> Result<(), Error> {
    let (width, height) = (first.width, first.height);
    if output.width != width || output.height != height {
        return Err(Error::Rectangle);
    }
    if config.depth != first.depth {
        return Err(Error::BitDepth);
    }
    #[cfg(all(not(feature = "scalar"), target_arch = "x86_64"))]
    if first.packed {
        let held = Rect::new(crate::simd::halves_ref(first.values), width, width, height)?;
        return interpolate_into(config, reference, Target::Second(output, held), true, None);
    }
    let length = first.values.len();
    let predictor = predictor.get_mut(..length).ok_or(Error::Buffer)?;
    let second = RectMut::new(predictor, width, width, height)?;
    interpolate_inter_with_rows(config, reference, second, rows)?;
    predict_bi(
        config.depth,
        Rect::new(first.values, width, width, height)?,
        Rect::new(predictor, width, width, height)?,
        output,
    )
}

fn validate_support<S: Sample>(
    config: InterPrediction,
    reference: RefPlane<'_, S>,
    support: &InterSupport,
) -> Result<(), Error> {
    let row = |y: usize, first: usize, last: usize| {
        let begin = y.checked_mul(reference.stride)?;
        reference
            .data
            .get(begin.checked_add(first)?..=begin.checked_add(last)?)
    };
    for y in support.rows() {
        let samples = row(y, support.first[0], support.last[0]).ok_or(Error::Buffer)?;
        if !reference.fits(config.depth)
            && crate::domain::exceeds(samples, config.depth.max_sample())
        {
            return Err(Error::Sample);
        }
    }
    for y in support.rows() {
        row(y, 0, reference.width - 1).ok_or(Error::Buffer)?;
    }
    Ok(())
}

fn interpolate_then_round<S: Sample>(
    config: InterPrediction,
    reference: RefPlane<'_, S>,
    samples: RectMut<'_, S>,
    predictor: &mut [i32],
    row_storage: Option<&mut [i32]>,
) -> Result<(), Error> {
    let (width, height) = (samples.width, samples.height);
    interpolate(
        config,
        reference,
        RectMut::new(predictor, width, width, height)?,
        false,
        row_storage,
    )?;
    predict_uni(
        config.depth,
        Rect::new(predictor, width, width, height)?,
        samples,
    )
}

/// Asks for the cache lines of a block that a later call interpolates.
pub fn prefetch_inter<S: Sample>(
    config: InterPrediction,
    reference: RefPlane<'_, S>,
    [width, height]: [usize; 2],
) {
    #[cfg(all(not(feature = "scalar"), target_arch = "x86_64"))]
    if let Some(vector) = crate::simd::Avx2::detect() {
        let Ok(support) = config.support(reference.width, reference.height, width, height) else {
            return;
        };
        let [x, y] = support.first;
        let [right, bottom] = support.last;
        let data = reference.data.get(y * reference.stride + x..);
        if let Some(Ok(source)) = data.map(|data| {
            crate::simd::Source::new(data, reference.stride, right - x + 1, bottom - y + 1)
        }) {
            vector.prefetch(source);
        }
    }
}

enum Target<'a, S> {
    Predictor(RectMut<'a, i32>),
    Samples(RectMut<'a, S>, &'a mut [i32]),
    #[cfg(all(not(feature = "scalar"), target_arch = "x86_64"))]
    First(RectMut<'a, i16>),
    #[cfg(all(not(feature = "scalar"), target_arch = "x86_64"))]
    Second(RectMut<'a, S>, Rect<'a, i16>),
}

#[cfg(all(not(feature = "scalar"), target_arch = "x86_64"))]
const EDGE_BAND: usize = 32;

#[cfg(all(not(feature = "scalar"), target_arch = "x86_64"))]
const VECTOR_SCRATCH_BYTES: usize =
    core::mem::size_of::<[[u16; 71]; EDGE_BAND + 7]>() + crate::simd::BLOCK_SCRATCH_BYTES;

#[cfg(all(not(feature = "scalar"), target_arch = "x86_64"))]
const _: () = assert!(VECTOR_SCRATCH_BYTES <= crate::SCRATCH_BYTES);

impl<'a, S: Sample> Target<'a, S> {
    fn size(&self) -> (usize, usize) {
        match self {
            Self::Predictor(output) => (output.width, output.height),
            Self::Samples(output, _) => (output.width, output.height),
            #[cfg(all(not(feature = "scalar"), target_arch = "x86_64"))]
            Self::First(output) => (output.width, output.height),
            #[cfg(all(not(feature = "scalar"), target_arch = "x86_64"))]
            Self::Second(output, _) => (output.width, output.height),
        }
    }

    #[cfg(all(not(feature = "scalar"), target_arch = "x86_64"))]
    fn whole(self) -> crate::simd::Block<'a, S> {
        use crate::simd::Block;

        match self {
            Self::Predictor(output) => Block::Predictor(output),
            Self::Samples(output, _) => Block::Samples(output),
            Self::First(output) => Block::First(output),
            Self::Second(output, held) => Block::Second(output, held),
        }
    }

    #[cfg(all(not(feature = "scalar"), target_arch = "x86_64"))]
    fn band(&mut self, first: usize, rows: usize) -> Result<crate::simd::Block<'_, S>, Error> {
        use crate::simd::Block;

        fn part<'a, T>(
            output: &'a mut RectMut<'_, T>,
            first: usize,
            rows: usize,
        ) -> Result<RectMut<'a, T>, Error> {
            let data = output.data.get_mut(first * output.stride..);
            let data = data.ok_or(Error::Buffer)?;
            RectMut::new(data, output.stride, output.width, rows)
        }
        Ok(match self {
            Self::Predictor(output) => Block::Predictor(part(output, first, rows)?),
            Self::Samples(output, _) => Block::Samples(part(output, first, rows)?),
            Self::First(output) => Block::First(part(output, first, rows)?),
            Self::Second(output, held) => {
                let data = held.data.get(first * held.stride..);
                let data = data.ok_or(Error::Buffer)?;
                Block::Second(
                    part(output, first, rows)?,
                    Rect::new(data, held.stride, held.width, rows)?,
                )
            }
        })
    }
}

/// Interpolates a block whose filter support crosses the edge of the reference, from copies of
/// the clamped source rows.
#[cfg(all(not(feature = "scalar"), target_arch = "x86_64"))]
#[inline(never)]
fn interpolate_edge<S: Sample>(
    vector: crate::simd::Avx2,
    config: InterPrediction,
    reference: RefPlane<'_, S>,
    support: &InterSupport,
    mut target: Target<'_, S>,
) -> Result<(), Error> {
    let (width, height) = target.size();
    let [x_filter, y_filter] = support.filters(config.component)?;
    let [x_start, y_start] = support.start;
    let source_width = width + x_filter.len().saturating_sub(1);
    let taps = y_filter.len().saturating_sub(1);
    let [left, right] = [support.first[0], support.last[0]];
    let before = (left as i64 - x_start).clamp(0, source_width as i64 - 1) as usize;
    let mut storage = [S::default(); 71 * (EDGE_BAND + 7)];
    for first in (0..height).step_by(EDGE_BAND) {
        let rows = EDGE_BAND.min(height - first);
        for (offset, padded) in storage.chunks_exact_mut(71).enumerate().take(rows + taps) {
            let row = y_start + (first + offset) as i64;
            let row = row.clamp(0, reference.height as i64 - 1) as usize * reference.stride;
            let samples = reference
                .data
                .get(row + left..=row + right)
                .ok_or(Error::Buffer)?;
            let [Some(&start), Some(&end)] = [samples.first(), samples.last()] else {
                return Err(Error::Buffer);
            };
            let padded = padded.get_mut(..source_width).ok_or(Error::Buffer)?;
            let (lead, rest) = padded.split_at_mut_checked(before).ok_or(Error::Buffer)?;
            let (middle, tail) = rest
                .split_at_mut_checked(samples.len())
                .ok_or(Error::Buffer)?;
            lead.fill(start);
            middle.copy_from_slice(samples);
            tail.fill(end);
        }
        vector.interpolate_block(
            crate::simd::Source::new(&storage, 71, source_width, rows + taps)?,
            x_filter,
            y_filter,
            config.depth,
            target.band(first, rows)?,
        )?;
    }
    Ok(())
}

fn interpolate<S: Sample>(
    config: InterPrediction,
    reference: RefPlane<'_, S>,
    output: RectMut<'_, i32>,
    automatic: bool,
    row_storage: Option<&mut [i32]>,
) -> Result<(), Error> {
    interpolate_into(
        config,
        reference,
        Target::Predictor(output),
        automatic,
        row_storage,
    )
}

fn interpolate_into<S: Sample>(
    config: InterPrediction,
    reference: RefPlane<'_, S>,
    target: Target<'_, S>,
    _automatic: bool,
    row_storage: Option<&mut [i32]>,
) -> Result<(), Error> {
    #[cfg(all(not(feature = "scalar"), target_arch = "x86_64"))]
    let vector = _automatic.then(crate::simd::Avx2::detect).flatten();
    #[cfg(any(feature = "scalar", not(target_arch = "x86_64")))]
    let vector: Option<()> = None;
    config.depth.check::<S>()?;
    let target = match target {
        Target::Samples(samples, predictor) if vector.is_none() => {
            return interpolate_then_round(config, reference, samples, predictor, row_storage);
        }
        target => target,
    };
    let (width, height) = target.size();
    let support = config.support(reference.width, reference.height, width, height)?;
    let [x_start, y_start] = support.start;
    #[cfg(hevc_thread_diagnostics)]
    if let Some(observer) = reference.read_observer {
        observer(*support.rows().start(), *support.rows().end());
    }
    let first_shift = config.depth.bits() - 8;
    let internal_shift = 14 - config.depth.bits();
    let [x_filter, y_filter] = support.filters(config.component)?;
    let source_width = width + x_filter.len().saturating_sub(1);
    let consecutive = x_start >= 0 && x_start + source_width as i64 <= reference.width as i64;
    #[cfg(all(not(feature = "scalar"), target_arch = "x86_64"))]
    let target = 'vector: {
        use crate::simd::Source;

        let Some(vector) = vector else {
            break 'vector target;
        };
        let source_rows = height + y_filter.len().saturating_sub(1);
        if consecutive && y_start >= 0 && y_start + source_rows as i64 <= reference.height as i64 {
            let source = (y_start as usize)
                .checked_mul(reference.stride)
                .and_then(|row| reference.data.get(row.checked_add(x_start as usize)?..))
                .ok_or(Error::Buffer)
                .and_then(|data| Source::new(data, reference.stride, source_width, source_rows));
            let Ok(source) = source else {
                break 'vector target;
            };
            if reference.fits(config.depth) {
                vector.prefetch(source);
            } else if vector.exceeds(source, config.depth) {
                return Err(Error::Sample);
            }
            return vector.interpolate_block(
                source,
                x_filter,
                y_filter,
                config.depth,
                target.whole(),
            );
        }
        if validate_support(config, reference, &support).is_err() {
            break 'vector target;
        }
        return interpolate_edge(vector, config, reference, &support, target);
    };
    let output = match target {
        Target::Predictor(output) => output,
        Target::Samples(samples, predictor) => {
            return interpolate_then_round(config, reference, samples, predictor, row_storage);
        }
        #[cfg(all(not(feature = "scalar"), target_arch = "x86_64"))]
        Target::First(_) | Target::Second(..) => {
            return validate_support(config, reference, &support).and(Err(Error::Buffer));
        }
    };
    validate_support(config, reference, &support)?;
    let mut owned;
    let mut columns;
    let mut source;
    let (columns, source_buffer, intermediate) = if let Some(rows) = row_storage {
        columns = [0; 71];
        source = [S::default(); 71];
        (&mut columns, &mut source, rows)
    } else {
        owned = InterScratch {
            columns: [0; 71],
            source: [S::default(); 71],
            rows: [[0; 64]; 8],
        };
        (
            &mut owned.columns,
            &mut owned.source,
            owned.rows.as_flattened_mut(),
        )
    };
    if !consecutive {
        for (x, column) in columns.iter_mut().take(source_width).enumerate() {
            *column = (x_start + x as i64).clamp(0, reference.width as i64 - 1) as usize;
        }
    }
    let row_count = y_filter.len().max(1);
    let mut next_row = 0;
    for y in 0..output.height {
        while next_row < y + row_count {
            let source_y =
                (y_start + next_row as i64).clamp(0, reference.height as i64 - 1) as usize;
            let begin = source_y * reference.stride;
            let source = reference
                .data
                .get(begin..begin + reference.width)
                .ok_or(Error::Buffer)?;
            let input = if consecutive {
                source
                    .get(x_start as usize..x_start as usize + source_width)
                    .ok_or(Error::Buffer)?
            } else {
                let input = source_buffer.get_mut(..source_width).ok_or(Error::Buffer)?;
                for (value, &column) in input.iter_mut().zip(columns.iter()) {
                    *value = *source.get(column).ok_or(Error::Buffer)?;
                }
                &*input
            };
            let row = if y_filter.is_empty() {
                let begin = next_row * output.stride;
                output.data.get_mut(begin..begin + output.width)
            } else {
                let begin = (next_row % 8) * 64;
                intermediate.get_mut(begin..begin + output.width)
            }
            .ok_or(Error::Buffer)?;
            if x_filter.is_empty() {
                for (value, &sample) in row.iter_mut().zip(input.iter()) {
                    *value = i32::from(sample.widen()) << internal_shift;
                }
            } else {
                horizontal_row(input, x_filter, first_shift, row)?;
            }
            next_row += 1;
        }
        if y_filter.is_empty() {
            continue;
        }
        let begin = y * output.stride;
        let destination = output
            .data
            .get_mut(begin..begin + output.width)
            .ok_or(Error::Buffer)?;
        let mut rows: [&[i32]; 8] = [&[]; 8];
        for (j, row) in rows.iter_mut().take(row_count).enumerate() {
            let begin = ((y + j) % 8) * 64;
            *row = intermediate.get(begin..begin + 64).ok_or(Error::Buffer)?;
        }
        vertical_row(&rows, y_filter, destination)?;
    }
    Ok(())
}

/// An effective component weight and unscaled eight-bit-domain offset.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct PredictionWeight {
    denom: u8,
    weight: i16,
    offset: i16,
}

impl PredictionWeight {
    /// Checks denom in 0..=7, weight−2^denom in −128..=127 and offset in −128..=127.
    /// The caller resolves luma/chroma syntax and defaults under H.265 7.4.7.3;
    /// offsets here precede the depth−8 shift of equations 8-268/8-273.
    pub fn new(denom: u8, weight: i16, offset: i16) -> Result<Self, Error> {
        if denom > 7 || !(-128..=127).contains(&offset) {
            return Err(Error::Weight);
        }
        if !(-128..=127).contains(&(i32::from(weight) - (1 << denom))) {
            return Err(Error::Weight);
        }
        Ok(Self {
            denom,
            weight,
            offset,
        })
    }

    /// Returns the effective component log2 weight denominator.
    pub const fn denom(self) -> u8 {
        self.denom
    }

    /// Returns the effective component weight, including its default base.
    pub const fn weight(self) -> i16 {
        self.weight
    }

    /// Returns the offset before depth scaling.
    pub const fn offset(self) -> i16 {
        self.offset
    }
}

const DEFAULT_WEIGHT: PredictionWeight = PredictionWeight {
    denom: 0,
    weight: 1,
    offset: 0,
};

/// Rounds and clips one internal predictor using H.265 equation 8-262 or 8-263.
/// Active predictors must be in −16830..=33150 at eight bits or
/// −16880..=33247 at ten bits, the enclosing range of both component filters.
/// Dimensions must match; rejected inputs leave output unchanged.
pub fn predict_uni<S: Sample>(
    depth: BitDepth,
    predictor: Rect<'_, i32>,
    output: RectMut<'_, S>,
) -> Result<(), Error> {
    weight_uni(depth, DEFAULT_WEIGHT, predictor, output)
}

/// Averages, rounds and clips two internal predictors using H.265 equation 8-264.
/// Predictors must satisfy the same internal range as `predict_uni`.
/// Dimensions must match; rejected inputs leave output unchanged.
pub fn predict_bi<S: Sample>(
    depth: BitDepth,
    first: Rect<'_, i32>,
    second: Rect<'_, i32>,
    output: RectMut<'_, S>,
) -> Result<(), Error> {
    weight_bi(depth, DEFAULT_WEIGHT, DEFAULT_WEIGHT, first, second, output)
}

/// Weights, rounds and clips one internal predictor using H.265 equation 8-275/8-276.
/// Predictors must satisfy the same internal range as `predict_uni`.
/// Dimensions must match; rejected inputs leave output unchanged.
pub fn weight_uni<S: Sample>(
    depth: BitDepth,
    weight: PredictionWeight,
    predictor: Rect<'_, i32>,
    output: RectMut<'_, S>,
) -> Result<(), Error> {
    combine(depth, weight, predictor, None, output)
}

/// Weights and clips two internal predictors using H.265 equation 8-277.
/// Denominators and dimensions must match before any output is written.
/// Offsets scale by depth−8; signed offset averaging occurs in the final shift.
/// Predictors must satisfy the same internal range as `predict_uni`.
pub fn weight_bi<S: Sample>(
    depth: BitDepth,
    first_weight: PredictionWeight,
    second_weight: PredictionWeight,
    first: Rect<'_, i32>,
    second: Rect<'_, i32>,
    output: RectMut<'_, S>,
) -> Result<(), Error> {
    combine(
        depth,
        first_weight,
        first,
        Some((second_weight, second)),
        output,
    )
}

fn combine<S: Sample>(
    depth: BitDepth,
    weight: PredictionWeight,
    first: Rect<'_, i32>,
    second: Option<(PredictionWeight, Rect<'_, i32>)>,
    output: RectMut<'_, S>,
) -> Result<(), Error> {
    depth.check::<S>()?;
    if first.width != output.width || first.height != output.height {
        return Err(Error::Rectangle);
    }
    if let Some((other_weight, other)) = second {
        if other.width != output.width || other.height != output.height {
            return Err(Error::Rectangle);
        }
        if other_weight.denom != weight.denom {
            return Err(Error::Weight);
        }
    }
    let max_sample = i32::from(depth.max_sample());
    let lower = (-24 * max_sample) >> (depth.bits() - 8);
    let upper = (88 * max_sample) >> (depth.bits() - 8);
    let minimum = (88 * lower - 24 * upper) >> 6;
    let maximum = (88 * upper - 24 * lower) >> 6;
    let scalar_validation = || {
        for row in first.data.chunks(first.stride).take(first.height) {
            if row
                .get(..first.width)
                .ok_or(Error::Buffer)?
                .iter()
                .any(|value| !(minimum..=maximum).contains(value))
            {
                return Err(Error::Sample);
            }
        }
        if let Some((_, other)) = second {
            for row in other.data.chunks(other.stride).take(other.height) {
                if row
                    .get(..other.width)
                    .ok_or(Error::Buffer)?
                    .iter()
                    .any(|value| !(minimum..=maximum).contains(value))
                {
                    return Err(Error::Sample);
                }
            }
        }
        Ok(())
    };
    #[cfg(all(not(feature = "scalar"), target_arch = "x86_64"))]
    {
        let vector = if first.width >= 8 {
            super::simd::Avx2::detect()
        } else {
            None
        };
        if let Some(vector) = vector {
            vector.validate_combine(first, second.map(|(_, row)| row), minimum, maximum)?;
        } else {
            scalar_validation()?;
        }
    }
    #[cfg(any(feature = "scalar", not(target_arch = "x86_64")))]
    scalar_validation()?;
    let shift = weight.denom + 14 - depth.bits();
    let offset = i32::from(weight.offset) << (depth.bits() - 8);
    let combine = if let Some((other_weight, _)) = second {
        let other_offset = i32::from(other_weight.offset) << (depth.bits() - 8);
        Combine {
            weights: [i32::from(weight.weight), i32::from(other_weight.weight)],
            add: (offset + other_offset + 1) << shift,
            shift: shift + 1,
            offset: 0,
            maximum: max_sample,
        }
    } else {
        Combine {
            weights: [i32::from(weight.weight), 0],
            add: 1 << (shift - 1),
            shift,
            offset,
            maximum: max_sample,
        }
    };
    let second = second.map(|(_, other)| other);
    #[cfg(all(not(feature = "scalar"), target_arch = "x86_64"))]
    if let Some(vector) = super::simd::Avx2::detect() {
        return vector.combine(combine, first, second, output);
    }
    let width = output.width;
    let mut seconds = second.map(|other| other.data.chunks(other.stride));
    for (first, output) in first
        .data
        .chunks(first.stride)
        .zip(output.data.chunks_mut(output.stride))
        .take(output.height)
    {
        let first = first.get(..width).ok_or(Error::Buffer)?;
        let output = output.get_mut(..width).ok_or(Error::Buffer)?;
        if let Some(rows) = seconds.as_mut() {
            let other = rows
                .next()
                .and_then(|row| row.get(..width))
                .ok_or(Error::Buffer)?;
            for ((&first, &other), output) in first.iter().zip(other).zip(output) {
                *output = S::narrow(combine.sample(first, other));
            }
        } else {
            for (&first, output) in first.iter().zip(output) {
                *output = S::narrow(combine.sample(first, 0));
            }
        }
    }
    Ok(())
}

#[derive(Clone, Copy)]
pub(crate) struct Combine {
    pub(crate) weights: [i32; 2],
    pub(crate) add: i32,
    pub(crate) shift: u8,
    pub(crate) offset: i32,
    pub(crate) maximum: i32,
}

impl Combine {
    #[inline]
    pub(crate) fn sample(self, first: i32, second: i32) -> u16 {
        let sum = first * self.weights[0] + second * self.weights[1] + self.add;
        ((sum >> self.shift) + self.offset).clamp(0, self.maximum) as u16
    }
}

#[cfg(any(test, feature = "test-support"))]
#[doc(hidden)]
pub fn combine_reference(
    depth: BitDepth,
    weight: PredictionWeight,
    first: Rect<'_, i32>,
    second: Option<(PredictionWeight, Rect<'_, i32>)>,
    mut output: RectMut<'_, u16>,
) -> Result<(), Error> {
    if first.width != output.width || first.height != output.height {
        return Err(Error::Rectangle);
    }
    if let Some((other_weight, other)) = second {
        if other.width != output.width || other.height != output.height {
            return Err(Error::Rectangle);
        }
        if other_weight.denom != weight.denom {
            return Err(Error::Weight);
        }
    }
    let max_sample = i32::from(depth.max_sample());
    let lower = (-24 * max_sample) >> (depth.bits() - 8);
    let upper = (88 * max_sample) >> (depth.bits() - 8);
    let minimum = (88 * lower - 24 * upper) >> 6;
    let maximum = (88 * upper - 24 * lower) >> 6;
    for y in 0..first.height {
        for x in 0..first.width {
            if !(minimum..=maximum).contains(&first.at(x, y)?) {
                return Err(Error::Sample);
            }
            if let Some((_, other)) = second {
                if !(minimum..=maximum).contains(&other.at(x, y)?) {
                    return Err(Error::Sample);
                }
            }
        }
    }
    let shift = weight.denom + 14 - depth.bits();
    let offset = i64::from(weight.offset) << (depth.bits() - 8);
    for y in 0..output.height {
        for x in 0..output.width {
            let value = i64::from(first.at(x, y)?) * i64::from(weight.weight);
            let sample = if let Some((other_weight, other)) = second {
                let other_value = i64::from(other.at(x, y)?) * i64::from(other_weight.weight);
                let other_offset = i64::from(other_weight.offset) << (depth.bits() - 8);
                (value + other_value + ((offset + other_offset + 1) << shift)) >> (shift + 1)
            } else {
                ((value + (1_i64 << (shift - 1))) >> shift) + offset
            };
            output.put(x, y, depth.clip(sample))?;
        }
    }
    Ok(())
}

#[cfg(test)]
mod support_tests {
    use super::*;

    #[test]
    fn clipped_support_rows_are_exact_at_both_depths_and_picture_edges() -> Result<(), Error> {
        for bits in [8, 10] {
            for (component, automatic) in [
                (Component::Luma, false),
                (Component::Luma, true),
                (Component::Chroma, false),
                (Component::Chroma, true),
            ] {
                for y in [0, 8, 31] {
                    for motion in [
                        i16::MIN,
                        -9,
                        -8,
                        -7,
                        -4,
                        -3,
                        -1,
                        0,
                        1,
                        3,
                        4,
                        7,
                        8,
                        9,
                        i16::MAX,
                    ] {
                        let config = InterPrediction {
                            depth: BitDepth::new(bits)?,
                            component,
                            x: 8,
                            y,
                            motion: MotionVector {
                                x: motion,
                                y: motion,
                            },
                        };
                        let rows = config.support(32, 32, 8, 4)?.rows();
                        let source = [42u16; 32 * 32];
                        let mut expected = [0; 8 * 4];
                        interpolate(
                            config,
                            RefPlane::new(&source, 32, 32, 32)?,
                            RectMut::new(&mut expected, 8, 8, 4)?,
                            automatic,
                            None,
                        )?;
                        for row in 0..32 {
                            let mut source = [42u16; 32 * 32];
                            source[row * 32..(row + 1) * 32].fill(config.depth.max_sample() + 1);
                            let mut output = [7; 8 * 4];
                            let result = interpolate(
                                config,
                                RefPlane::new(&source, 32, 32, 32)?,
                                RectMut::new(&mut output, 8, 8, 4)?,
                                automatic,
                                None,
                            );
                            if rows.contains(&row) {
                                assert_eq!(result, Err(Error::Sample));
                                assert_eq!(output, [7; 8 * 4]);
                            } else {
                                result?;
                                assert_eq!(output, expected);
                            }
                        }
                    }
                }
            }
        }
        Ok(())
    }

    #[test]
    fn support_retains_fractional_taps_even_when_an_endpoint_coefficient_is_zero()
    -> Result<(), Error> {
        for (component, motion, first, last) in [
            (Component::Luma, 0, 8, 11),
            (Component::Luma, 1, 5, 15),
            (Component::Luma, 2, 5, 15),
            (Component::Luma, 3, 5, 15),
            (Component::Luma, -1, 4, 14),
            (Component::Luma, -4, 7, 10),
            (Component::Chroma, 1, 7, 13),
            (Component::Chroma, 7, 7, 13),
            (Component::Chroma, -1, 6, 12),
            (Component::Luma, i16::MIN, 0, 0),
            (Component::Luma, i16::MAX, 31, 31),
        ] {
            let config = InterPrediction {
                depth: BitDepth::new(8)?,
                component,
                x: 8,
                y: 8,
                motion: MotionVector { x: 0, y: motion },
            };
            assert_eq!(config.support(32, 32, 8, 4)?.rows(), first..=last);
            assert_eq!(config.last_row(32, 4), last);
        }
        Ok(())
    }

    #[test]
    fn prefix_references_keep_full_picture_clipping_and_refuse_unpublished_rows()
    -> Result<(), Error> {
        let source = [42u16; 32 * 32];
        for component in [Component::Luma, Component::Chroma] {
            for motion in [i16::MIN, -1, 0, 1, i16::MAX] {
                for y in [0, 8, 31] {
                    let config = InterPrediction {
                        depth: BitDepth::new(8)?,
                        component,
                        x: 8,
                        y,
                        motion: MotionVector { x: 0, y: motion },
                    };
                    let rows = config.support(32, 32, 8, 4)?.rows();
                    let available = *rows.end() + 1;
                    let mut expected = [0; 32];
                    interpolate(
                        config,
                        RefPlane::new(&source, 32, 32, 32)?,
                        RectMut::new(&mut expected, 8, 8, 4)?,
                        false,
                        None,
                    )?;
                    for borrowed in [false, true] {
                        let mut row_storage = [i32::MIN; 512];
                        let mut actual = [0; 32];
                        interpolate(
                            config,
                            RefPlane::prefix(&source[..available * 32], 32, 32, 32, available)?,
                            RectMut::new(&mut actual, 8, 8, 4)?,
                            false,
                            borrowed.then_some(row_storage.as_mut_slice()),
                        )?;
                        assert_eq!(actual, expected);
                        if available > 1 {
                            let mut actual = [99; 32];
                            let before = row_storage;
                            assert_eq!(
                                interpolate(
                                    config,
                                    RefPlane::prefix(
                                        &source[..(available - 1) * 32],
                                        32,
                                        32,
                                        32,
                                        available - 1
                                    )?,
                                    RectMut::new(&mut actual, 8, 8, 4)?,
                                    false,
                                    borrowed.then_some(row_storage.as_mut_slice()),
                                ),
                                Err(Error::Buffer)
                            );
                            assert_eq!(actual, [99; 32]);
                            assert_eq!(row_storage, before);
                        }
                    }
                }
            }
        }
        assert!(RefPlane::prefix(&source, 32, 32, 32, 0).is_err());
        assert!(RefPlane::prefix(&source, 32, 32, 32, 33).is_err());
        Ok(())
    }

    #[test]
    fn support_refuses_invalid_geometry_without_a_reference_buffer() -> Result<(), Error> {
        let config = InterPrediction {
            depth: BitDepth::new(8)?,
            component: Component::Luma,
            x: 0,
            y: 0,
            motion: MotionVector { x: 0, y: 0 },
        };
        for (rw, rh, width, height, error) in [
            (0, 32, 8, 4, Error::Buffer),
            (32, 0, 8, 4, Error::Buffer),
            (usize::MAX, 32, 8, 4, Error::Buffer),
            (32, usize::MAX, 8, 4, Error::Buffer),
            (32, 32, 0, 4, Error::Rectangle),
            (32, 32, 8, 0, Error::Rectangle),
            (32, 32, 65, 4, Error::Rectangle),
            (32, 32, 8, 65, Error::Rectangle),
        ] {
            assert_eq!(config.support(rw, rh, width, height), Err(error));
        }
        assert_eq!(
            InterPrediction {
                x: usize::MAX,
                ..config
            }
            .support(32, 32, 8, 4),
            Err(Error::Buffer)
        );
        assert_eq!(
            InterPrediction {
                component: Component::Chroma,
                ..config
            }
            .support(32, 32, 33, 4),
            Err(Error::Rectangle)
        );
        Ok(())
    }
}

#[cfg(all(test, hevc_thread_diagnostics))]
mod tests {
    use super::*;
    use core::sync::atomic::{AtomicUsize, Ordering};

    static READS: AtomicUsize = AtomicUsize::new(usize::MAX);

    fn observed(first: usize, last: usize) {
        READS.store(first * 64 + last, Ordering::Relaxed);
    }

    #[test]
    fn diagnostic_read_bounds_match_interpolation_support() -> Result<(), Error> {
        for (component, mv_x, mv_y, expected) in [
            (Component::Luma, 0, 0, (8, 11)),
            (Component::Luma, 1, 0, (8, 11)),
            (Component::Luma, 0, 1, (5, 15)),
            (Component::Luma, 0, -1, (4, 14)),
            (Component::Luma, 0, -4, (7, 10)),
            (Component::Chroma, 0, 1, (7, 13)),
            (Component::Chroma, 0, -1, (6, 12)),
            (Component::Luma, 0, i16::MIN, (0, 0)),
            (Component::Luma, 0, i16::MAX, (31, 31)),
        ] {
            for automatic in [false, true] {
                let mut source = [42u16; 32 * 32];
                let mut output = [0i32; 8 * 4];
                let config = InterPrediction {
                    depth: BitDepth::new(8)?,
                    component,
                    x: 8,
                    y: 8,
                    motion: MotionVector { x: mv_x, y: mv_y },
                };
                READS.store(usize::MAX, Ordering::Relaxed);
                interpolate(
                    config,
                    RefPlane::new(&source, 32, 32, 32)?.diagnostic_reads(observed),
                    RectMut::new(&mut output, 8, 8, 4)?,
                    automatic,
                    None,
                )?;
                assert_eq!(READS.load(Ordering::Relaxed), expected.0 * 64 + expected.1);
                *source.get_mut(expected.1 * 32 + 8).ok_or(Error::Buffer)? = 256;
                let before = output;
                assert_eq!(
                    interpolate(
                        config,
                        RefPlane::new(&source, 32, 32, 32)?.diagnostic_reads(observed),
                        RectMut::new(&mut output, 8, 8, 4)?,
                        automatic,
                        None,
                    ),
                    Err(Error::Sample)
                );
                assert_eq!(output, before);
            }
        }
        Ok(())
    }
}
