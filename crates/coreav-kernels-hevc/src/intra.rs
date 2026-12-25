use crate::{BitDepth, BlockMut, Component, Error, IntraMode, Sample};

/// Main/Main10 intra prediction controls, after syntax and chroma derivation.
#[derive(Clone, Copy, Debug)]
pub struct IntraPrediction {
    /// Sample depth of the component.
    pub depth: BitDepth,
    /// Luma or 4:2:0 chroma filtering rules.
    pub component: Component,
    /// Resolved planar, DC or angular prediction mode.
    pub mode: IntraMode,
    /// The SPS `strong_intra_smoothing_enabled_flag`.
    pub strong_smoothing: bool,
}

fn get<T: Copy>(samples: &[T], index: usize) -> Result<T, Error> {
    samples.get(index).copied().ok_or(Error::Buffer)
}

#[inline]
fn angle(mode: u8) -> i32 {
    match mode {
        2 | 34 => 32,
        3 | 33 => 26,
        4 | 32 => 21,
        5 | 31 => 17,
        6 | 30 => 13,
        7 | 29 => 9,
        8 | 28 => 5,
        9 | 27 => 2,
        11 | 25 => -2,
        12 | 24 => -5,
        13 | 23 => -9,
        14 | 22 => -13,
        15 | 21 => -17,
        16 | 20 => -21,
        17 | 19 => -26,
        18 => -32,
        _ => 0,
    }
}

#[inline]
fn inv_angle(mode: u8) -> i32 {
    match mode {
        11 | 25 => -4096,
        12 | 24 => -1638,
        13 | 23 => -910,
        14 | 22 => -630,
        15 | 21 => -482,
        16 | 20 => -390,
        17 | 19 => -315,
        18 => -256,
        _ => 0,
    }
}

fn angular_ref<T: Copy>(p: &[T], corner: i32, mode: u8, index: i32) -> Result<T, Error> {
    let distance = if index < 0 {
        -((index * inv_angle(mode) + 128) >> 8)
    } else {
        index
    };
    let offset = if mode >= 18 {
        corner + distance
    } else {
        corner - distance
    };
    get(p, usize::try_from(offset).map_err(|_| Error::Buffer)?)
}

/// The samples around a block of side `N` whose left, corner and upper neighbours are available.
#[derive(Clone, Copy, Debug)]
pub struct IntraSides<'a, S> {
    /// The picture column left of the block, from the block's first row down.
    pub column: &'a [S],
    /// Samples between two rows of `column`.
    pub stride: usize,
    /// Rows of `column` that are available below the first `N`.
    pub below: usize,
    /// The sample above `column`.
    pub corner: S,
    /// The picture row above the block, from the block's first column on.
    pub row: &'a [S],
    /// Samples of `row` that are available after the first `N`.
    pub beyond: usize,
}

/// The references of one block, complete after every run is appended (H.265 8.4.4.2.2).
///
/// A block of side `N` has `4*N+1` references, ordered from `p[-1][2*N-1]` up the left edge to
/// `p[-1][-1]`, then right to `p[2*N-1][-1]`. The caller appends them in that order as available
/// and missing runs, according to its coding-order, slice, tile and constrained-intra rules, or
/// sets them all with [`Self::surround`].
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct IntraReferences {
    samples: References,
    len: usize,
    previous: u16,
    found: bool,
}

impl IntraReferences {
    /// No references yet, for a component of this depth.
    #[inline]
    pub fn new(depth: BitDepth) -> Self {
        Self {
            samples: [0; crate::REFERENCE_SAMPLES],
            len: 0,
            previous: 1 << (depth.bits() - 1),
            found: false,
        }
    }

    /// The references so far, with missing ones substituted.
    #[inline]
    pub fn samples(&self) -> &[u16] {
        self.samples.get(..self.len).unwrap_or(&self.samples)
    }

    /// Appends `count` missing references.
    ///
    /// # Errors
    ///
    /// [`Error::Buffer`] if the largest block has fewer references.
    #[inline]
    pub fn missing(&mut self, count: usize) -> Result<(), Error> {
        let previous = self.previous;
        self.append(count)?.fill(previous);
        Ok(())
    }

    /// Appends one available reference.
    ///
    /// # Errors
    ///
    /// [`Error::Buffer`] if the largest block has fewer references.
    #[inline]
    pub fn sample<S: Sample>(&mut self, sample: S) -> Result<(), Error> {
        self.row(&[sample])
    }

    /// Appends available references in order.
    ///
    /// # Errors
    ///
    /// [`Error::Buffer`] if the largest block has fewer references.
    #[inline]
    pub fn row<S: Sample>(&mut self, row: &[S]) -> Result<(), Error> {
        let start = self.len;
        S::widen_row(row, self.append(row.len())?);
        self.found(start)
    }

    /// Appends `count` available references from a picture column of this `stride`. The column
    /// starts at its top sample, which is appended last.
    ///
    /// # Errors
    ///
    /// [`Error::Buffer`] if the largest block has fewer references or the column is shorter.
    #[inline]
    pub fn column<S: Sample>(
        &mut self,
        column: &[S],
        stride: usize,
        count: usize,
    ) -> Result<(), Error> {
        let last = count.saturating_sub(1).checked_mul(stride);
        if stride == 0 || last.is_none_or(|last| last >= column.len()) {
            return Err(Error::Buffer);
        }
        let start = self.len;
        let samples = self.append(count)?.iter_mut().rev();
        for (sample, &value) in samples.zip(column.iter().step_by(stride)) {
            *sample = value.widen();
        }
        self.found(start)
    }

    /// Sets every reference of a block of this size at once.
    ///
    /// # Errors
    ///
    /// [`Error::Buffer`] if a slice is shorter than its counts need, or a count is above the
    /// block's side.
    #[inline(always)]
    pub fn surround<S: Sample>(
        &mut self,
        size: crate::BlockSize,
        sides: &IntraSides<'_, S>,
    ) -> Result<(), Error> {
        match size.side() {
            4 => self.set_sides::<S, 4>(sides),
            8 => self.set_sides::<S, 8>(sides),
            16 => self.set_sides::<S, 16>(sides),
            _ => self.set_sides::<S, 32>(sides),
        }
    }

    #[inline]
    fn set_sides<S: Sample, const N: usize>(
        &mut self,
        sides: &IntraSides<'_, S>,
    ) -> Result<(), Error> {
        let IntraSides {
            column,
            stride,
            below,
            corner,
            row,
            beyond,
        } = *sides;
        if stride == 0 || below > N {
            return Err(Error::Buffer);
        }
        let last = (N + below - 1).checked_mul(stride);
        if last.is_none_or(|last| last >= column.len()) {
            return Err(Error::Buffer);
        }
        let samples = self.samples.get_mut(..4 * N + 1).ok_or(Error::Buffer)?;
        let (after, samples) = samples.split_first_chunk_mut::<N>().ok_or(Error::Buffer)?;
        let (left, samples) = samples.split_first_chunk_mut::<N>().ok_or(Error::Buffer)?;
        let (first, samples) = samples.split_first_mut().ok_or(Error::Buffer)?;
        let (above, right) = samples.split_first_chunk_mut::<N>().ok_or(Error::Buffer)?;

        let mut column = column.iter().step_by(stride);
        for (sample, &value) in left.iter_mut().rev().zip(&mut column) {
            *sample = value.widen();
        }
        if below == N {
            for (sample, &value) in after.iter_mut().rev().zip(column) {
                *sample = value.widen();
            }
        } else {
            let (missing, available) =
                after.split_at_mut_checked(N - below).ok_or(Error::Buffer)?;
            for (sample, &value) in available.iter_mut().rev().zip(column) {
                *sample = value.widen();
            }
            let nearest = available.first().or(left.first()).ok_or(Error::Buffer)?;
            missing.fill(*nearest);
        }

        *first = corner.widen();
        let (near, far) = row.split_first_chunk::<N>().ok_or(Error::Buffer)?;
        S::widen_row(near, above);
        if beyond == N {
            S::widen_row(far.first_chunk::<N>().ok_or(Error::Buffer)?, right);
        } else {
            let (available, missing) = right.split_at_mut_checked(beyond).ok_or(Error::Buffer)?;
            S::widen_row(far.get(..beyond).ok_or(Error::Buffer)?, available);
            let nearest = available.last().or(above.last()).ok_or(Error::Buffer)?;
            missing.fill(*nearest);
        }

        self.previous = *right.last().ok_or(Error::Buffer)?;
        self.found = true;
        self.len = 4 * N + 1;
        Ok(())
    }

    #[inline]
    fn append(&mut self, count: usize) -> Result<&mut [u16], Error> {
        let samples = self
            .samples
            .get_mut(self.len..)
            .and_then(|samples| samples.get_mut(..count))
            .ok_or(Error::Buffer)?;
        self.len += count;
        Ok(samples)
    }

    /// Takes the substitute for later missing references from the run at `start`, and at the
    /// first available run also substitutes the missing references before it.
    #[inline]
    fn found(&mut self, start: usize) -> Result<(), Error> {
        let (missing, run) = self
            .samples
            .get_mut(..self.len)
            .and_then(|samples| samples.split_at_mut_checked(start))
            .ok_or(Error::Buffer)?;
        if let (Some(&first), Some(&last)) = (run.first(), run.last()) {
            if !self.found {
                missing.fill(first);
                self.found = true;
            }
            self.previous = last;
        }
        Ok(())
    }
}

/// Predicts a square block using H.265 8.4.4.2, including reference filtering.
///
/// References after the first `4*N+1` are not read, but an available one already replaced the
/// missing references before it if they were all missing. Available samples must fit `depth`,
/// which only builds with debug assertions verify.
/// Output padding is unchanged. Invalid inputs are rejected before output writes.
pub fn predict_intra<S: Sample>(
    config: IntraPrediction,
    references: &IntraReferences,
    mut output: BlockMut<'_, S>,
) -> Result<(), Error> {
    config.depth.check::<S>()?;
    let n = output.size.side();
    let used = references.samples().get(..4 * n + 1).ok_or(Error::Buffer)?;
    if crate::domain::refuses(used, config.depth.max_sample()) {
        return Err(Error::Sample);
    }
    let filtered;
    let p = if smooths(config, n) {
        filtered = smooth(config, &references.samples, n)?;
        &filtered
    } else {
        &references.samples
    };
    match n {
        4 => predict::<S, 4>(config, p, &mut output),
        8 => predict::<S, 8>(config, p, &mut output),
        16 => predict::<S, 16>(config, p, &mut output),
        _ => predict::<S, 32>(config, p, &mut output),
    }
}

type References = [u16; crate::REFERENCE_SAMPLES];
type MainReference = [u16; 98];

/// The references and their filtered copy, the left column, the projected reference and
/// the transposed block of a horizontal mode.
const SCRATCH_BYTES: usize = core::mem::size_of::<IntraReferences>()
    + core::mem::size_of::<References>()
    + core::mem::size_of::<[u16; 32]>()
    + core::mem::size_of::<MainReference>()
    + core::mem::size_of::<[[u16; 32]; 32]>();
const _: () = assert!(SCRATCH_BYTES <= crate::SCRATCH_BYTES);

#[inline]
fn smooths(config: IntraPrediction, n: usize) -> bool {
    let mode = i32::from(config.mode.number());
    let distance = mode.abs_diff(26).min(mode.abs_diff(10));
    let threshold = match n {
        8 => 7,
        16 => 1,
        _ => 0,
    };
    config.component == Component::Luma && mode != 1 && n != 4 && distance > threshold
}

/// Filters every reference but the first and last, by 8.4.4.2.3.
#[inline]
fn smooth(config: IntraPrediction, original: &References, n: usize) -> Result<References, Error> {
    let mut p = *original;
    let [first, quarter, corner, middle, last] = [
        get(original, 0)?,
        get(original, n)?,
        get(original, 2 * n)?,
        get(original, 3 * n)?,
        get(original, 4 * n)?,
    ];
    let flat = |end: u16, middle: u16| {
        (i32::from(corner) + i32::from(end) - 2 * i32::from(middle)).abs()
            < (1 << (config.depth.bits() - 5))
    };
    if config.strong_smoothing && n == 32 && flat(last, middle) && flat(first, quarter) {
        let (left, above) = p.split_at_mut_checked(65).ok_or(Error::Buffer)?;
        for (distance, sample) in (0..64u16).zip(left.iter_mut().rev()) {
            *sample = ((64 - distance) * corner + distance * first + 32) >> 6;
        }
        for (distance, sample) in (1..64u16).zip(above) {
            *sample = ((64 - distance) * corner + distance * last + 32) >> 6;
        }
        return Ok(p);
    }
    let after = original.get(2..=4 * n).ok_or(Error::Buffer)?;
    let centre = original.get(1..).ok_or(Error::Buffer)?;
    let filtered = p.get_mut(1..).ok_or(Error::Buffer)?;
    for (((sample, &a), &b), &c) in filtered.iter_mut().zip(original).zip(centre).zip(after) {
        *sample = (a + 2 * b + c + 2) >> 2;
    }
    Ok(p)
}

fn row<const N: usize>(samples: &[u16], start: usize) -> Result<&[u16; N], Error> {
    samples
        .get(start..)
        .and_then(|samples| samples.first_chunk())
        .ok_or(Error::Buffer)
}

/// Every weighted sum below stays under 65,536: the weights of one sample add up to at most
/// 64, rounding adds at most 32, and samples are at most 1,023.
fn predict<S: Sample, const N: usize>(
    config: IntraPrediction,
    p: &References,
    output: &mut BlockMut<'_, S>,
) -> Result<(), Error> {
    let c = 2 * N;
    let shift = N.ilog2() + 1;
    let mode = config.mode.number();
    let luma_boundary = config.component == Component::Luma && N < 32;
    let top: &[u16; N] = row(p, c + 1)?;
    let mut left = [0; N];
    for (sample, &reference) in left.iter_mut().rev().zip(row::<N>(p, c - N)?) {
        *sample = reference;
    }
    let stride = output.stride;
    let mut rows = output
        .data
        .chunks_mut(stride)
        .filter_map(|row| row.first_chunk_mut::<N>());
    match mode {
        0 => {
            let right = get(p, c + N + 1)?;
            let bottom = get(p, c - N - 1)?;
            for (y, (row, &left)) in rows.zip(&left).enumerate() {
                let y = y as u16;
                let n = N as u16;
                for (x, (sample, &above)) in (0..n).zip(row.iter_mut().zip(top)) {
                    let sum = (n - 1 - x) * left
                        + (x + 1) * right
                        + (n - 1 - y) * above
                        + (y + 1) * bottom
                        + n;
                    *sample = S::narrow(sum >> shift);
                }
            }
        }
        1 => {
            let sum: u32 = top.iter().chain(&left).map(|&v| u32::from(v)).sum();
            let dc = ((sum + N as u32) >> shift) as u16;
            for (row, &left) in rows.by_ref().zip(&left) {
                row.fill(S::narrow(dc));
                if let (true, Some(sample)) = (luma_boundary, row.first_mut()) {
                    *sample = S::narrow((left + 3 * dc + 2) >> 2);
                }
            }
            if luma_boundary {
                let first: &mut [S; N] = output.data.first_chunk_mut().ok_or(Error::Buffer)?;
                for (sample, &above) in first.iter_mut().zip(top) {
                    *sample = S::narrow((above + 3 * dc + 2) >> 2);
                }
                let ends = get(&left, 0)? + get(top, 0)?;
                *first.first_mut().ok_or(Error::Buffer)? = S::narrow((ends + 2 * dc + 2) >> 2);
            }
        }
        _ => {
            let reference = main_reference::<N>(p, mode)?;
            let angle = angle(mode);
            let line = |position: usize, samples: &mut [S; N]| -> Result<(), Error> {
                let delta = (position as i32 + 1) * angle;
                let first = (N as i32 + (delta >> 5) + 1) as usize;
                let fraction = (delta & 31) as u16;
                let near: &[u16; N] = row(&reference, first)?;
                let far: &[u16; N] = row(&reference, first + 1)?;
                for ((sample, &near), &far) in samples.iter_mut().zip(near).zip(far) {
                    *sample = S::narrow(((32 - fraction) * near + fraction * far + 16) >> 5);
                }
                Ok(())
            };
            if mode >= 18 {
                for (y, row) in rows.take(N).enumerate() {
                    line(y, row)?;
                }
            } else {
                let mut columns = [[S::default(); N]; N];
                for (x, column) in columns.iter_mut().enumerate() {
                    line(x, column)?;
                }
                for (y, row) in rows.take(N).enumerate() {
                    for (sample, column) in row.iter_mut().zip(&columns) {
                        *sample = get(column, y)?;
                    }
                }
            }
            if luma_boundary && (mode == 26 || mode == 10) {
                let corner = i32::from(get(p, c)?);
                let edge = |sample: u16, side: u16| {
                    let value = i32::from(sample) + ((i32::from(side) - corner) >> 1);
                    S::narrow(config.depth.clip(i64::from(value)))
                };
                if mode == 26 {
                    let above = get(top, 0)?;
                    for (row, &left) in output.data.chunks_mut(stride).zip(&left) {
                        *row.first_mut().ok_or(Error::Buffer)? = edge(above, left);
                    }
                } else {
                    let left = get(&left, 0)?;
                    for (sample, &above) in output.data.iter_mut().zip(top) {
                        *sample = edge(left, above);
                    }
                }
            }
        }
    }
    Ok(())
}

/// Projects both edges on the prediction direction. Index `N` holds the corner. The entry
/// after the last reference is read only with weight zero.
#[inline]
fn main_reference<const N: usize>(p: &References, mode: u8) -> Result<MainReference, Error> {
    let c = 2 * N;
    let mut reference = [0; 98];
    let positive = reference.get_mut(N..=3 * N).ok_or(Error::Buffer)?;
    if mode >= 18 {
        positive.copy_from_slice(p.get(c..=4 * N).ok_or(Error::Buffer)?);
    } else {
        let edge = p.get(..=c).ok_or(Error::Buffer)?;
        for (sample, &value) in positive.iter_mut().zip(edge.iter().rev()) {
            *sample = value;
        }
    }
    for index in ((N as i32 * angle(mode)) >> 5) + 1..0 {
        *reference
            .get_mut((N as i32 + index) as usize)
            .ok_or(Error::Buffer)? = angular_ref(p, c as i32, mode, index)?;
    }
    Ok(reference)
}

#[cfg(any(test, feature = "test-support"))]
#[doc(hidden)]
pub fn predict_intra_reference(
    config: IntraPrediction,
    references: &[Option<u16>],
    mut output: BlockMut<'_, u16>,
) -> Result<(), Error> {
    let p = reference_samples_reference(config, references, output.size)?;
    prediction_samples_reference(config, &p, &mut output)
}

#[cfg(any(test, feature = "test-support"))]
fn reference_samples_reference(
    config: IntraPrediction,
    references: &[Option<u16>],
    size: crate::BlockSize,
) -> Result<[i32; crate::REFERENCE_SAMPLES], Error> {
    let n = size.side();
    let count = 4 * n + 1;
    let references = references.get(..count).ok_or(Error::Buffer)?;
    if references
        .iter()
        .flatten()
        .any(|&v| v > config.depth.max_sample())
    {
        return Err(Error::Sample);
    }
    let mut p = [0_i32; crate::REFERENCE_SAMPLES];
    let mut previous = references
        .iter()
        .flatten()
        .next()
        .copied()
        .unwrap_or(1 << (config.depth.bits() - 1));
    for (reference, sample) in references.iter().zip(p.iter_mut()) {
        previous = reference.unwrap_or(previous);
        *sample = i32::from(previous);
    }
    let c = 2 * n;
    let mode = config.mode.number();
    let luma = config.component == Component::Luma;
    let distance = i32::from(mode)
        .abs_diff(26)
        .min(i32::from(mode).abs_diff(10));
    let threshold = match n {
        8 => 7,
        16 => 1,
        _ => 0,
    };
    if luma && mode != 1 && n != 4 && distance > threshold {
        let original = p;
        let corner = get(&original, c)?;
        let strong = config.strong_smoothing
            && n == 32
            && (corner + get(&original, 4 * n)? - 2 * get(&original, c + n)?).abs()
                < (1 << (config.depth.bits() - 5))
            && (corner + get(&original, 0)? - 2 * get(&original, n)?).abs()
                < (1 << (config.depth.bits() - 5));
        for i in 1..4 * n {
            let value = if strong {
                let (distance, endpoint) = if i < c {
                    (c - i, get(&original, 0)?)
                } else {
                    (i - c, get(&original, 4 * n)?)
                };
                ((64 - distance as i32) * corner + distance as i32 * endpoint + 32) >> 6
            } else {
                (get(&original, i - 1)? + 2 * get(&original, i)? + get(&original, i + 1)? + 2) >> 2
            };
            *p.get_mut(i).ok_or(Error::Buffer)? = value;
        }
    }
    Ok(p)
}

#[cfg(any(test, feature = "test-support"))]
fn prediction_samples_reference(
    config: IntraPrediction,
    p: &[i32],
    output: &mut BlockMut<'_, u16>,
) -> Result<(), Error> {
    let n = output.size.side();
    let c = 2 * n;
    let mode = config.mode.number();
    let luma = config.component == Component::Luma;
    let mut sum = n as i32;
    for i in 0..n {
        sum += get(p, c - 1 - i)? + get(p, c + 1 + i)?;
    }
    let dc = sum >> (output.size.log2() + 1);
    for y in 0..n {
        for x in 0..n {
            let top = get(p, c + 1 + x)?;
            let left = get(p, c - 1 - y)?;
            let value = match mode {
                0 => {
                    ((n - 1 - x) as i32 * left
                        + (x + 1) as i32 * get(p, c + n + 1)?
                        + (n - 1 - y) as i32 * top
                        + (y + 1) as i32 * get(p, c - n - 1)?
                        + n as i32)
                        >> (output.size.log2() + 1)
                }
                1 if luma && n < 32 && x == 0 && y == 0 => (left + 2 * dc + top + 2) >> 2,
                1 if luma && n < 32 && y == 0 => (top + 3 * dc + 2) >> 2,
                1 if luma && n < 32 && x == 0 => (left + 3 * dc + 2) >> 2,
                1 => dc,
                26 if luma && n < 32 && x == 0 => top + ((left - get(p, c)?) >> 1),
                10 if luma && n < 32 && y == 0 => left + ((top - get(p, c)?) >> 1),
                _ => {
                    let (position, along) = if mode >= 18 { (y, x) } else { (x, y) };
                    let delta = (position as i32 + 1) * angle(mode);
                    let index = along as i32 + (delta >> 5) + 1;
                    let fraction = delta & 31;
                    let first = angular_ref(p, c as i32, mode, index)?;
                    if fraction == 0 {
                        first
                    } else {
                        ((32 - fraction) * first
                            + fraction * angular_ref(p, c as i32, mode, index + 1)?
                            + 16)
                            >> 5
                    }
                }
            };
            output.put(x, y, config.depth.clip(i64::from(value)))?;
        }
    }
    Ok(())
}
