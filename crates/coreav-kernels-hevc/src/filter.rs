use crate::{BitDepth, Error, Sample};

/// Normative boundary filtering strength under H.265 clause 8.7.2.4.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BoundaryStrength {
    /// No filtering.
    Zero,
    /// A residual or reference/motion discontinuity between inter blocks.
    One,
    /// At least one side uses intra prediction.
    Two,
}

impl BoundaryStrength {
    /// Returns the normative value in 0..=2.
    pub const fn value(self) -> u8 {
        match self {
            Self::Zero => 0,
            Self::One => 1,
            Self::Two => 2,
        }
    }
}

/// Table 8-12 by Q, without the bit depth scale.
static BETA: [u8; 52] = [
    0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15, 16, 17, 18,
    20, 22, 24, 26, 28, 30, 32, 34, 36, 38, 40, 42, 44, 46, 48, 50, 52, 54, 56, 58, 60, 62, 64,
];

/// Table 8-12 by Q, without the bit depth scale.
static TC: [u8; 54] = [
    0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 1, 1, 1, 1, 1, 1, 1, 1, 1, 2, 2, 2, 2, 3,
    3, 3, 3, 4, 4, 4, 5, 5, 6, 6, 7, 8, 9, 10, 11, 13, 14, 16, 18, 20, 22, 24,
];

#[inline]
pub(super) fn thresholds(
    depth: BitDepth,
    qp: i32,
    offsets: [i32; 2],
    strength: BoundaryStrength,
) -> Result<(i32, i32), Error> {
    let [beta_offset, tc_offset] = offsets;
    let bits = depth.bits() - 8;
    let valid = |offset: i32| (-6..=6).contains(&offset);
    if !(-6 * i32::from(bits)..=51).contains(&qp) || !valid(beta_offset) || !valid(tc_offset) {
        return Err(Error::Qp);
    }
    let index = (qp + 2 * beta_offset).clamp(0, 51) as usize;
    let beta = BETA.get(index).map_or(0, |&beta| i32::from(beta));
    Ok((
        beta << bits,
        tc(qp + 2 * (i32::from(strength.value()) - 1) + 2 * tc_offset) << bits,
    ))
}

#[inline]
pub(super) fn tc(index: i32) -> i32 {
    TC.get(index.clamp(0, 53) as usize)
        .map_or(0, |&tc| i32::from(tc))
}

pub(super) fn curvature(line: [u16; 8]) -> [i32; 2] {
    let [_, p2, p1, p0, q0, q1, q2, _] = line.map(i32::from);
    [(p2 - 2 * p1 + p0).abs(), (q2 - 2 * q1 + q0).abs()]
}

pub(super) fn strong(line: [u16; 8], beta: i32, tc: i32) -> bool {
    let [p3, _, _, p0, q0, _, _, q3] = line.map(i32::from);
    let [dp, dq] = curvature(line);
    2 * (dp + dq) < beta >> 2
        && (p3 - p0).abs() + (q0 - q3).abs() < beta >> 3
        && (p0 - q0).abs() < (5 * tc + 1) >> 1
}

/// Filters four intra luma edge lines, each ordered p3,p2,p1,p0,q0,q1,q2,q3.
/// `qp` is the rounded mean of the two luma QPs; protected sides retain their input.
pub fn deblock_luma(
    depth: BitDepth,
    edge: [[u16; 8]; 4],
    qp: i32,
    offsets: [i32; 2],
    protected: [bool; 2],
) -> Result<[[u16; 8]; 4], Error> {
    deblock_luma_with_strength(depth, edge, qp, offsets, BoundaryStrength::Two, protected)
}

/// Filters four luma edge lines with the supplied normative boundary strength.
/// QP, offsets and samples are validated even when strength is zero.
pub fn deblock_luma_with_strength(
    depth: BitDepth,
    edge: [[u16; 8]; 4],
    qp: i32,
    offsets: [i32; 2],
    strength: BoundaryStrength,
    protected: [bool; 2],
) -> Result<[[u16; 8]; 4], Error> {
    if crate::domain::exceeds(edge.as_flattened(), depth.max_sample()) {
        return Err(Error::Sample);
    }
    let segment = EdgeSegment::luma(depth, qp, offsets, strength, protected)?;
    let mut lines = edge;
    deblock_luma_run(
        depth,
        lines.as_flattened_mut(),
        8,
        EdgeAxis::Vertical,
        &[segment],
    )?;
    Ok(lines)
}

#[cfg(any(test, feature = "test-support"))]
#[doc(hidden)]
pub fn deblock_luma_scalar(
    depth: BitDepth,
    edge: [[u16; 8]; 4],
    qp: i32,
    offsets: [i32; 2],
    strength: BoundaryStrength,
    protected: [bool; 2],
) -> Result<[[u16; 8]; 4], Error> {
    if crate::domain::exceeds(edge.as_flattened(), depth.max_sample()) {
        return Err(Error::Sample);
    }
    let (beta, tc) = thresholds(depth, qp, offsets, strength)?;
    if strength == BoundaryStrength::Zero {
        return Ok(edge);
    }
    luma_lines(depth, edge, [beta, tc], protected)
}

fn luma_lines(
    depth: BitDepth,
    edge: [[u16; 8]; 4],
    [beta, tc]: [i32; 2],
    protected: [bool; 2],
) -> Result<[[u16; 8]; 4], Error> {
    let first = *edge.first().ok_or(Error::Buffer)?;
    let last = *edge.last().ok_or(Error::Buffer)?;
    let [dp0, dq0] = curvature(first);
    let [dp3, dq3] = curvature(last);
    let dp = dp0 + dp3;
    let dq = dq0 + dq3;
    if dp + dq >= beta {
        return Ok(edge);
    }
    let strong = strong(first, beta, tc) && strong(last, beta, tc);
    let secondary = (beta + (beta >> 1)) >> 3;
    let mut result = edge;
    for (destination, original) in result.iter_mut().zip(edge) {
        let [p3, p2, p1, p0, q0, q1, q2, q3] = original.map(i32::from);
        let values = if strong {
            [
                p3,
                ((2 * p3 + 3 * p2 + p1 + p0 + q0 + 4) >> 3).clamp(p2 - 2 * tc, p2 + 2 * tc),
                ((p2 + p1 + p0 + q0 + 2) >> 2).clamp(p1 - 2 * tc, p1 + 2 * tc),
                ((p2 + 2 * p1 + 2 * p0 + 2 * q0 + q1 + 4) >> 3).clamp(p0 - 2 * tc, p0 + 2 * tc),
                ((p1 + 2 * p0 + 2 * q0 + 2 * q1 + q2 + 4) >> 3).clamp(q0 - 2 * tc, q0 + 2 * tc),
                ((p0 + q0 + q1 + q2 + 2) >> 2).clamp(q1 - 2 * tc, q1 + 2 * tc),
                ((p0 + q0 + q1 + 3 * q2 + 2 * q3 + 4) >> 3).clamp(q2 - 2 * tc, q2 + 2 * tc),
                q3,
            ]
        } else {
            let delta = (9 * (q0 - p0) - 3 * (q1 - p1) + 8) >> 4;
            if delta.abs() >= 10 * tc {
                continue;
            }
            let delta = delta.clamp(-tc, tc);
            let half = tc >> 1;
            [
                p3,
                p2,
                p1 + if dp < secondary {
                    ((((p2 + p0 + 1) >> 1) - p1 + delta) >> 1).clamp(-half, half)
                } else {
                    0
                },
                p0 + delta,
                q0 - delta,
                q1 + if dq < secondary {
                    ((((q2 + q0 + 1) >> 1) - q1 - delta) >> 1).clamp(-half, half)
                } else {
                    0
                },
                q2,
                q3,
            ]
        };
        for (index, (sample, value)) in destination.iter_mut().zip(values).enumerate() {
            if !protected
                .get(usize::from(index >= 4))
                .copied()
                .ok_or(Error::Buffer)?
            {
                *sample = depth.clip(i64::from(value));
            }
        }
    }
    Ok(result)
}

/// Filters four chroma edge lines ordered p1,p0,q0,q1.
/// `qp` includes only the averaged luma QP and picture-level chroma offset.
pub fn deblock_chroma(
    depth: BitDepth,
    edge: [[u16; 4]; 4],
    qp: i32,
    tc_offset: i32,
    protected: [bool; 2],
) -> Result<[[u16; 4]; 4], Error> {
    let segment = EdgeSegment::chroma(depth, qp, tc_offset, protected)?;
    if crate::domain::exceeds(edge.as_flattened(), depth.max_sample()) {
        return Err(Error::Sample);
    }
    let mut lines = edge;
    deblock_chroma_run(
        depth,
        lines.as_flattened_mut(),
        4,
        EdgeAxis::Vertical,
        &[segment],
    )?;
    Ok(lines)
}

#[cfg(any(test, feature = "test-support"))]
#[doc(hidden)]
pub fn deblock_chroma_scalar(
    depth: BitDepth,
    edge: [[u16; 4]; 4],
    qp: i32,
    tc_offset: i32,
    protected: [bool; 2],
) -> Result<[[u16; 4]; 4], Error> {
    if !(-24..=63).contains(&qp) || !(-6..=6).contains(&tc_offset) {
        return Err(Error::Qp);
    }
    if crate::domain::exceeds(edge.as_flattened(), depth.max_sample()) {
        return Err(Error::Sample);
    }
    let qp = crate::chroma_qp_index(qp)?;
    let tc = tc(qp + 2 + 2 * tc_offset) << (depth.bits() - 8);
    Ok(chroma_lines(depth, edge, tc, protected))
}

fn chroma_lines(
    depth: BitDepth,
    edge: [[u16; 4]; 4],
    tc: i32,
    [protect_p, protect_q]: [bool; 2],
) -> [[u16; 4]; 4] {
    edge.map(|line| {
        let [p1, p0, q0, q1] = line.map(i32::from);
        let delta = ((4 * (q0 - p0) + p1 - q1 + 4) >> 3).clamp(-tc, tc);
        [
            p1 as u16,
            if protect_p {
                p0 as u16
            } else {
                depth.clip(i64::from(p0 + delta))
            },
            if protect_q {
                q0 as u16
            } else {
                depth.clip(i64::from(q0 - delta))
            },
            q1 as u16,
        ]
    })
}

/// Orientation of the block boundary that a run of segments follows.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum EdgeAxis {
    /// Boundaries between horizontal neighbours, eight samples apart, over four lines.
    Vertical,
    /// One boundary between vertical neighbours, cut into four-sample segments.
    Horizontal,
}

/// Effective filter parameters for four adjacent lines across one boundary.
#[derive(Clone, Copy, Debug)]
pub struct EdgeSegment {
    pub(crate) beta: i16,
    pub(crate) tc: i16,
    pub(crate) strength: BoundaryStrength,
    pub(crate) protected: [bool; 2],
}

impl EdgeSegment {
    /// Leaves its samples unread and unchanged.
    pub const SKIP: Self = Self {
        beta: 0,
        tc: 0,
        strength: BoundaryStrength::Zero,
        protected: [false; 2],
    };

    /// Derives luma parameters from the rounded mean QP of both sides.
    #[inline]
    pub fn luma(
        depth: BitDepth,
        qp: i32,
        offsets: [i32; 2],
        strength: BoundaryStrength,
        protected: [bool; 2],
    ) -> Result<Self, Error> {
        let (beta, tc) = thresholds(depth, qp, offsets, strength)?;
        if strength == BoundaryStrength::Zero || beta == 0 || tc == 0 || protected == [true; 2] {
            return Ok(Self::SKIP);
        }
        Ok(Self {
            beta: beta as i16,
            tc: tc as i16,
            strength,
            protected,
        })
    }

    /// Derives chroma parameters for a boundary of strength two.
    /// `qp` includes only the averaged luma QP and picture-level chroma offset.
    #[inline]
    pub fn chroma(
        depth: BitDepth,
        qp: i32,
        tc_offset: i32,
        protected: [bool; 2],
    ) -> Result<Self, Error> {
        if !(-24..=63).contains(&qp) || !(-6..=6).contains(&tc_offset) {
            return Err(Error::Qp);
        }
        let tc = tc(crate::chroma_qp_index(qp)? + 2 + 2 * tc_offset) << (depth.bits() - 8);
        if tc == 0 || protected == [true; 2] {
            return Ok(Self::SKIP);
        }
        Ok(Self {
            beta: 0,
            tc: tc as i16,
            strength: BoundaryStrength::Two,
            protected,
        })
    }

    pub(crate) const fn active(self) -> bool {
        self.tc != 0
    }
}

#[inline]
pub(crate) fn check_run(
    length: usize,
    stride: usize,
    axis: EdgeAxis,
    taps: usize,
    segments: usize,
) -> Result<(), Error> {
    if segments == 0 {
        return Ok(());
    }
    let (lines, width) = match axis {
        EdgeAxis::Vertical => (
            4,
            segments
                .checked_mul(8)
                .and_then(|n| n.checked_sub(8 - taps)),
        ),
        EdgeAxis::Horizontal => (taps, segments.checked_mul(4)),
    };
    let width = width.filter(|&n| n <= stride).ok_or(Error::Buffer)?;
    stride
        .checked_mul(lines - 1)
        .and_then(|n| n.checked_add(width))
        .filter(|&n| n <= length)
        .map(|_| ())
        .ok_or(Error::Buffer)
}

fn filter_run<S: Sample, const TAPS: usize>(
    depth: BitDepth,
    samples: &mut [S],
    stride: usize,
    axis: EdgeAxis,
    segments: &[EdgeSegment],
    filter: impl Fn([[u16; TAPS]; 4], EdgeSegment) -> Result<[[u16; TAPS]; 4], Error>,
) -> Result<[u64; 3], Error> {
    depth.check::<S>()?;
    check_run(samples.len(), stride, axis, TAPS, segments.len())?;
    let mut changed = [0; 3];
    for (index, &segment) in segments.iter().enumerate() {
        if !segment.active() {
            continue;
        }
        let (first, lines, length) = match axis {
            EdgeAxis::Vertical => (index * 8, 4, TAPS),
            EdgeAxis::Horizontal => (index * 4, TAPS, 4),
        };
        let place = |line, offset| match axis {
            EdgeAxis::Vertical => [line, offset],
            EdgeAxis::Horizontal => [offset, line],
        };
        let block = samples
            .get_mut(first..first + (lines - 1) * stride + length)
            .ok_or(Error::Buffer)?;
        let mut edge = [[0; TAPS]; 4];
        for (line, row) in block.chunks(stride).enumerate() {
            for (offset, &value) in row.iter().take(length).enumerate() {
                let [row, column] = place(line, offset);
                if let Some(sample) = edge.get_mut(row).and_then(|row| row.get_mut(column)) {
                    *sample = value.widen();
                }
            }
        }
        if crate::domain::refuses(edge.as_flattened(), depth.max_sample()) {
            return Err(Error::Sample);
        }
        let result = filter(edge, segment)?;
        if result == edge {
            continue;
        }
        let total = changed
            .get_mut(usize::from(segment.strength.value()))
            .ok_or(Error::Buffer)?;
        for (line, row) in block.chunks_mut(stride).enumerate() {
            for (offset, target) in row.iter_mut().take(length).enumerate() {
                let [row, column] = place(line, offset);
                if let Some(&value) = result.get(row).and_then(|row| row.get(column)) {
                    let value = S::narrow(value);
                    *total += u64::from(cfg!(debug_assertions) && *target != value);
                    *target = value;
                }
            }
        }
    }
    Ok(changed)
}

/// Filters a run of luma segments in place and returns changed samples by strength.
///
/// `samples` starts four samples before the first boundary: segment `i` covers columns
/// `8 * i..8 * i + 8` of four lines on a vertical axis, and columns `4 * i..4 * i + 4`
/// of eight lines on a horizontal one. Samples must fit the depth: with debug assertions,
/// one that does not refuses the run if its segment is active, and segments already filtered
/// stay written. Without debug assertions samples are not checked and the counts are zero.
pub fn deblock_luma_run<S: Sample>(
    depth: BitDepth,
    samples: &mut [S],
    stride: usize,
    axis: EdgeAxis,
    segments: &[EdgeSegment],
) -> Result<[u64; 3], Error> {
    depth.check::<S>()?;
    #[cfg(all(not(feature = "scalar"), target_arch = "x86_64"))]
    if let Some(avx2) = crate::simd::Avx2::detect() {
        return avx2.deblock_luma(depth, samples, stride, axis, segments);
    }
    deblock_luma_run_scalar(depth, samples, stride, axis, segments)
}

#[doc(hidden)]
pub fn deblock_luma_run_scalar<S: Sample>(
    depth: BitDepth,
    samples: &mut [S],
    stride: usize,
    axis: EdgeAxis,
    segments: &[EdgeSegment],
) -> Result<[u64; 3], Error> {
    filter_run::<S, 8>(depth, samples, stride, axis, segments, |edge, segment| {
        luma_lines(
            depth,
            edge,
            [i32::from(segment.beta), i32::from(segment.tc)],
            segment.protected,
        )
    })
}

/// Filters a run of chroma segments in place and returns the changed-sample count.
///
/// `samples` starts two samples before the first boundary: segment `i` covers columns
/// `8 * i..8 * i + 4` of four lines on a vertical axis, and columns `4 * i..4 * i + 4`
/// of four lines on a horizontal one. Refusals and counts follow [`deblock_luma_run`].
pub fn deblock_chroma_run<S: Sample>(
    depth: BitDepth,
    samples: &mut [S],
    stride: usize,
    axis: EdgeAxis,
    segments: &[EdgeSegment],
) -> Result<u64, Error> {
    depth.check::<S>()?;
    #[cfg(all(not(feature = "scalar"), target_arch = "x86_64"))]
    if let Some(avx2) = crate::simd::Avx2::detect() {
        return avx2.deblock_chroma(depth, samples, stride, axis, segments);
    }
    deblock_chroma_run_scalar(depth, samples, stride, axis, segments)
}

#[doc(hidden)]
pub fn deblock_chroma_run_scalar<S: Sample>(
    depth: BitDepth,
    samples: &mut [S],
    stride: usize,
    axis: EdgeAxis,
    segments: &[EdgeSegment],
) -> Result<u64, Error> {
    let [_, _, changed] =
        filter_run::<S, 4>(depth, samples, stride, axis, segments, |edge, segment| {
            Ok(chroma_lines(
                depth,
                edge,
                i32::from(segment.tc),
                segment.protected,
            ))
        })?;
    Ok(changed)
}

/// SAO classification inputs gathered from the unmodified deblocked component.
#[derive(Clone, Copy, Debug)]
pub enum SaoClass {
    /// Starting band position in 0..32.
    Band(u8),
    /// The two available neighbours for an edge orientation.
    Edge([u16; 2]),
}

/// Applies four decoded SAO offsets to one unprotected sample.
pub fn sao_sample(
    depth: BitDepth,
    sample: u16,
    offsets: [i16; 4],
    class: SaoClass,
) -> Result<u16, Error> {
    let maximum = (1i16 << (depth.bits() - 5)) - 1;
    if sample > depth.max_sample() || offsets.into_iter().any(|v| v < -maximum || v > maximum) {
        return Err(Error::Sample);
    }
    let index = match class {
        SaoClass::Band(position) => {
            if position >= 32 {
                return Err(Error::Sample);
            }
            let index = ((sample >> (depth.bits() - 5)) + 32 - u16::from(position)) & 31;
            if index >= 4 {
                return Ok(sample);
            }
            index as usize
        }
        SaoClass::Edge([a, b]) => {
            if a > depth.max_sample() || b > depth.max_sample() {
                return Err(Error::Sample);
            }
            let sign = (i32::from(sample) - i32::from(a)).signum()
                + (i32::from(sample) - i32::from(b)).signum();
            match sign {
                -2 => 0,
                -1 => 1,
                0 => return Ok(sample),
                1 => 2,
                _ => 3,
            }
        }
    };
    Ok(depth.clip(i64::from(sample) + i64::from(*offsets.get(index).ok_or(Error::Buffer)?)))
}

/// Validated band offsets shared by a complete SAO block.
#[derive(Clone, Copy, Debug)]
pub struct SaoBand {
    depth: BitDepth,
    offsets: [i16; 4],
    position: u8,
}

impl SaoBand {
    /// Validates the four offsets and the starting band position.
    pub fn new(depth: BitDepth, offsets: [i16; 4], position: u8) -> Result<Self, Error> {
        sao_sample(depth, 0, offsets, SaoClass::Band(position))?;
        Ok(Self {
            depth,
            offsets,
            position,
        })
    }

    /// Filters an in-place row and returns its changed-sample count, or zero without debug
    /// assertions.
    /// Every sample is validated before any output is written.
    pub fn apply<S: Sample>(self, samples: &mut [S]) -> Result<u64, Error> {
        if crate::domain::exceeds(samples, self.depth.max_sample()) {
            return Err(Error::Sample);
        }
        let size = [samples.len(), 1];
        self.apply_rows(samples, samples.len(), size)
    }

    /// Filters `[width, height]` samples in place and returns the changed-sample count, or zero
    /// without debug assertions.
    /// Samples must fit the depth: with debug assertions, one that does not refuses the block,
    /// whose samples are then unspecified. Without them samples are not checked.
    pub fn apply_rows<S: Sample>(
        self,
        samples: &mut [S],
        stride: usize,
        size: [usize; 2],
    ) -> Result<u64, Error> {
        self.depth.check::<S>()?;
        #[cfg(all(not(feature = "scalar"), target_arch = "x86_64"))]
        if let Some(avx2) = crate::simd::Avx2::detect() {
            return avx2.sao_band(
                self.depth,
                samples,
                stride,
                size,
                self.offsets,
                self.position,
            );
        }
        self.apply_rows_scalar(samples, stride, size)
    }

    #[doc(hidden)]
    pub fn apply_rows_scalar<S: Sample>(
        self,
        samples: &mut [S],
        stride: usize,
        size: [usize; 2],
    ) -> Result<u64, Error> {
        self.depth.check::<S>()?;
        check_block(samples.len(), stride, size)?;
        if size.contains(&0) {
            return Ok(0);
        }
        let mut changed = 0;
        for y in 0..size[1] {
            let row = samples
                .get_mut(y * stride..y * stride + size[0])
                .ok_or(Error::Buffer)?;
            if crate::domain::refuses(row, self.depth.max_sample()) {
                return Err(Error::Sample);
            }
            for sample in row {
                let original = sample.widen();
                let index =
                    ((original >> (self.depth.bits() - 5)) + 32 - u16::from(self.position)) & 31;
                if let Some(&offset) = self.offsets.get(usize::from(index)) {
                    *sample = S::narrow(self.depth.clip(i64::from(original) + i64::from(offset)));
                }
                changed += u64::from(cfg!(debug_assertions) && original != sample.widen());
            }
        }
        Ok(changed)
    }
}

#[inline]
pub(crate) fn check_block(
    length: usize,
    stride: usize,
    [width, height]: [usize; 2],
) -> Result<(), Error> {
    if width == 0 || height == 0 {
        return Ok(());
    }
    (height - 1)
        .checked_mul(stride)
        .and_then(|n| n.checked_add(width))
        .filter(|&n| width <= stride && n <= length)
        .map(|_| ())
        .ok_or(Error::Buffer)
}

/// Validated edge offsets shared by a complete SAO block.
#[derive(Clone, Copy, Debug)]
pub struct SaoEdge {
    depth: BitDepth,
    offsets: [i16; 4],
}

impl SaoEdge {
    /// Validates the four offsets.
    pub fn new(depth: BitDepth, offsets: [i16; 4]) -> Result<Self, Error> {
        sao_sample(depth, 0, offsets, SaoClass::Edge([0; 2]))?;
        Ok(Self { depth, offsets })
    }

    /// Filters equal-length source and neighbour rows into a disjoint output.
    /// All lengths and samples are validated before any output is written.
    pub fn apply<S: Sample>(
        self,
        source: &[S],
        neighbours: [&[S]; 2],
        output: &mut [S],
    ) -> Result<u64, Error> {
        if source.len() != output.len() || neighbours.iter().any(|row| row.len() != source.len()) {
            return Err(Error::Buffer);
        }
        self.depth.check::<S>()?;
        if [source, neighbours[0], neighbours[1]]
            .into_iter()
            .any(|row| crate::domain::exceeds(row, self.depth.max_sample()))
        {
            return Err(Error::Sample);
        }
        #[cfg(all(not(feature = "scalar"), target_arch = "x86_64"))]
        if let Some(avx2) = crate::simd::Avx2::detect() {
            return avx2.sao_edge_row(self.depth, source, neighbours, output, self.offsets);
        }
        self.row(source, neighbours, output)
    }

    fn row<S: Sample>(
        self,
        source: &[S],
        neighbours: [&[S]; 2],
        output: &mut [S],
    ) -> Result<u64, Error> {
        let mut changed = 0;
        for (((&sample, &a), &b), destination) in source
            .iter()
            .zip(neighbours[0])
            .zip(neighbours[1])
            .zip(output)
        {
            let [original, a, b] = [sample, a, b].map(|sample| i32::from(sample.widen()));
            let sign = (original - a).signum() + (original - b).signum();
            let offset = match sign {
                -2 => self.offsets[0],
                -1 => self.offsets[1],
                0 => 0,
                1 => self.offsets[2],
                _ => self.offsets[3],
            };
            *destination = S::narrow(self.depth.clip(i64::from(original) + i64::from(offset)));
            changed += u64::from(cfg!(debug_assertions) && sample != *destination);
        }
        Ok(changed)
    }

    /// Filters `[width, height]` samples from `source`, starting at `start`, into `output`.
    ///
    /// Both buffers use `stride`, and the two neighbours of each sample lie `neighbour`
    /// samples before and after it. Returns the changed-sample count, or zero without debug
    /// assertions. Samples must fit the depth: with debug assertions, one that does not refuses
    /// the block, whose output is then unspecified. Without them samples are not checked.
    pub fn apply_rows<S: Sample>(
        self,
        source: &[S],
        start: usize,
        neighbour: usize,
        output: &mut [S],
        stride: usize,
        size: [usize; 2],
    ) -> Result<u64, Error> {
        self.depth.check::<S>()?;
        #[cfg(all(not(feature = "scalar"), target_arch = "x86_64"))]
        if let Some(avx2) = crate::simd::Avx2::detect() {
            return avx2.sao_edge(
                self.depth,
                source,
                [start, neighbour],
                output,
                stride,
                size,
                self.offsets,
            );
        }
        self.apply_rows_scalar(source, start, neighbour, output, stride, size)
    }

    #[doc(hidden)]
    pub fn apply_rows_scalar<S: Sample>(
        self,
        source: &[S],
        start: usize,
        neighbour: usize,
        output: &mut [S],
        stride: usize,
        size: [usize; 2],
    ) -> Result<u64, Error> {
        self.depth.check::<S>()?;
        check_edge_block(source.len(), [start, neighbour], output.len(), stride, size)?;
        if size.contains(&0) {
            return Ok(0);
        }
        let mut changed = 0;
        for y in 0..size[1] {
            let line = |from: usize| {
                source
                    .get(from + y * stride..from + y * stride + size[0])
                    .filter(|row| !crate::domain::refuses(row, self.depth.max_sample()))
                    .ok_or(Error::Sample)
            };
            let target = output
                .get_mut(y * stride..y * stride + size[0])
                .ok_or(Error::Buffer)?;
            changed += self.row(
                line(start)?,
                [line(start - neighbour)?, line(start + neighbour)?],
                target,
            )?;
        }
        Ok(changed)
    }
}

#[inline]
pub(crate) fn check_edge_block(
    source: usize,
    [start, neighbour]: [usize; 2],
    output: usize,
    stride: usize,
    size: [usize; 2],
) -> Result<(), Error> {
    if size[0] == 0 || size[1] == 0 {
        return Ok(());
    }
    check_block(output, stride, size)?;
    let last = start.checked_add(neighbour).ok_or(Error::Buffer)?;
    check_block(source.checked_sub(last).ok_or(Error::Buffer)?, stride, size)?;
    if neighbour > start {
        return Err(Error::Buffer);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn deblock_matches_scalar_across_parameters_and_protection() -> Result<(), Error> {
        let patterns: [[u16; 8]; 6] = [
            [100, 100, 100, 100, 104, 104, 104, 104],
            [100, 100, 100, 100, 140, 140, 140, 140],
            [255, 255, 255, 254, 255, 255, 255, 255],
            [0, 0, 0, 1, 0, 0, 0, 0],
            [0, 255, 0, 255, 0, 255, 0, 255],
            [12, 10, 14, 14, 21, 19, 18, 20],
        ];
        for bits in [8, 10] {
            let depth = BitDepth::new(bits)?;
            for qp in -25i32..=64 {
                for beta in -7i32..=7 {
                    for tc in -7i32..=7 {
                        let pattern = patterns[(qp + beta + tc).rem_euclid(6) as usize];
                        let edge = core::array::from_fn(|row| {
                            core::array::from_fn(|column| {
                                let value = pattern[column]
                                    .saturating_add(row as u16 * if column >= 4 { 2 } else { 1 })
                                    .min(255);
                                value << (bits - 8)
                            })
                        });
                        let chroma = edge.map(|line| [line[2], line[3], line[4], line[5]]);
                        for protection in 0..4 {
                            let protected = [protection & 1 != 0, protection & 2 != 0];
                            for strength in [
                                BoundaryStrength::Zero,
                                BoundaryStrength::One,
                                BoundaryStrength::Two,
                            ] {
                                assert_eq!(
                                    deblock_luma_with_strength(
                                        depth,
                                        edge,
                                        qp,
                                        [beta, tc],
                                        strength,
                                        protected
                                    ),
                                    deblock_luma_scalar(
                                        depth,
                                        edge,
                                        qp,
                                        [beta, tc],
                                        strength,
                                        protected
                                    ),
                                    "{bits} {qp} {beta} {tc} {strength:?} {protected:?}"
                                );
                            }
                            assert_eq!(
                                deblock_chroma(depth, chroma, qp, tc, protected),
                                deblock_chroma_scalar(depth, chroma, qp, tc, protected),
                                "{bits} {qp} {tc} {protected:?}"
                            );
                        }
                    }
                }
            }
        }
        Ok(())
    }

    #[test]
    fn deblock_matches_scalar_for_every_sample_word_and_error_order() -> Result<(), Error> {
        for bits in [8, 10] {
            let depth = BitDepth::new(bits)?;
            for sample in 0..=u16::MAX {
                let mut edge = [[0; 8]; 4];
                edge[usize::from(sample) % 4][usize::from(sample / 4) % 8] = sample;
                let mut chroma = [[0; 4]; 4];
                chroma[usize::from(sample) % 4][usize::from(sample / 4) % 4] = sample;
                for qp in [i32::MIN, 26, i32::MAX] {
                    assert_eq!(
                        deblock_luma_with_strength(
                            depth,
                            edge,
                            qp,
                            [0; 2],
                            BoundaryStrength::Two,
                            [false; 2]
                        ),
                        deblock_luma_scalar(
                            depth,
                            edge,
                            qp,
                            [0; 2],
                            BoundaryStrength::Two,
                            [false; 2]
                        )
                    );
                    assert_eq!(
                        deblock_chroma(depth, chroma, qp, 0, [false; 2]),
                        deblock_chroma_scalar(depth, chroma, qp, 0, [false; 2])
                    );
                }
            }
        }
        Ok(())
    }

    #[test]
    fn sao_rows_cover_bands_offsets_tails_and_clipping() -> Result<(), Error> {
        for bits in [8, 10] {
            let depth = BitDepth::new(bits)?;
            let maximum = (1i16 << (bits - 5)) - 1;
            for position in 0..32 {
                for offset in -maximum..=maximum {
                    let offsets = [offset, -offset, maximum, -maximum];
                    let band = SaoBand::new(depth, offsets, position)?;
                    let input: std::vec::Vec<_> = (0..=depth.max_sample()).collect();
                    let mut output = input.clone();
                    let expected: std::vec::Vec<_> = input
                        .iter()
                        .map(|v| sao_sample(depth, *v, offsets, SaoClass::Band(position)))
                        .collect::<Result<_, _>>()?;
                    let changed = band.apply(&mut output)?;
                    assert_eq!(output, expected);
                    assert_eq!(
                        changed,
                        input.iter().zip(&expected).filter(|(a, b)| a != b).count() as u64
                    );
                }
            }
            for len in 0..65 {
                let mut output = [0u16; 67];
                for start in 0..3 {
                    let row = output.get_mut(start..start + len).ok_or(Error::Buffer)?;
                    assert_eq!(SaoBand::new(depth, [1; 4], 0)?.apply(row)?, len as u64);
                    row.fill(0);
                }
            }
            for offset in -maximum..=maximum {
                let offsets = [offset; 4];
                let edge = SaoEdge::new(depth, offsets)?;
                for sample in 0..=depth.max_sample() {
                    let source = [sample; 19];
                    for a in [
                        sample.saturating_sub(1),
                        sample,
                        (sample + 1).min(depth.max_sample()),
                    ] {
                        for b in [
                            sample.saturating_sub(1),
                            sample,
                            (sample + 1).min(depth.max_sample()),
                        ] {
                            let expected =
                                sao_sample(depth, sample, offsets, SaoClass::Edge([a, b]))?;
                            let mut output = [0; 19];
                            assert_eq!(
                                edge.apply(&source, [&[a; 19], &[b; 19]], &mut output)?,
                                u64::from(sample != expected) * 19
                            );
                            assert_eq!(output, [expected; 19]);
                        }
                    }
                }
            }
        }
        Ok(())
    }

    #[test]
    fn sao_edge_exhausts_eight_bit_sample_triples() -> Result<(), Error> {
        let depth = BitDepth::new(8)?;
        let offsets = [7, -7, 5, -5];
        let edge = SaoEdge::new(depth, offsets)?;
        let b: std::vec::Vec<_> = (0..256).collect();
        for sample in 0..256 {
            for a in 0..256 {
                let mut output = [0; 256];
                edge.apply(&[sample; 256], [&[a; 256], &b], &mut output)?;
                for (&b, &value) in b.iter().zip(&output) {
                    assert_eq!(
                        value,
                        sao_sample(depth, sample, offsets, SaoClass::Edge([a, b]))?
                    );
                }
            }
        }
        Ok(())
    }

    #[test]
    fn sao_row_refusals_never_write_output() -> Result<(), Error> {
        for bits in [8, 10] {
            let depth = BitDepth::new(bits)?;
            assert!(SaoBand::new(depth, [0; 4], 32).is_err());
            let invalid = 1 << (bits - 5);
            assert!(SaoBand::new(depth, [invalid; 4], 0).is_err());
            assert!(SaoEdge::new(depth, [-invalid; 4]).is_err());
            let band = SaoBand::new(depth, [1; 4], 0)?;
            let mut samples = [0; 33];
            *samples.last_mut().ok_or(Error::Buffer)? = depth.max_sample() + 1;
            let original = samples;
            assert_eq!(band.apply(&mut samples), Err(Error::Sample));
            assert_eq!(samples, original);
            let edge = SaoEdge::new(depth, [1; 4])?;
            let mut output = [123; 33];
            for neighbours in [[&samples[..], &[0; 33][..]], [&[0; 33][..], &samples[..]]] {
                assert_eq!(
                    edge.apply(&[0; 33], neighbours, &mut output),
                    Err(Error::Sample)
                );
                assert_eq!(output, [123; 33]);
            }
            assert_eq!(
                edge.apply(&samples, [&[0; 33]; 2], &mut output),
                Err(Error::Sample)
            );
            assert_eq!(
                edge.apply(&[0; 33], [&[0; 32], &[0; 33]], &mut output),
                Err(Error::Buffer)
            );
            assert_eq!(output, [123; 33]);
        }
        Ok(())
    }

    struct Random(u64);

    impl Random {
        fn below(&mut self, limit: usize) -> usize {
            self.0 ^= self.0 << 13;
            self.0 ^= self.0 >> 7;
            self.0 ^= self.0 << 17;
            (self.0 % limit as u64) as usize
        }

        fn plane(&mut self, length: usize, maximum: u16) -> std::vec::Vec<u16> {
            let base = self.below(usize::from(maximum) + 1) as u16;
            let spread = [2, 6, 40, usize::from(maximum) + 1][self.below(4)];
            (0..length)
                .map(|_| base.saturating_add(self.below(spread) as u16).min(maximum))
                .collect()
        }
    }

    fn random_segment(random: &mut Random, depth: BitDepth, luma: bool) -> EdgeSegment {
        let protected = [random.below(6) == 0, random.below(6) == 0];
        let offsets = [random.below(13) as i32 - 6, random.below(13) as i32 - 6];
        let qp = random.below(36) as i32 + 16;
        let strength = [
            BoundaryStrength::Zero,
            BoundaryStrength::One,
            BoundaryStrength::Two,
        ][random.below(3)];
        if luma {
            EdgeSegment::luma(depth, qp, offsets, strength, protected).unwrap()
        } else {
            EdgeSegment::chroma(depth, qp, offsets[1], protected).unwrap()
        }
    }

    #[cfg(all(not(feature = "scalar"), target_arch = "x86_64", target_os = "linux"))]
    use crate::simd::fence::Fence;

    #[cfg(not(all(not(feature = "scalar"), target_arch = "x86_64", target_os = "linux")))]
    struct Fence(std::vec::Vec<u16>);

    #[cfg(not(all(not(feature = "scalar"), target_arch = "x86_64", target_os = "linux")))]
    impl Fence {
        fn new() -> Self {
            Self(std::vec::Vec::new())
        }

        fn hold(&mut self, values: &[u16], _: bool) -> &mut [u16] {
            self.0 = values.to_vec();
            &mut self.0
        }
    }

    #[test]
    fn segment_runs_match_scalar_with_exact_extents() -> Result<(), Error> {
        let mut fence = Fence::new();
        let mut random = Random(0x9e37_79b9_7f4a_7c15);
        let mut totals = [0; 4];
        let mut refused = 0;
        for case in 0..6000 {
            let depth = BitDepth::new([8, 10][case % 2])?;
            let luma = case % 3 != 0;
            let taps = if luma { 8 } else { 4 };
            let axis = [EdgeAxis::Vertical, EdgeAxis::Horizontal][random.below(2)];
            let count = random.below(18);
            let segments: std::vec::Vec<_> = (0..count)
                .map(|_| {
                    if random.below(4) == 0 {
                        EdgeSegment::SKIP
                    } else {
                        random_segment(&mut random, depth, luma)
                    }
                })
                .collect();
            let (lines, width) = match axis {
                EdgeAxis::Vertical => (4, (count * 8).saturating_sub(8 - taps)),
                EdgeAxis::Horizontal => (taps, count * 4),
            };
            let stride = width.max(1) + random.below(9);
            let length = if count == 0 {
                0
            } else {
                stride * (lines - 1) + width
            };
            let mut input = random.plane(length, depth.max_sample());
            let invalid = count != 0 && random.below(16) == 0;
            if invalid {
                let place = random.below(length);
                input[place] = [depth.max_sample() + 1, 0x8000, u16::MAX][random.below(3)];
            }
            let mut scalar = input.clone();
            if luma {
                let expected = deblock_luma_run_scalar(depth, &mut scalar, stride, axis, &segments);
                for against_start in [false, true] {
                    let vector = fence.hold(&input, against_start);
                    let actual = deblock_luma_run(depth, vector, stride, axis, &segments);
                    assert_eq!(actual, expected, "case {case}");
                    assert!(expected.is_err() || *vector == scalar[..], "case {case}");
                }
                if let Ok(changed) = expected {
                    for (total, changed) in totals.iter_mut().zip(changed) {
                        *total += changed;
                    }
                    let differing = input.iter().zip(&scalar).filter(|(a, b)| a != b).count();
                    assert_eq!(changed.iter().sum::<u64>(), differing as u64);
                }
                refused += usize::from(expected.is_err());
            } else {
                let expected =
                    deblock_chroma_run_scalar(depth, &mut scalar, stride, axis, &segments);
                for against_start in [false, true] {
                    let vector = fence.hold(&input, against_start);
                    let actual = deblock_chroma_run(depth, vector, stride, axis, &segments);
                    assert_eq!(actual, expected, "case {case}");
                    assert!(expected.is_err() || *vector == scalar[..], "case {case}");
                }
                refused += usize::from(expected.is_err());
                totals[3] += expected.unwrap_or(0);
            }
        }
        assert_eq!(totals[0], 0);
        assert!(totals[1..].iter().all(|&total| total > 1000), "{totals:?}");
        assert!(refused > 100);
        Ok(())
    }

    #[test]
    fn samples_above_the_depth_stay_inside_exact_extents() -> Result<(), Error> {
        let mut fences = [Fence::new(), Fence::new()];
        let mut random = Random(0xa076_1d64_78bd_642f);
        let completes = |result: Result<(), Error>| match result {
            Err(Error::Sample) if cfg!(debug_assertions) => Ok(()),
            result => result,
        };
        for case in 0..4000 {
            let depth = BitDepth::new([8, 10][case % 2])?;
            let against_start = random.below(2) == 0;
            let luma = random.below(2) == 0;
            let axis = [EdgeAxis::Vertical, EdgeAxis::Horizontal][random.below(2)];
            let taps = if luma { 8 } else { 4 };
            let count = 1 + random.below(17);
            let segments: std::vec::Vec<_> = (0..count)
                .map(|_| random_segment(&mut random, depth, luma))
                .collect();
            let (lines, width) = match axis {
                EdgeAxis::Vertical => (4, count * 8 - (8 - taps)),
                EdgeAxis::Horizontal => (taps, count * 4),
            };
            let stride = width + random.below(9);
            let input = random.plane(stride * (lines - 1) + width, u16::MAX);
            let run = fences[0].hold(&input, against_start);
            let result = if luma {
                deblock_luma_run(depth, run, stride, axis, &segments).map(drop)
            } else {
                deblock_chroma_run(depth, run, stride, axis, &segments).map(drop)
            };
            completes(result)?;
            for (index, (after, before)) in run.iter().zip(&input).enumerate() {
                assert!(index % stride < width || after == before, "case {case}");
            }

            let limit = (1usize << (depth.bits() - 5)) - 1;
            let offsets: [i16; 4] =
                core::array::from_fn(|_| random.below(2 * limit + 1) as i16 - limit as i16);
            let size @ [width, height] = [1 + random.below(66), 1 + random.below(6)];
            let stride = width + 1 + random.below(9);
            let neighbour = [1, stride, stride + 1, stride - 1][random.below(4)];
            let extent = (height - 1) * stride + width;
            let source = random.plane(extent + 2 * neighbour, u16::MAX);
            let output = random.plane(extent, u16::MAX);
            let [first, second] = &mut fences;
            let held = first.hold(&source, against_start);
            for edge in [false, true] {
                let target = second.hold(&output, against_start);
                let result = if edge {
                    let edge = SaoEdge::new(depth, offsets)?;
                    edge.apply_rows(held, neighbour, neighbour, target, stride, size)
                } else {
                    let band = SaoBand::new(depth, offsets, random.below(32) as u8)?;
                    band.apply_rows(target, stride, size)
                };
                completes(result.map(drop))?;
                for (index, (after, before)) in target.iter().zip(&output).enumerate() {
                    assert!(index % stride < width || after == before, "case {case}");
                }
            }
        }
        Ok(())
    }

    #[test]
    fn segment_runs_refuse_every_short_buffer_and_stride() -> Result<(), Error> {
        let depth = BitDepth::new(8)?;
        let luma = EdgeSegment::luma(depth, 40, [0; 2], BoundaryStrength::Two, [false; 2])?;
        let chroma = EdgeSegment::chroma(depth, 40, 0, [false; 2])?;
        for count in 1..5 {
            for (axis, luma_extent, chroma_extent) in [
                (EdgeAxis::Vertical, (4, count * 8), (4, count * 8 - 4)),
                (EdgeAxis::Horizontal, (8, count * 4), (4, count * 4)),
            ] {
                let mut samples = [100u16; 512];
                let (lines, width) = luma_extent;
                let length = (lines - 1) * width + width;
                let run = &std::vec![luma; count];
                let buffer = &mut samples[..length];
                assert!(deblock_luma_run(depth, buffer, width, axis, run).is_ok());
                let short = &mut samples[..length - 1];
                let refusal = Err(Error::Buffer);
                assert_eq!(deblock_luma_run(depth, short, width, axis, run), refusal);
                assert_eq!(
                    deblock_luma_run(depth, &mut samples, width - 1, axis, run),
                    refusal
                );
                assert_eq!(
                    deblock_luma_run(depth, &mut samples, usize::MAX, axis, run),
                    refusal
                );
                let (lines, width) = chroma_extent;
                let length = (lines - 1) * width + width;
                let run = &std::vec![chroma; count];
                let buffer = &mut samples[..length];
                assert!(deblock_chroma_run(depth, buffer, width, axis, run).is_ok());
                let short = &mut samples[..length - 1];
                let refusal = Err(Error::Buffer);
                assert_eq!(deblock_chroma_run(depth, short, width, axis, run), refusal);
                assert_eq!(
                    deblock_chroma_run(depth, &mut samples, width - 1, axis, run),
                    refusal
                );
            }
        }
        Ok(())
    }

    #[test]
    fn sao_blocks_match_literal_samples_with_exact_extents() -> Result<(), Error> {
        let mut fences = [Fence::new(), Fence::new()];
        let mut random = Random(0xd1b5_4a32_d192_ed03);
        let mut changes = [0; 2];
        for case in 0..3000 {
            let depth = BitDepth::new([8, 10][case % 2])?;
            let limit = (1usize << (depth.bits() - 5)) - 1;
            let offsets: [i16; 4] =
                core::array::from_fn(|_| random.below(2 * limit + 1) as i16 - limit as i16);
            let size @ [width, height] = [1 + random.below(66), 1 + random.below(6)];
            let stride = width + 1 + random.below(9);
            let neighbour = [1, stride, stride + 1, stride - 1][random.below(4)];
            let start = neighbour + random.below(3);
            let extent = (height - 1) * stride + width;
            let mut source = random.plane(start + extent + neighbour, depth.max_sample());
            let position = random.below(32) as u8;
            let output = random.plane(extent, depth.max_sample());
            let edge = SaoEdge::new(depth, offsets)?;
            let band = SaoBand::new(depth, offsets, position)?;
            let mut expected = [output.clone(), output.clone()];
            let mut counts = [0; 2];
            for y in 0..height {
                for x in 0..width {
                    let at = y * stride + x;
                    let sample = source[start + at];
                    let pair = [
                        source[start + at - neighbour],
                        source[start + at + neighbour],
                    ];
                    expected[0][at] = sao_sample(depth, sample, offsets, SaoClass::Edge(pair))?;
                    counts[0] += u64::from(expected[0][at] != sample);
                    expected[1][at] =
                        sao_sample(depth, output[at], offsets, SaoClass::Band(position))?;
                    counts[1] += u64::from(expected[1][at] != output[at]);
                }
            }
            let mut actual = [output.clone(), output.clone()];
            let changed = [
                edge.apply_rows(&source, start, neighbour, &mut actual[0], stride, size)?,
                band.apply_rows(&mut actual[1], stride, size)?,
            ];
            assert_eq!(actual, expected, "case {case}");
            assert_eq!(changed, counts, "case {case}");
            for against_start in [false, true] {
                let [first, second] = &mut fences;
                let held = first.hold(&source, against_start);
                let target = second.hold(&output, against_start);
                let changed = edge.apply_rows(held, start, neighbour, target, stride, size)?;
                assert_eq!((&*target, changed), (&expected[0][..], counts[0]));
                let target = second.hold(&output, against_start);
                let changed = band.apply_rows(target, stride, size)?;
                assert_eq!((&*target, changed), (&expected[1][..], counts[1]));
            }
            let mut scalar = [output.clone(), output.clone()];
            assert_eq!(
                edge.apply_rows_scalar(&source, start, neighbour, &mut scalar[0], stride, size)?,
                counts[0]
            );
            assert_eq!(
                band.apply_rows_scalar(&mut scalar[1], stride, size)?,
                counts[1]
            );
            assert_eq!(scalar, expected, "case {case}");
            changes[0] += counts[0];
            changes[1] += counts[1];

            for empty in [[0, usize::MAX], [usize::MAX, 0]] {
                let untouched = actual[0].clone();
                let target = &mut actual[0][..];
                assert_eq!(
                    edge.apply_rows(&[], 0, neighbour, target, stride, empty),
                    Ok(0)
                );
                assert_eq!(
                    edge.apply_rows_scalar(&[], 0, neighbour, target, stride, empty),
                    Ok(0)
                );
                assert_eq!(band.apply_rows::<u16>(&mut [], stride, empty), Ok(0));
                assert_eq!(band.apply_rows_scalar::<u16>(&mut [], stride, empty), Ok(0));
                assert_eq!(actual[0], untouched);
            }

            let refusal = Err(Error::Buffer);
            let short = source.len() - 1;
            let target = &mut actual[0];
            assert_eq!(
                edge.apply_rows(&source[..short], start, neighbour, target, stride, size),
                refusal
            );
            assert_eq!(
                edge.apply_rows(&source, neighbour - 1, neighbour, target, stride, size),
                refusal
            );
            let target = &mut actual[0][..extent - 1];
            assert_eq!(
                edge.apply_rows(&source, start, neighbour, target, stride, size),
                refusal
            );
            assert_eq!(band.apply_rows(target, stride, size), refusal);
            let place = random.below(width) + random.below(height) * stride;
            let side = [start - neighbour, start, start + neighbour][random.below(3)];
            source[side + place] = [depth.max_sample() + 1, 0x8000, u16::MAX][random.below(3)];
            let mut target = output.clone();
            assert_eq!(
                edge.apply_rows(&source, start, neighbour, &mut target, stride, size),
                Err(Error::Sample)
            );
            target[place] = depth.max_sample() + 1;
            assert_eq!(
                band.apply_rows(&mut target, stride, size),
                Err(Error::Sample)
            );
        }
        assert!(changes.iter().all(|&count| count > 1000));
        Ok(())
    }

    #[test]
    fn inter_strength_uses_its_own_tc_index_and_zero_never_filters() -> Result<(), Error> {
        for bits in [8, 10] {
            let depth = BitDepth::new(bits)?;
            let scale = 1u16 << (bits - 8);
            let edge = [[100, 100, 100, 100, 140, 140, 140, 140].map(|v| v * scale); 4];
            for (qp, offsets) in [(26, [0, 0]), (38, [0, -6])] {
                assert_eq!(
                    deblock_luma_with_strength(
                        depth,
                        edge,
                        qp,
                        offsets,
                        BoundaryStrength::Zero,
                        [false; 2]
                    )?,
                    edge
                );
                assert_eq!(
                    deblock_luma_with_strength(
                        depth,
                        edge,
                        qp,
                        offsets,
                        BoundaryStrength::One,
                        [false; 2]
                    )?,
                    edge
                );
                assert_eq!(
                    deblock_luma_with_strength(
                        depth,
                        edge,
                        qp,
                        offsets,
                        BoundaryStrength::Two,
                        [false; 2]
                    )?,
                    [[100, 100, 101, 102, 138, 139, 140, 140].map(|v| v * scale); 4]
                );
            }
            assert_eq!(
                deblock_luma_with_strength(
                    depth,
                    [[depth.max_sample() + 1; 8]; 4],
                    26,
                    [0; 2],
                    BoundaryStrength::Zero,
                    [false; 2]
                ),
                Err(Error::Sample)
            );
        }
        Ok(())
    }

    #[test]
    fn strength_dependent_thresholds_follow_equations_8_348_through_8_351() -> Result<(), Error> {
        for (qp, beta, one, two) in [
            (15, 0, 0, 0),
            (16, 6, 0, 1),
            (26, 16, 1, 2),
            (30, 22, 2, 3),
            (38, 38, 5, 6),
            (51, 64, 20, 24),
        ] {
            for bits in [8, 10] {
                let depth = BitDepth::new(bits)?;
                let scale = 1 << (bits - 8);
                assert_eq!(
                    thresholds(depth, qp, [0; 2], BoundaryStrength::One)?,
                    (beta * scale, one * scale)
                );
                assert_eq!(
                    thresholds(depth, qp, [0; 2], BoundaryStrength::Two)?,
                    (beta * scale, two * scale)
                );
            }
        }
        Ok(())
    }

    #[test]
    fn thresholds_match_table_8_12_at_every_index_and_refuse_wider_inputs() -> Result<(), Error> {
        let beta = |q: i32| match q {
            ..=15 => 0,
            16..=28 => q - 10,
            _ => 2 * q - 38,
        };
        let first_q = [
            (18, 1),
            (27, 2),
            (31, 3),
            (35, 4),
            (38, 5),
            (40, 6),
            (42, 7),
            (43, 8),
            (44, 9),
            (45, 10),
            (46, 11),
            (47, 13),
            (48, 14),
            (49, 16),
            (50, 18),
            (51, 20),
            (52, 22),
            (53, 24),
        ];
        let tc = |q: i32| {
            first_q
                .iter()
                .rev()
                .find(|(first, _)| *first <= q)
                .map_or(0, |&(_, value)| value)
        };
        for bits in [8, 10] {
            let depth = BitDepth::new(bits)?;
            let scale = 1 << (bits - 8);
            let lowest = -6 * (i32::from(bits) - 8);
            for strength in [BoundaryStrength::One, BoundaryStrength::Two] {
                let extra = 2 * (i32::from(strength.value()) - 1);
                for qp in lowest - 1..=52 {
                    for beta_offset in -7..=7 {
                        for tc_offset in -7..=7 {
                            let valid = (lowest..=51).contains(&qp)
                                && (-6..=6).contains(&beta_offset)
                                && (-6..=6).contains(&tc_offset);
                            let expected = (
                                beta((qp + 2 * beta_offset).clamp(0, 51)) * scale,
                                tc((qp + extra + 2 * tc_offset).clamp(0, 53)) * scale,
                            );
                            assert_eq!(
                                thresholds(depth, qp, [beta_offset, tc_offset], strength),
                                if valid { Ok(expected) } else { Err(Error::Qp) },
                                "{bits} {qp} {beta_offset} {tc_offset}"
                            );
                        }
                    }
                }
            }
        }
        for extreme in [i32::MIN, i32::MAX] {
            for offsets in [[extreme, 0], [0, extreme]] {
                assert_eq!(
                    thresholds(BitDepth::new(8)?, 30, offsets, BoundaryStrength::Two),
                    Err(Error::Qp)
                );
            }
        }
        Ok(())
    }

    #[test]
    fn equation_derived_flat_strong_and_normal_edges() -> Result<(), Error> {
        let depth = BitDepth::new(8)?;
        assert_eq!(
            deblock_luma(
                depth,
                [[100, 100, 100, 100, 104, 104, 104, 104]; 4],
                32,
                [0; 2],
                [false; 2]
            )?,
            [[100, 101, 101, 102, 103, 103, 104, 104]; 4]
        );
        assert_eq!(
            deblock_luma(
                depth,
                [[100, 100, 100, 100, 140, 140, 140, 140]; 4],
                32,
                [0; 2],
                [false; 2]
            )?,
            [[100, 100, 101, 103, 137, 139, 140, 140]; 4]
        );
        assert_eq!(
            deblock_chroma(depth, [[100, 100, 140, 140]; 4], 32, 0, [false; 2])?,
            [[100, 103, 137, 140]; 4]
        );
        assert_eq!(
            deblock_luma(
                BitDepth::new(10)?,
                [[400, 400, 400, 400, 416, 416, 416, 416]; 4],
                32,
                [0; 2],
                [false; 2]
            )?,
            [[400, 402, 404, 406, 410, 412, 414, 416]; 4]
        );
        Ok(())
    }

    #[test]
    fn depths_protection_and_zero_thresholds() -> Result<(), Error> {
        for bits in [8, 10] {
            let depth = BitDepth::new(bits)?;
            let edge = [[100, 100, 100, 100, 104, 104, 104, 104]; 4];
            assert_eq!(deblock_luma(depth, edge, 0, [0; 2], [false; 2])?, edge);
            assert_eq!(deblock_luma(depth, edge, 32, [0; 2], [true; 2])?, edge);
            let result = deblock_luma(depth, edge, 32, [0; 2], [true, false])?;
            for line in result {
                let [p3, p2, p1, p0, _, _, _, _] = line;
                assert_eq!([p3, p2, p1, p0], [100; 4]);
            }
            assert_eq!(
                sao_sample(depth, depth.max_sample(), [1; 4], SaoClass::Band(31))?,
                depth.max_sample()
            );
            assert_eq!(sao_sample(depth, 0, [-1; 4], SaoClass::Band(0))?, 0);
            assert_eq!(
                sao_sample(depth, 4, [3, 1, -1, -3], SaoClass::Edge([5, 5]))?,
                7
            );
            assert_eq!(
                sao_sample(depth, 4, [3, 1, -1, -3], SaoClass::Edge([3, 5]))?,
                4
            );
        }
        Ok(())
    }
}
