#![forbid(unsafe_code)]

use crate::{
    bits::Bits,
    codec,
    lookahead::{Brightness, Costs, Lowres},
    syntax,
};
use std::sync::Arc;

/// A bounded encoding failure. No access unit is returned on failure.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Error {
    /// Dimensions, QP, signalling, or plane layout is unsupported.
    Settings,
    /// A caller or level bound would be exceeded.
    Limit,
    /// No candidate fits the 3,200-bit macroblock-layer limit.
    MacroblockLimit,
    /// Memory reservation failed.
    Allocation,
    /// A coefficient or intermediate is outside the normative range.
    Coefficient,
    /// A syntax value cannot be represented.
    Syntax,
    /// An internal geometry invariant was violated.
    Internal,
}

impl std::fmt::Display for Error {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "H.264 encoding failed: {self:?}")
    }
}
impl std::error::Error for Error {}

/// Result of a checked encoding operation.
pub type Result<T> = std::result::Result<T, Error>;

/// Explicit preparation signalling, independent of source history.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Colour {
    /// Full sample range rather than limited range.
    pub full_range: bool,
    /// H.264 colour_primaries value.
    pub primaries: u8,
    /// H.264 transfer_characteristics value.
    pub transfer: u8,
    /// H.264 matrix_coefficients value.
    pub matrix: u8,
    /// H.264 chroma_sample_loc_type for both field positions, 0 through 5.
    pub chroma_location: u8,
}

/// A positive constant frame rate, reduced to fit progressive VUI timing.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FrameRate {
    pub(crate) num: u32,
    pub(crate) den: u32,
}

impl FrameRate {
    /// Reduce frames per second `num / den`; reject zero or 32-bit timing overflow.
    pub fn new(num: u32, den: u32) -> Result<Self> {
        let (num, den) = ratio(num, den)?;
        if den % 2 != 0 {
            num.checked_mul(2).ok_or(Error::Settings)?;
        }
        Ok(Self { num, den })
    }

    /// Reduced frames per second as (numerator, denominator).
    pub fn as_ratio(self) -> (u32, u32) {
        (self.num, self.den)
    }

    pub(crate) fn timing(self) -> (u32, u64) {
        if self.den % 2 == 0 {
            (self.den / 2, u64::from(self.num))
        } else {
            (self.den, 2 * u64::from(self.num))
        }
    }
}

impl Default for FrameRate {
    fn default() -> Self {
        Self { num: 30, den: 1 }
    }
}

/// A sample width-to-height ratio with bounded H.264 VUI signalling.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SampleAspectRatio {
    pub(crate) width: u16,
    pub(crate) height: u16,
    pub(crate) present: bool,
}

impl SampleAspectRatio {
    /// Reduce a positive ratio; reject values exceeding 16 bits after reduction.
    /// Square pixels are explicitly signalled with aspect_ratio_idc 1.
    pub fn new(width: u32, height: u32) -> Result<Self> {
        let (width, height) = ratio(width, height)?;
        Ok(Self {
            width: u16::try_from(width).map_err(|_| Error::Settings)?,
            height: u16::try_from(height).map_err(|_| Error::Settings)?,
            present: true,
        })
    }

    /// Reduced sample width and height, including the legacy square-pixel default.
    pub fn as_ratio(self) -> (u16, u16) {
        (self.width, self.height)
    }
}

impl Default for SampleAspectRatio {
    /// Preserve legacy bytes by omitting aspect ratio signalling (unspecified).
    /// Use `new(1, 1)` when explicit square-pixel signalling is required.
    fn default() -> Self {
        Self {
            width: 1,
            height: 1,
            present: false,
        }
    }
}

fn ratio(num: u32, den: u32) -> Result<(u32, u32)> {
    if num == 0 || den == 0 {
        return Err(Error::Settings);
    }
    let (mut a, mut b) = (num, den);
    while b != 0 {
        (a, b) = (b, a % b);
    }
    Ok((num / a, den / a))
}

/// Immutable sequence settings.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Settings {
    /// Constant progressive cadence; the default is 30/1 frames per second.
    pub frame_rate: FrameRate,
    /// Sample shape; the default preserves legacy absent signalling.
    pub sample_aspect_ratio: SampleAspectRatio,
    /// Even visible width, 16 through 1920.
    pub width: usize,
    /// Even visible height, 16 through 1080.
    pub height: usize,
    /// Fixed QP or constant-quality picture quantization, 10 through 51.
    pub rate_mode: RateMode,
    /// Preparation metadata written to VUI.
    pub colour: Colour,
    /// In-loop filtering of the reconstructed coded picture.
    pub deblocking: Deblocking,
    /// Independent pictures or a fixed interval between IDR pictures.
    pub gop: Gop,
}

/// Picture quantization policy. Neither mode promises a bitrate or size cap.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RateMode {
    /// Use this luma QP, from 10 through 51, for P pictures and for the
    /// pictures of [`Gop::AllIntra`]; four to six more, at most 51, for B
    /// pictures; and three less, at least 10, for other I pictures, unless the
    /// picture would then pass a size limit. A repeated flash that is kept as
    /// a reference picture uses up to five more. After one, the P
    /// and B pictures of a group that nothing else brings under a size limit
    /// use six more.
    FixedQp(u8),
    /// Use this quality value, from 10 through 51, as the neutral P-picture QP.
    /// Lower values request finer quantization; 10 is not lossless.
    /// Source activity adjusts it from -1 through +2; I and B pictures then
    /// differ from P pictures as with [`RateMode::FixedQp`].
    Crf(u8),
}

impl Default for RateMode {
    fn default() -> Self {
        Self::FixedQp(26)
    }
}

/// Fixed sequence prediction structure.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub enum Gop {
    /// Every picture is an IDR picture.
    #[default]
    AllIntra,
    /// Start with IDR and repeat it every `idr_interval` pictures, at least one.
    Fixed {
        /// Number of pictures from one IDR to the next, at least one.
        idr_interval: u32,
    },
}

/// Whether clause 8.7 filters the completed reconstruction.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub enum Deblocking {
    /// Preserve unfiltered reconstruction and the original intra-only syntax.
    #[default]
    Disabled,
    /// Filter all internal edges with zero slice alpha and beta offsets.
    Enabled,
}

/// Caller-owned resource limits, also capped by level 5.1.
#[derive(Debug, Clone, Copy)]
pub struct Limits {
    /// Maximum coded luma samples including padding.
    pub coded_pixels: usize,
    /// Maximum successful pictures in this sequence.
    pub frames: u64,
    /// Maximum bytes in SPS, PPS and slice together, including NAL headers.
    pub access_unit_bytes: usize,
    /// Maximum cumulative NAL bytes. Annex B delimiters are not included.
    pub total_bytes: u64,
}
impl Default for Limits {
    fn default() -> Self {
        Self {
            coded_pixels: 1920 * 1088,
            frames: 10_000,
            access_unit_bytes: 1_000_000,
            total_bytes: 1_000_000_000,
        }
    }
}

/// A checked 8-bit plane view. Padding after its final visible row is optional.
#[derive(Debug, Clone, Copy)]
pub struct Plane<'a> {
    pub(crate) bytes: &'a [u8],
    pub(crate) stride: usize,
    pub(crate) width: usize,
    pub(crate) height: usize,
}
impl<'a> Plane<'a> {
    /// Validate the complete visible extent without overflowing arithmetic.
    pub fn new(bytes: &'a [u8], stride: usize, width: usize, height: usize) -> Result<Self> {
        let end = height
            .checked_sub(1)
            .and_then(|h| h.checked_mul(stride))
            .and_then(|n| n.checked_add(width))
            .ok_or(Error::Settings)?;
        if width == 0 || stride < width || end > bytes.len() {
            return Err(Error::Settings);
        }
        Ok(Self {
            bytes,
            stride,
            width,
            height,
        })
    }
    #[cfg(test)]
    pub(crate) fn sample(self, x: usize, y: usize) -> Result<u8> {
        self.bytes
            .get(y.min(self.height - 1) * self.stride + x.min(self.width - 1))
            .copied()
            .ok_or(Error::Internal)
    }

    pub(crate) fn copy_row(self, out: &mut [u8], x: usize, y: usize) -> Result<()> {
        let start = y.min(self.height - 1) * self.stride;
        let row = self
            .bytes
            .get(start..start + self.width)
            .ok_or(Error::Internal)?;
        if let Some(samples) = row.get(x..x + out.len()) {
            out.copy_from_slice(samples);
            return Ok(());
        }
        for (i, sample) in out.iter_mut().enumerate() {
            *sample = *row
                .get((x + i).min(self.width - 1))
                .ok_or(Error::Internal)?;
        }
        Ok(())
    }
}

/// The three visible, progressive 4:2:0 planes in Y, Cb, Cr order.
#[derive(Debug, Clone, Copy)]
pub struct Picture<'a> {
    /// Luma plane.
    pub y: Plane<'a>,
    /// Blue-difference plane.
    pub cb: Plane<'a>,
    /// Red-difference plane.
    pub cr: Plane<'a>,
}

/// One complete access unit and the encoder's visible reconstruction.
#[derive(Debug)]
pub struct AccessUnit {
    /// Complete NAL units, without Annex B delimiters. An IDR access unit
    /// carries the sequence parameter set, every picture parameter set, then
    /// the slice; another carries only its slice. The slice is CABAC coded
    /// with picture parameter set 0, or CAVLC coded when CABAC would exceed
    /// the 3,200-bit macroblock limit of clause A.3.1. In a sequence of IDR
    /// pictures alone the CAVLC set is 1, and there are no others. Any other
    /// sequence has four: 0 and, for CAVLC, 3 allow the 8x8 transform, and 2
    /// and, for CAVLC, 1 serve a picture that was too large with it.
    pub nals: Vec<Vec<u8>>,
    /// Tightly packed visible Y, then Cb, then Cr samples, or empty after
    /// [`Encoder::without_reconstruction`].
    pub reconstruction: Vec<u8>,
    /// The picture's position in output order: the number of pictures
    /// passed to [`Encoder::encode`] before it.
    pub presentation: u64,
}

/// The most B pictures coded between two reference pictures.
pub const B_PICTURES: usize = 3;

/// The most entries of a P picture's reference picture list.
pub(crate) const REFERENCES: usize = 4;

/// MaxFrameNum.
const FRAME_NUMS: u8 = 16;

/// A run may hold more than one B picture whatever its pictures change by
/// after a reference picture whose bytes were more than this many times the
/// mean bytes of the B pictures coded with it.
const B_RUN_RATIO: usize = 10;

/// A picture held until the reference picture that follows it in output
/// order is coded: its visible planes, tightly packed, its
/// quarter-resolution luma, that luma's vectors from the last reference
/// picture's, and how much it changed from it.
#[derive(Default)]
struct Held {
    samples: Arc<Vec<u8>>,
    lowres: Lowres,
    forward: Vec<(i32, i32)>,
    costs: Costs,
    /// The QP offset of a flash coded as the long-term reference picture.
    kept: Option<i8>,
    /// What a CRF quantizes this picture by, measured when it arrives.
    activity: Option<u64>,
}

impl Held {
    /// Searches this picture's quarter-resolution luma from `anchor`'s.
    fn follow(&mut self, anchor: &Lowres) -> Result<()> {
        self.lowres.search(anchor, &mut self.forward)?;
        self.costs = self.lowres.costs(anchor, &self.forward)?;
        Ok(())
    }

    /// Whether the last reference picture hardly helps to predict this one.
    fn breaks(&self) -> bool {
        breaks(&self.costs, self.forward.len())
    }

    fn change(&self) -> Change {
        Change::new((self.costs.inter, self.costs.intra))
    }

    fn duplicate(&self) -> Result<Self> {
        Ok(Self {
            samples: Arc::clone(&self.samples),
            lowres: self.lowres.duplicate()?,
            forward: duplicate(&self.forward)?,
            costs: self.costs,
            kept: self.kept,
            activity: self.activity,
        })
    }
}

/// Whether the picture a picture of `blocks` macroblocks is predicted from at
/// `costs` hardly helps: it saves at most a fifth of the intra cost, and the
/// difference is at least 0.75 levels a sample.
fn breaks(costs: &Costs, blocks: usize) -> bool {
    costs.inter * 5 >= costs.intra * 4 && costs.inter >= blocks as u64 * 12
}

/// How much a picture changed from the last reference picture, from the
/// quarter-resolution cost of predicting it from that picture against the
/// cost of predicting each macroblock from its mean.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
enum Change {
    /// Less than 1/100 of the intra cost, too little for the length of a
    /// run to matter.
    #[default]
    None,
    /// Up to 1/5 of the intra cost.
    Slight,
    /// More than that.
    Large,
}

impl Change {
    fn new((cost, intra): (u64, u64)) -> Self {
        if cost * 5 > intra {
            Self::Large
        } else if cost * 100 >= intra && cost > 0 {
            Self::Slight
        } else {
            Self::None
        }
    }
}

/// Sequence accounting. A failed call changes no sequence state.
pub struct Encoder {
    pub(crate) settings: Settings,
    pub(crate) limits: Limits,
    frames: u64,
    bytes: u64,
    pub(crate) coded_width: usize,
    pub(crate) coded_height: usize,
    /// The last I or P picture and its output position.
    pub(crate) reference: Option<Arc<codec::Reference>>,
    reference_at: u64,
    /// The other short-term reference pictures the decoder holds, in
    /// decoding order, with their output positions. The middle B picture of
    /// the last run, when it is a reference picture, is the last of them.
    older: Vec<(Arc<codec::Reference>, u64)>,
    spare_references: Vec<codec::Reference>,
    /// The decoded picture buffer holds the middle B picture of the last
    /// run, a reference picture the next P picture releases.
    middle: bool,
    spare_planes: Vec<[codec::FramePlane; 3]>,
    pub(crate) spare_decisions: codec::Spares,
    pub(crate) spare_motion: codec::Tables<crate::motion::MotionMb>,
    pub(crate) spare_coded: codec::Tables<codec::CodedMb>,
    pub(crate) previous_motion: Vec<crate::motion::MotionMb>,
    pub(crate) threads: usize,
    /// Access units carry their reconstruction.
    pub(crate) reconstructs: bool,
    next_idr_id: u32,
    next_frame_num: u8,
    held: Vec<Held>,
    spare_held: Vec<Held>,
    /// The quarter-resolution luma of the last reference picture.
    anchor: Lowres,
    /// The [`Costs::trend`] of the last P picture.
    trend: Option<bool>,
    /// The quarter-resolution luma of the last flash: a B picture that breaks
    /// from the reference picture before it when the one after it does not
    /// change much from that one, or a picture kept since.
    flash: Lowres,
    /// The last flash kept as the long-term reference picture and its output
    /// position.
    long: Option<(Arc<codec::Reference>, u64)>,
    /// The pictures after those held that resemble the last flash and wait
    /// for the light to return. Their vectors and costs are measured from the
    /// picture before them.
    lit: Vec<Held>,
    /// The output position of the first picture of a light that stayed on
    /// since the last flash kept. The first P picture from there on releases
    /// the long-term reference picture, if there is one.
    stays: Option<u64>,
    /// A flash was kept, so later groups may start at other pictures than
    /// they would without it, also after an IDR picture.
    regrouped: bool,
    /// The pictures of a group past a size limit may take the quantizer of
    /// outer B pictures. Set only within [`Encoder::fitting`].
    coarser: bool,
    /// The most B pictures the next run holds unless its pictures change
    /// little.
    run: usize,
}

impl Encoder {
    /// Validate the sequence envelope before any frame allocation.
    pub fn new(settings: Settings, limits: Limits) -> Result<Self> {
        let threads = std::thread::available_parallelism().map_or(1, usize::from);
        Self::with_threads(settings, limits, threads)
    }

    /// Validate the sequence and use a positive worker count, capped at its row count.
    /// Worker count never changes the encoded stream or reconstruction.
    pub fn with_threads(settings: Settings, mut limits: Limits, threads: usize) -> Result<Self> {
        let Settings {
            width,
            height,
            colour: c,
            ..
        } = settings;
        let (RateMode::FixedQp(value) | RateMode::Crf(value)) = settings.rate_mode;
        if threads == 0
            || !(16..=1920).contains(&width)
            || !(16..=1080).contains(&height)
            || width % 2 != 0
            || height % 2 != 0
            || !(10..=51).contains(&value)
            || c.chroma_location > 5
            || !matches!(c.primaries, 1 | 2 | 4..=12 | 22)
            || !matches!(c.transfer, 1 | 2 | 4..=15 | 17)
            || !matches!(c.matrix, 1 | 2 | 4..=14)
            || (c.primaries == 2 && matches!(c.matrix, 12 | 13))
            || matches!(settings.gop, Gop::Fixed { idr_interval: 0 })
        {
            return Err(Error::Settings);
        }
        let coded_width = width.div_ceil(16) * 16;
        let coded_height = height.div_ceil(16) * 16;
        let mbs = coded_width * coded_height / 256;
        if coded_width * coded_height > limits.coded_pixels
            || mbs > 36_864
            || mbs as u64 * u64::from(settings.frame_rate.num)
                > 983_040 * u64::from(settings.frame_rate.den)
            || mbs > 184_320
            || (coded_width / 16).pow(2) > 36_864 * 8
            || (coded_height / 16).pow(2) > 36_864 * 8
            || limits.frames == 0
        {
            return Err(Error::Limit);
        }
        limits.access_unit_bytes = limits.access_unit_bytes.min(1_000_000);
        Ok(Self {
            settings,
            limits,
            frames: 0,
            bytes: 0,
            coded_width,
            coded_height,
            reference: None,
            reference_at: 0,
            older: Vec::new(),
            spare_references: Vec::new(),
            middle: false,
            spare_planes: Vec::new(),
            spare_decisions: codec::Spares::default(),
            spare_motion: codec::Tables::default(),
            spare_coded: codec::Tables::default(),
            previous_motion: Vec::new(),
            threads,
            reconstructs: true,
            next_idr_id: 0,
            next_frame_num: 0,
            regrouped: false,
            coarser: false,
            held: Vec::new(),
            spare_held: Vec::new(),
            anchor: Lowres::default(),
            trend: None,
            flash: Lowres::default(),
            long: None,
            lit: Vec::new(),
            stays: None,
            run: 1,
        })
    }

    /// Leaves [`AccessUnit::reconstruction`] empty, which saves copying every
    /// picture. The stream is the same.
    #[must_use]
    pub fn without_reconstruction(mut self) -> Self {
        self.reconstructs = false;
        self
    }

    /// Takes one picture and returns the access units it completes, in
    /// decoding order: none while up to [`B_PICTURES`] pictures wait for the
    /// length of their run or the reference picture after it, otherwise a
    /// reference picture, this one or one that waited, and the B pictures
    /// before it in output order, the middle one of three first. Up to
    /// [`B_PICTURES`] flashes that repeat an earlier one wait beside those
    /// pictures for the light to return, and then come after them.
    /// [`Encoder::finish`] codes the pictures still waiting. A failed call
    /// changes no sequence state and keeps no part of the picture.
    pub fn encode(&mut self, picture: Picture<'_>) -> Result<Vec<AccessUnit>> {
        for (p, scale) in [(picture.y, 1), (picture.cb, 2), (picture.cr, 2)] {
            if p.width != self.settings.width / scale || p.height != self.settings.height / scale {
                return Err(Error::Settings);
            }
        }
        if self.frames >= self.limits.frames {
            return Err(Error::Limit);
        }
        let mut current = self.spare_held.pop().unwrap_or_default();
        let units = self.fitting(|encoder| encoder.place(picture, &mut current));
        if units.is_ok() {
            self.frames += 1;
        }
        if current.samples.capacity() > 0 || current.lowres.allocated() {
            self.recycle(current);
        }
        units
    }

    /// Runs `code`, which changes no sequence state when it fails. After a
    /// kept flash, a picture past a size limit may be one that would have been
    /// an outer B picture without that flash. Where macroblocks choose their
    /// transform size, it may be one that fits when it is predicted from
    /// pictures coded without that choice. When no grouping fits, `code`
    /// therefore runs again, with the quantizer of outer B pictures for every
    /// picture of a group that is too large.
    fn fitting<T>(&mut self, mut code: impl FnMut(&mut Self) -> Result<T>) -> Result<T> {
        let coded = code(self);
        let again = self.regrouped || self.sizes_transform();
        if !again || !matches!(coded, Err(error) if too_large(error)) {
            return coded;
        }
        self.coarser = true;
        let coded = code(self);
        self.coarser = false;
        coded
    }

    /// Codes or holds `picture`, the next picture in output order. `current`
    /// is a spare buffer for it, left empty when the picture keeps it.
    fn place(&mut self, picture: Picture<'_>, current: &mut Held) -> Result<Vec<AccessUnit>> {
        let index = self.frames;
        let interval = self.interval();
        let next = index + 1;
        let idr = index % interval == 0;
        let last = idr || next % interval == 0 || next >= self.limits.frames;
        if self.reorders() != 0 {
            current.lowres.fill(picture.y)?;
            if !idr {
                self.follow(current)?;
            }
        }
        current.activity = match self.settings.rate_mode {
            RateMode::Crf(_) => Some(crate::rate::activity(picture.y)?),
            RateMode::FixedQp(_) => None,
        };
        if !self.lit.is_empty() {
            if current.change() != Change::Large {
                let kept = self.attempt(|copy| {
                    let mut units = copy.keep_flashes(index)?;
                    extend(&mut units, copy.run_on(picture, current, last)?)?;
                    Ok(units)
                });
                // In a run of B pictures they may cost less.
                if !matches!(kept, Err(error) if too_large(error)) {
                    return kept;
                }
            } else if !last && self.lit.len() < self.b_pictures() && self.resembles(current)? {
                self.wait(picture, current)?;
                return Ok(Vec::new());
            }
            return self.attempt(|copy| {
                let mut units = copy.settle(index)?;
                current.follow(&copy.anchor)?;
                extend(&mut units, copy.run_on(picture, current, last)?)?;
                Ok(units)
            });
        }
        if !last && self.reorders() != 0 && self.repeats(current)? {
            self.wait(picture, current)?;
            return Ok(Vec::new());
        }
        self.run_on(picture, current, last)
    }

    /// Measures `current` from the last reference picture, or from the
    /// picture before the flashes that wait.
    fn follow(&self, current: &mut Held) -> Result<()> {
        match self.held.last() {
            Some(before) if !self.lit.is_empty() => current.follow(&before.lowres),
            _ => current.follow(&self.anchor),
        }
    }

    /// Holds `picture`, a flash that repeats, until the light returns.
    fn wait(&mut self, picture: Picture<'_>, current: &mut Held) -> Result<()> {
        self.copy(picture, &mut current.samples)?;
        self.lit.try_reserve(1).map_err(|_| Error::Allocation)?;
        self.lit.push(std::mem::take(current));
        Ok(())
    }

    /// Codes the pictures held as one group, then the flashes that wait and
    /// end before output position `end` as P pictures predicted first from the
    /// flash before them. Each becomes the long-term reference picture, and
    /// the pictures around it are predicted from each other as if it were not
    /// there.
    fn keep_flashes(&mut self, end: u64) -> Result<Vec<AccessUnit>> {
        let mut lit = std::mem::take(&mut self.lit);
        let first = end - lit.len() as u64;
        let offset = if lit.len() == 1 {
            crate::rate::MIDDLE_QP_OFFSET
        } else {
            0
        };
        let mut units = self.flush(first, true)?;
        for (index, mut flash) in (first..).zip(lit.drain(..)) {
            if self.long.is_some() {
                flash.follow(&self.flash)?;
            }
            flash.kept = Some(offset);
            let coded = self.group(self.view(&flash)?, &flash, index, &[], true)?;
            extend(&mut units, coded)?;
            flash.kept = None;
            std::mem::swap(&mut self.flash, &mut flash.lowres);
            self.recycle(flash);
        }
        self.lit = lit;
        self.stays = None;
        Ok(units)
    }

    /// Codes or holds the flashes that wait and end before output position
    /// `end` as if none had waited.
    fn settle(&mut self, end: u64) -> Result<Vec<AccessUnit>> {
        let mut units = Vec::new();
        let mut lit = std::mem::take(&mut self.lit);
        self.frames = end - lit.len() as u64;
        self.stays = Some(self.frames);
        let mut light = Lowres::default();
        for mut flash in lit.drain(..) {
            let source = Held {
                samples: std::mem::take(&mut flash.samples),
                ..Held::default()
            };
            flash.follow(&self.anchor)?;
            light = flash.lowres.duplicate()?;
            extend(
                &mut units,
                self.run_on(self.view(&source)?, &mut flash, false)?,
            )?;
            self.recycle(flash);
            self.frames += 1;
        }
        self.lit = lit;
        self.flash = light;
        Ok(units)
    }

    /// Runs `code` on a copy of the sequence state, which replaces it only
    /// when `code` succeeds.
    fn attempt<T>(&mut self, code: impl FnOnce(&mut Self) -> Result<T>) -> Result<T> {
        let mut copy = self.duplicate()?;
        let value = code(&mut copy)?;
        *self = copy;
        Ok(value)
    }

    /// Holds `picture`, or codes it with the pictures held as the length of
    /// their run decides. A `last` picture ends its run.
    fn run_on(
        &mut self,
        picture: Picture<'_>,
        current: &mut Held,
        last: bool,
    ) -> Result<Vec<AccessUnit>> {
        let index = self.frames;
        let idr = index % self.interval() == 0;
        if !last && self.splits(current.change()) {
            return self.hold_and(picture, current, Self::shorten);
        }
        if last || self.held.len() >= self.longest(current.change()) {
            let flash = self.flash_of(&self.held, &current.lowres)?;
            let mut run = std::mem::take(&mut self.held);
            return match self.group(picture, current, index, &run, false) {
                Ok(units) => {
                    self.learn(&units);
                    if !idr {
                        self.trend = current.costs.trend();
                    }
                    std::mem::swap(&mut self.anchor, &mut current.lowres);
                    self.retire(run.drain(..), flash);
                    self.held = run;
                    Ok(units)
                }
                Err(error) => {
                    let divides = self.divides(run.len(), error);
                    self.held = run;
                    if !divides {
                        Err(error)
                    } else if last {
                        self.hold_and(picture, current, Self::divide)
                    } else {
                        self.hold_and(picture, current, Self::shorten)
                    }
                }
            };
        }
        self.hold(picture, current)?;
        Ok(Vec::new())
    }

    /// Holds `picture` behind the pictures waiting, in `current`.
    fn hold(&mut self, picture: Picture<'_>, current: &mut Held) -> Result<()> {
        self.copy(picture, &mut current.samples)?;
        self.held.try_reserve(1).map_err(|_| Error::Allocation)?;
        self.held.push(std::mem::take(current));
        Ok(())
    }

    /// Whether the next picture, which changed by `change` from the last
    /// reference picture, and the picture before it both changed much. One
    /// such picture may be a flash.
    fn moves(&self, change: Change) -> bool {
        let before = self.held.last().map(Held::change);
        change == Change::Large && before == Some(Change::Large)
    }

    /// The most B pictures the run being held may reach when the next
    /// picture changed by `change`: none right after a kept flash. Clause
    /// 8.2.4.2.3 puts that long-term reference picture last in list 0, but
    /// VideoToolbox's software decoder predicts a B picture from it when it is
    /// the nearest earlier one in output order.
    fn longest(&self, change: Change) -> usize {
        if self.after_flash() {
            return 0;
        }
        let most = self.b_pictures();
        if self.moves(change) {
            self.run.min(most)
        } else {
            most
        }
    }

    /// Whether the first picture that waits, or the next one when none does,
    /// follows a kept flash.
    fn after_flash(&self) -> bool {
        let first = self.frames - self.held.len() as u64;
        self.long.as_ref().is_some_and(|(_, at)| at + 1 == first)
    }

    /// Whether `picture` breaks from the last reference picture and costs
    /// less than half as much to predict from the last flash.
    fn resembles(&self, picture: &Held) -> Result<bool> {
        if !picture.breaks() || !self.flash.allocated() {
            return Ok(false);
        }
        let mut vectors = Vec::new();
        picture.lowres.search(&self.flash, &mut vectors)?;
        let costs = picture.lowres.costs(&self.flash, &vectors)?;
        Ok(costs.inter * 2 < picture.costs.inter)
    }

    /// Whether `picture` starts to repeat the last flash: it resembles it and
    /// also breaks from the picture before it, from which it is then
    /// measured.
    fn repeats(&self, picture: &mut Held) -> Result<bool> {
        if !self.resembles(picture)? {
            return Ok(false);
        }
        let Some(before) = self.held.last() else {
            return Ok(true);
        };
        picture.follow(&before.lowres)?;
        if !picture.breaks() {
            picture.follow(&self.anchor)?;
            return Ok(false);
        }
        Ok(true)
    }

    /// Whether the pictures held, more than the last coded group allows,
    /// turn out not to make a longer run when the next picture changed by
    /// `change`: they move, or the picture that would end the longest run
    /// changed much or hardly at all.
    fn splits(&self, change: Change) -> bool {
        let (held, most) = (self.held.len(), self.b_pictures());
        held > self.run
            && self.run < most
            && (self.moves(change) || (held >= most && change != Change::Slight))
    }

    /// Holds `picture` and codes pictures held with `code`, which takes the
    /// output position after them.
    fn hold_and(
        &mut self,
        picture: Picture<'_>,
        current: &mut Held,
        code: fn(&mut Self, u64) -> Result<Vec<AccessUnit>>,
    ) -> Result<Vec<AccessUnit>> {
        self.hold(picture, current)?;
        let units = code(self, self.frames + 1);
        if units.is_err()
            && let Some(held) = self.held.pop()
        {
            *current = held;
        }
        units
    }

    /// Codes the first group of the pictures held, which end before output
    /// position `end`, or all of them as one group when a picture of the
    /// first is too large: as a B picture it may cost less.
    fn shorten(&mut self, end: u64) -> Result<Vec<AccessUnit>> {
        match self.split(end) {
            Err(error) if too_large(error) && self.held.len() > 2 => self.flush(end, true),
            units => units,
        }
    }

    /// Codes the first two of the pictures held, which end before output
    /// position `end`, as a B picture and the reference picture after it. The
    /// others stay held.
    fn split(&mut self, end: u64) -> Result<Vec<AccessUnit>> {
        let mut held = std::mem::take(&mut self.held);
        let index = end - held.len() as u64 + 1;
        let coded = (|| {
            let (first, rest) = held.split_at_checked(2).ok_or(Error::Internal)?;
            let (anchor, b) = first.split_last().ok_or(Error::Internal)?;
            let mut followed = Vec::new();
            followed
                .try_reserve_exact(rest.len())
                .map_err(|_| Error::Allocation)?;
            for held in rest {
                let mut forward = Vec::new();
                held.lowres.search(&anchor.lowres, &mut forward)?;
                let costs = held.lowres.costs(&anchor.lowres, &forward)?;
                followed.push((forward, costs));
            }
            let flash = self.flash_of(b, &anchor.lowres)?;
            let units = self.group(self.view(anchor)?, anchor, index, b, false)?;
            Ok((units, followed, flash))
        })();
        match coded {
            Ok((units, followed, flash)) => {
                self.learn(&units);
                let mut coded = held.drain(..2);
                if let (Some(b), Some(anchor)) = (coded.next(), coded.next()) {
                    self.ended([b], anchor, flash);
                }
                drop(coded);
                for (held, (forward, costs)) in held.iter_mut().zip(followed) {
                    held.forward = forward;
                    held.costs = costs;
                }
                self.held = held;
                Ok(units)
            }
            Err(error) => {
                self.held = held;
                Err(error)
            }
        }
    }

    /// Whether a group of `b` B pictures that failed with `error` is coded as
    /// shorter groups instead: one of its pictures is too large, and a
    /// reference picture closer to the one before costs less. Near the end
    /// of the sequence's byte limit, that limit may be the cause, and
    /// shorter groups do not help.
    fn divides(&self, b: usize, error: Error) -> bool {
        let left = self.limits.total_bytes.saturating_sub(self.bytes);
        b > 1 && too_large(error) && left / (b as u64 + 1) >= self.limits.access_unit_bytes as u64
    }

    /// Codes the pictures held, which end before output position `end`, as
    /// two groups, because as one they pass a size limit and no later call
    /// can code the rest, or as one group for size when a picture of the two
    /// is too large. The two groups are coded by a copy of the sequence
    /// state, which replaces it only when both succeed.
    fn divide(&mut self, end: u64) -> Result<Vec<AccessUnit>> {
        let coded = self.attempt(|copy| {
            let mut units = copy.split(end)?;
            extend(&mut units, copy.flush(end, true)?)?;
            Ok(units)
        });
        match coded {
            Err(error) if too_large(error) => self.flush(end, true),
            units => units,
        }
    }

    /// A copy of the sequence state that shares the reference pictures and the
    /// planes of the pictures that wait, and takes the spare buffers.
    fn duplicate(&mut self) -> Result<Self> {
        let mut older = Vec::new();
        older
            .try_reserve(REFERENCES)
            .map_err(|_| Error::Allocation)?;
        older.extend(
            self.older
                .iter()
                .map(|(store, at)| (Arc::clone(store), *at)),
        );
        let mut held = Vec::new();
        held.try_reserve(B_PICTURES + 1)
            .map_err(|_| Error::Allocation)?;
        for picture in &self.held {
            held.push(picture.duplicate()?);
        }
        let mut lit = Vec::new();
        lit.try_reserve(self.lit.len())
            .map_err(|_| Error::Allocation)?;
        for picture in &self.lit {
            lit.push(picture.duplicate()?);
        }
        Ok(Self {
            reference: self.reference.clone(),
            older,
            previous_motion: duplicate(&self.previous_motion)?,
            held,
            lit,
            anchor: self.anchor.duplicate()?,
            flash: self.flash.duplicate()?,
            long: self.long.clone(),
            spare_references: std::mem::take(&mut self.spare_references),
            spare_planes: std::mem::take(&mut self.spare_planes),
            spare_decisions: std::mem::take(&mut self.spare_decisions),
            spare_motion: std::mem::take(&mut self.spare_motion),
            spare_coded: std::mem::take(&mut self.spare_coded),
            spare_held: std::mem::take(&mut self.spare_held),
            ..*self
        })
    }

    /// Sets the length of the next run from the access units of a coded
    /// group: up to [`B_PICTURES`] after B pictures that are not reference
    /// pictures and cost less than 1/[`B_RUN_RATIO`] of their reference
    /// picture's bytes, otherwise one. A group without B pictures leaves it
    /// as it is.
    fn learn(&mut self, units: &[AccessUnit]) {
        let Some((anchor, b)) = units.split_first().filter(|(_, b)| !b.is_empty()) else {
            return;
        };
        let b = if self.middle {
            b.get(1..).unwrap_or(b)
        } else {
            b
        };
        let bytes = |unit: &AccessUnit| unit.nals.iter().map(Vec::len).sum::<usize>();
        let b_bytes: usize = b.iter().map(bytes).sum();
        self.run = if b_bytes.saturating_mul(B_RUN_RATIO) < bytes(anchor).saturating_mul(b.len()) {
            B_PICTURES
        } else {
            1
        };
    }

    /// Recycles the B pictures of a run that `anchor` ended, which becomes
    /// the last reference picture.
    fn ended(
        &mut self,
        run: impl IntoIterator<Item = Held>,
        mut anchor: Held,
        flash: Option<usize>,
    ) {
        self.trend = anchor.costs.trend();
        std::mem::swap(&mut self.anchor, &mut anchor.lowres);
        self.retire(run, flash);
        self.recycle(anchor);
    }

    /// The last flash among `run`, B pictures that `anchor` ends: a picture
    /// that breaks from the last reference picture and from the last picture
    /// before it that does not, when the next one that does not, or `anchor`,
    /// did not change much from the latter.
    fn flash_of(&self, run: &[Held], anchor: &Lowres) -> Result<Option<usize>> {
        let mut vectors = Vec::new();
        let mut measure = |picture: &Lowres, from: &Lowres| -> Result<(Costs, usize)> {
            picture.search(from, &mut vectors)?;
            Ok((picture.costs(from, &vectors)?, vectors.len()))
        };
        let (mut flash, mut before) = (None, &self.anchor);
        for (at, held) in run.iter().enumerate() {
            if held.breaks() {
                let (costs, blocks) = measure(&held.lowres, before)?;
                if breaks(&costs, blocks) {
                    let after = run.iter().skip(at + 1).find(|held| !held.breaks());
                    let after = after.map_or(anchor, |held| &held.lowres);
                    let (costs, _) = measure(after, before)?;
                    if Change::new((costs.inter, costs.intra)) != Change::Large {
                        flash = Some(at);
                    }
                    continue;
                }
            }
            before = &held.lowres;
        }
        Ok(flash)
    }

    /// Recycles the B pictures of a coded run and remembers the one at `flash`
    /// as the last flash.
    fn retire(&mut self, run: impl IntoIterator<Item = Held>, flash: Option<usize>) {
        for (at, mut held) in run.into_iter().enumerate() {
            if flash == Some(at) {
                std::mem::swap(&mut self.flash, &mut held.lowres);
            }
            self.recycle(held);
        }
    }

    fn recycle(&mut self, mut held: Held) {
        if Arc::get_mut(&mut held.samples).is_none() {
            held.samples = Arc::default();
        }
        if self.spare_held.try_reserve(1).is_ok() {
            self.spare_held.push(held);
        }
    }

    /// Codes the pictures still waiting for a later reference picture, the
    /// last of them as that reference picture, and returns their access
    /// units in decoding order. Later pictures continue the sequence. A
    /// failed call changes no sequence state.
    pub fn finish(&mut self) -> Result<Vec<AccessUnit>> {
        self.fitting(Self::empty)
    }

    /// Codes the pictures that wait, as [`Encoder::finish`] does.
    fn empty(&mut self) -> Result<Vec<AccessUnit>> {
        let end = self.frames;
        if !self.lit.is_empty() {
            return self.attempt(|copy| {
                let mut units = copy.settle(end)?;
                extend(&mut units, copy.empty()?)?;
                Ok(units)
            });
        }
        match self.flush(end, false) {
            Err(error) if self.divides(self.held.len().saturating_sub(1), error) => {
                self.divide(end)
            }
            units => units,
        }
    }

    /// Codes the pictures held, which end before output position `end`, as
    /// one group. `whole` is that of [`Encoder::group`].
    fn flush(&mut self, end: u64, whole: bool) -> Result<Vec<AccessUnit>> {
        let mut run = std::mem::take(&mut self.held);
        let Some(anchor) = run.pop() else {
            self.held = run;
            return Ok(Vec::new());
        };
        let coded = (|| {
            let flash = self.flash_of(&run, &anchor.lowres)?;
            let view = self.view(&anchor)?;
            let units = self.group(view, &anchor, end - 1, &run, whole)?;
            Ok((units, flash))
        })();
        match coded {
            Ok((units, flash)) => {
                self.learn(&units);
                self.ended(run.drain(..), anchor, flash);
                self.held = run;
                Ok(units)
            }
            Err(error) => {
                run.push(anchor);
                self.held = run;
                Err(error)
            }
        }
    }

    /// Encodes a picture that completes exactly one access unit.
    #[cfg(test)]
    pub(crate) fn encode_one(&mut self, picture: Picture<'_>) -> Result<AccessUnit> {
        let mut units = self.encode(picture)?;
        assert_eq!(
            units.len(),
            1,
            "the picture waited for a later reference picture"
        );
        units.pop().ok_or(Error::Internal)
    }

    fn interval(&self) -> u64 {
        match self.settings.gop {
            Gop::AllIntra => 1,
            Gop::Fixed { idr_interval } => u64::from(idr_interval),
        }
    }

    /// Whether macroblocks choose their transform size, which takes the High
    /// profile: only inter macroblocks do, so a sequence of IDR pictures
    /// keeps the Main profile.
    pub(crate) fn sizes_transform(&self) -> bool {
        #[cfg(test)]
        if crate::tests::MAIN_PROFILE.get() {
            return false;
        }
        self.interval() > 1
    }

    fn b_pictures(&self) -> usize {
        #[cfg(test)]
        return crate::tests::B_PICTURES.get();
        #[cfg(not(test))]
        B_PICTURES
    }

    /// Whether the middle B picture of a run of three is a reference
    /// picture.
    fn pyramid(&self) -> bool {
        self.b_pictures() >= 3
    }

    /// max_num_reorder_frames: a B picture follows the reference picture
    /// after it in decoding order, and the outer B pictures of a run of
    /// three also follow its middle B picture.
    pub(crate) fn reorders(&self) -> u8 {
        if self.interval() < 3 || self.b_pictures() == 0 {
            0
        } else if self.pyramid() {
            2
        } else {
            1
        }
    }

    /// max_num_ref_frames and max_dec_frame_buffering when pictures reorder:
    /// the two reference pictures around a run, and its middle B picture.
    pub(crate) fn reference_frames(&self) -> u32 {
        (2 + u32::from(self.pyramid())).max(REFERENCES as u32)
    }

    /// The most reference pictures the decoder holds: one when pictures do
    /// not reorder, whose SPS signals max_num_ref_frames = 1.
    fn held_references(&self) -> usize {
        if self.reorders() == 0 {
            1
        } else {
            self.reference_frames() as usize
        }
    }

    /// Follows the decoder's marking of reference pictures (clause 8.2.5)
    /// after a group: an IDR picture leaves only itself; a P picture that
    /// `released` the middle B picture of the run before (memory management
    /// operation 1) or else the sliding window drops the oldest beyond the
    /// held count, and so does the middle B picture of the group, `middle`.
    /// A P picture kept as the long-term reference picture, `long`, takes the
    /// place of the one before it (operation 6), or else of the oldest beyond
    /// the held count (operation 1). Any other from `stays` on releases it
    /// (operation 2).
    fn mark(
        &mut self,
        (idr, long): (bool, bool),
        (released, drops): (bool, bool),
        anchor: Option<codec::Reference>,
        index: u64,
        middle: Option<(codec::Reference, u64)>,
    ) {
        let mut capacity = self.held_references();
        let mut dropped = Vec::new();
        if long {
            if released {
                dropped.extend(self.older.pop());
            }
            if drops {
                dropped.push(self.older.remove(0));
            }
            let kept = anchor.map(|store| (Arc::new(store), index));
            dropped.extend(std::mem::replace(&mut self.long, kept));
            return self.spare(dropped);
        }
        let previous = self
            .reference
            .take()
            .map(|store| (store, self.reference_at));
        if idr || anchor.is_none() {
            dropped.append(&mut self.older);
            dropped.extend(self.long.take());
            dropped.extend(previous);
        } else {
            if released {
                dropped.extend(self.older.pop());
            }
            if drops {
                dropped.push(self.older.remove(0));
            }
            if self.releases(index) {
                dropped.extend(self.long.take());
            }
            self.older.extend(previous);
        }
        capacity -= usize::from(self.long.is_some());
        let mut slide = |older: &mut Vec<(Arc<codec::Reference>, u64)>, keep: usize| {
            let excess = older.len().saturating_sub(keep);
            dropped.extend(older.drain(..excess));
        };
        slide(&mut self.older, capacity.saturating_sub(1));
        if let Some(middle) = middle {
            check_number(middle.0.number, &self.older);
            slide(&mut self.older, capacity.saturating_sub(2));
            self.older.push((Arc::new(middle.0), middle.1));
        }
        self.reference = anchor.map(Arc::new);
        self.reference_at = index;
        self.spare(dropped);
    }

    /// How many frame_num values back the oldest short-term reference picture
    /// is when the P picture at output position `index` marks it unused for
    /// reference (memory management operation 1): when `long`, the picture is
    /// kept itself, and there is no room. Without that operation, a picture
    /// kept or one that releases the long-term reference picture leaves the
    /// oldest in place, and the next frame_num must not reach it again.
    fn dropped(&self, (idr, long): (bool, bool), index: u64) -> Option<u8> {
        if idr || !(long || self.releases(index)) {
            return None;
        }
        let short = 1 + self.older.len() - usize::from(self.middle);
        let (oldest, _) = self.older.first()?;
        let back = self.next_frame_num.wrapping_sub(oldest.number) % FRAME_NUMS;
        let full = long && short >= self.held_references();
        (full || back == FRAME_NUMS - 1).then_some(back)
    }

    /// Whether the P picture at output position `index`, not kept itself,
    /// releases the long-term reference picture: the light stayed on.
    fn releases(&self, index: u64) -> bool {
        self.long.is_some() && self.stays.is_some_and(|at| index >= at)
    }

    /// Recycles reference pictures the decoder no longer holds.
    fn spare(&mut self, dropped: Vec<(Arc<codec::Reference>, u64)>) {
        for (store, _) in dropped {
            if let Some(store) = Arc::into_inner(store)
                && self.spare_references.try_reserve(1).is_ok()
            {
                self.spare_references.push(store);
            }
        }
    }

    /// Copies the visible planes of `picture` into `samples`, tightly packed.
    fn copy(&self, picture: Picture<'_>, samples: &mut Arc<Vec<u8>>) -> Result<()> {
        let (width, height) = (self.settings.width, self.settings.height);
        if Arc::get_mut(samples).is_none() {
            *samples = Arc::default();
        }
        let samples = Arc::get_mut(samples).ok_or(Error::Internal)?;
        let size = width * height * 3 / 2;
        samples
            .try_reserve_exact(size.saturating_sub(samples.len()))
            .map_err(|_| Error::Allocation)?;
        samples.resize(size, 0);
        let mut rows = samples.chunks_exact_mut(width);
        for y in 0..height {
            picture
                .y
                .copy_row(rows.next().ok_or(Error::Internal)?, 0, y)?;
        }
        let mut rows = samples
            .get_mut(width * height..)
            .ok_or(Error::Internal)?
            .chunks_exact_mut(width / 2);
        for plane in [picture.cb, picture.cr] {
            for y in 0..height / 2 {
                plane.copy_row(rows.next().ok_or(Error::Internal)?, 0, y)?;
            }
        }
        Ok(())
    }

    fn view<'a>(&self, held: &'a Held) -> Result<Picture<'a>> {
        let (width, height) = (self.settings.width, self.settings.height);
        let (y, chroma) = held
            .samples
            .split_at_checked(width * height)
            .ok_or(Error::Internal)?;
        let (cb, cr) = chroma
            .split_at_checked(width * height / 4)
            .ok_or(Error::Internal)?;
        Ok(Picture {
            y: Plane::new(y, width, width, height)?,
            cb: Plane::new(cb, width / 2, width / 2, height / 2)?,
            cr: Plane::new(cr, width / 2, width / 2, height / 2)?,
        })
    }

    /// Codes `anchor`, the picture at output position `index`, as an IDR or
    /// P picture, then `held`, the pictures before it in output order, as B
    /// pictures predicted from the reference picture before them and from
    /// `anchor`. Sequence state changes only when every picture is coded. A
    /// group past a size limit is coded once more without the 8x8 transform,
    /// which can cost a few bytes, and then for size, but without `whole` for
    /// size only when its caller cannot code shorter groups instead. An IDR
    /// picture that then fits but for the parameter sets that the transform
    /// adds is quantized coarser.
    fn group(
        &mut self,
        anchor: Picture<'_>,
        look: &Held,
        index: u64,
        held: &[Held],
        whole: bool,
    ) -> Result<Vec<AccessUnit>> {
        let interval = self.interval();
        let idr = index % interval == 0;
        let next = index + 1;
        let mut store = if !held.is_empty() || (next % interval != 0 && next < self.limits.frames) {
            Some(codec::Reference::reuse(
                self.spare_references.pop(),
                (self.coded_width, self.coded_height),
                (self.coded_width / 2, self.coded_height / 2),
            )?)
        } else {
            None
        };
        let middle = self.pyramid() && held.len() == 3;
        let drops = self.dropped((idr, look.kept.is_some()), index).is_some();
        let offset = look.kept.unwrap_or(0);
        let last = whole || !self.divides(held.len(), Error::Limit);
        let coarser = self.coarser && !idr && look.kept.is_none();
        let eight = self.sizes_transform();
        let mut code = |offset, compact, eight, extra| {
            self.code(
                (anchor, offset, compact, eight, extra),
                look,
                index,
                held,
                store.as_mut(),
                middle,
            )
        };
        let mut coded = code(offset, false, eight, 0);
        if eight && matches!(coded, Err(error) if too_large(error)) {
            coded = code(offset, false, false, 0);
        }
        if last && matches!(coded, Err(error) if too_large(error)) {
            coded = code(offset, true, false, 0);
            if coarser && matches!(coded, Err(error) if too_large(error)) {
                let offset = crate::rate::OUTER_QP_OFFSET;
                coded = code(offset, true, false, 0);
                if eight && matches!(coded, Err(error) if too_large(error)) {
                    coded = code(offset, true, false, EXTRA_QP);
                }
            }
        }
        if idr && eight && matches!(coded, Err(error) if too_large(error)) {
            let limit = self.limits.access_unit_bytes;
            self.limits.access_unit_bytes = limit.saturating_add(TRANSFORM_SET_BYTES);
            let fits = [false, true].into_iter().any(|compact| {
                let job = (anchor, 0, compact, false, 0);
                self.code(job, look, index, held, None, middle).is_ok()
            });
            self.limits.access_unit_bytes = limit;
            if fits {
                coded = self.code(
                    (anchor, crate::rate::OUTER_QP_OFFSET, true, false, 0),
                    look,
                    index,
                    held,
                    store.as_mut(),
                    middle,
                );
            }
        }
        match coded {
            Ok((units, (bytes, frame_num), (planes, motion), kept)) => {
                self.bytes = bytes;
                self.next_frame_num = frame_num;
                self.regrouped |= look.kept.is_some();
                let released = !idr && self.middle;
                self.middle = middle;
                if idr {
                    self.next_idr_id ^= 1;
                }
                self.mark(
                    (idr, look.kept.is_some()),
                    (released, drops),
                    store,
                    index,
                    kept,
                );
                self.spare_planes = planes;
                let previous = std::mem::replace(&mut self.previous_motion, motion);
                self.spare_motion.recycle(previous);
                Ok(units)
            }
            Err(error) => {
                if let Some(store) = store
                    && self.spare_references.try_reserve(1).is_ok()
                {
                    self.spare_references.push(store);
                }
                Err(error)
            }
        }
    }

    /// Codes `anchor`, then the pictures of `held` together, and returns
    /// their access units, the sequence's bytes and next `frame_num`, the
    /// spare reconstruction planes and `anchor`'s motion. With `middle`,
    /// the middle picture of `held` is coded first as a reference picture,
    /// and each outer picture is predicted from it and from the reference
    /// picture on its other side. A P picture is quantized `offset` coarser
    /// and B pictures at least as much. With `compact`, intra macroblocks are
    /// decided for size, and an I picture keeps the QP it has in a sequence
    /// of I pictures alone. With `eight`, macroblocks may use the 8x8
    /// transform. Every picture is quantized `extra` coarser still.
    #[allow(clippy::type_complexity)]
    fn code(
        &mut self,
        (anchor, offset, compact, eight, extra): (Picture<'_>, i8, bool, bool, u8),
        look: &Held,
        index: u64,
        held: &[Held],
        mut store: Option<&mut codec::Reference>,
        middle: bool,
    ) -> Result<(
        Vec<AccessUnit>,
        (u64, u8),
        (Vec<[codec::FramePlane; 3]>, Vec<crate::motion::MotionMb>),
        Option<(codec::Reference, u64)>,
    )> {
        let interval = self.interval();
        let idr = index % interval == 0;
        if idr && !held.is_empty() {
            return Err(Error::Internal);
        }
        let order = |i: u64| u32::try_from(i % interval).map_err(|_| Error::Internal);
        let mode = self.settings.rate_mode;
        let picture_qp = |picture: &Held, intra, offset| {
            crate::rate::picture_qp(mode, picture.activity, intra, offset)
                .map(|qp| (qp + extra).min(51))
        };
        let mut units = Vec::new();
        units
            .try_reserve_exact(held.len() + 1)
            .map_err(|_| Error::Allocation)?;
        let mut bytes = self.bytes;
        let mut list0 = Vec::new();
        let mut distances = [1; REFERENCES];
        if !idr {
            let previous = self
                .reference
                .as_deref()
                .map(|store| (store, self.reference_at));
            let older = self.older.iter().rev().map(|(store, at)| (&**store, *at));
            let long = self.long.as_ref().map(|(store, at)| (&**store, *at));
            let (first, last) = if look.kept.is_some() {
                (long, None)
            } else {
                (None, long)
            };
            let list = first.into_iter().chain(previous).chain(older).chain(last);
            for ((store, at), distance) in list.zip(&mut distances) {
                *distance = u32::try_from(index - at).map_err(|_| Error::Internal)?;
                list0.try_reserve(1).map_err(|_| Error::Allocation)?;
                list0.push(store);
            }
            if list0.is_empty() {
                return Err(Error::Internal);
            }
        }
        let brightness = if self.reorders() == 0 {
            Brightness::Different
        } else if look.costs.brightness == Brightness::Shifted && look.costs.trend() == self.trend {
            Brightness::Shifted
        } else {
            held.iter()
                .chain([look])
                .map(|picture| picture.costs.brightness)
                .max()
                .unwrap_or_default()
                .min(Brightness::Different)
        };
        let frame_num = if idr { 0 } else { self.next_frame_num };
        let dropped = self.dropped((idr, look.kept.is_some()), index);
        if !idr {
            check_number(frame_num, &self.older);
        }
        let keep = look.kept.map(|_| syntax::Keep {
            first: self.long.is_some(),
        });
        if let Some(store) = store.as_deref_mut() {
            store.number = frame_num;
        }
        let slice = syntax::Slice {
            idr,
            b: false,
            reference: true,
            release: !idr && self.middle,
            keep,
            dropped,
            forget: !idr && look.kept.is_none() && self.releases(index),
            active: [u8::try_from(list0.len()).map_err(|_| Error::Internal)?, 0],
            id: self.next_idr_id,
            frame_num,
            order: order(index)?,
            qp: picture_qp(
                look,
                interval == 1 || (idr && compact),
                if idr && interval > 1 && !compact {
                    crate::rate::I_QP_OFFSET
                } else {
                    offset
                },
            )?,
            compact,
            brightness,
            eight,
        };
        let hints = if !idr && self.reorders() != 0 {
            Some(self.hints(&look.lowres, &look.forward, &[])?)
        } else {
            None
        };
        let mut spares = std::mem::take(&mut self.spare_planes);
        spares
            .try_reserve(held.len() + 1)
            .map_err(|_| Error::Allocation)?;
        let encoded = codec::picture(
            self,
            codec::Job {
                input: anchor,
                slice,
                refs: [&list0[..], &[]],
                distances,
                colocated: hints.as_deref().unwrap_or(&self.previous_motion),
                hints: &[],
                spare: spares.pop(),
                reference: store.as_deref_mut(),
            },
        )?;
        if let Some(hints) = hints {
            self.spare_motion.recycle(hints);
        }
        let frame_num = (slice.frame_num + 1) % 16;
        units.push(self.unit(encoded.nal, idr, encoded.reconstruction, index, &mut bytes)?);
        spares.push(encoded.planes);
        let motion = encoded.motion;
        if held.is_empty() {
            return Ok((units, (bytes, frame_num), (spares, motion), None));
        }
        if middle {
            let [before, centre, after] = held else {
                return Err(Error::Internal);
            };
            let mut backward = Vec::new();
            let mut forward = Vec::new();
            centre.lowres.search(&look.lowres, &mut backward)?;
            let centre_hints = self.hints(&centre.lowres, &centre.forward, &backward)?;
            before.lowres.search(&centre.lowres, &mut backward)?;
            let before_hints = self.hints(&before.lowres, &before.forward, &backward)?;
            after.lowres.search(&look.lowres, &mut backward)?;
            after.lowres.search(&centre.lowres, &mut forward)?;
            let after_hints = self.hints(&after.lowres, &forward, &backward)?;
            let mut kept = codec::Reference::reuse(
                self.spare_references.pop(),
                (self.coded_width, self.coded_height),
                (self.coded_width / 2, self.coded_height / 2),
            )?;
            kept.number = frame_num;
            let previous = self.reference.as_deref().ok_or(Error::Internal)?;
            let next = &*store.ok_or(Error::Internal)?;
            let first = index - 3;
            let outer = (frame_num + 1) % 16;
            let b_slice =
                |reference: bool, presentation: u64, picture: &Held| -> Result<syntax::Slice> {
                    Ok(syntax::Slice {
                        idr: false,
                        b: true,
                        reference,
                        release: false,
                        keep: None,
                        dropped: None,
                        forget: false,
                        active: [1; 2],
                        id: self.next_idr_id,
                        frame_num: if reference { frame_num } else { outer },
                        order: order(presentation)?,
                        qp: picture_qp(
                            picture,
                            false,
                            if reference {
                                crate::rate::MIDDLE_QP_OFFSET.max(offset)
                            } else {
                                crate::rate::OUTER_QP_OFFSET
                            },
                        )?,
                        compact,
                        brightness,
                        eight,
                    })
                };
            let input = self.view(centre)?;
            let (before_list, after_list) = ([previous], [next]);
            let coded = codec::picture(
                self,
                codec::Job {
                    input,
                    slice: b_slice(true, first + 1, centre)?,
                    refs: [&before_list[..], &after_list[..]],
                    distances: [1; REFERENCES],
                    colocated: &motion,
                    hints: &centre_hints,
                    spare: spares.pop(),
                    reference: Some(&mut kept),
                },
            )?;
            units.push(self.unit(
                coded.nal,
                false,
                coded.reconstruction,
                first + 1,
                &mut bytes,
            )?);
            spares.push(coded.planes);
            let centre_motion = coded.motion;
            let mut jobs = Vec::new();
            jobs.try_reserve_exact(2).map_err(|_| Error::Allocation)?;
            let centre_list = [&kept];
            for (presentation, picture, refs, colocated, hints) in [
                (
                    first,
                    before,
                    [&before_list[..], &centre_list[..]],
                    &centre_motion,
                    &before_hints,
                ),
                (
                    first + 2,
                    after,
                    [&centre_list[..], &after_list[..]],
                    &motion,
                    &after_hints,
                ),
            ] {
                let input = self.view(picture)?;
                jobs.push(codec::Job {
                    input,
                    slice: b_slice(false, presentation, picture)?,
                    refs,
                    distances: [1; REFERENCES],
                    colocated,
                    hints,
                    spare: spares.pop(),
                    reference: None,
                });
            }
            let (encoded, coded) = codec::pictures(self, jobs);
            for table in [centre_motion, centre_hints, before_hints, after_hints] {
                self.spare_motion.recycle(table);
            }
            for (presentation, encoded) in [first, first + 2].into_iter().zip(encoded) {
                self.spare_motion.recycle(encoded.motion);
                units.push(self.unit(
                    encoded.nal,
                    false,
                    encoded.reconstruction,
                    presentation,
                    &mut bytes,
                )?);
                spares.push(encoded.planes);
            }
            coded?;
            return Ok((
                units,
                (bytes, outer),
                (spares, motion),
                Some((kept, first + 1)),
            ));
        }
        let (before_list, after_list) = (
            [self.reference.as_deref().ok_or(Error::Internal)?],
            [&*store.ok_or(Error::Internal)?],
        );
        let refs = [&before_list[..], &after_list[..]];
        let first = index - held.len() as u64;
        let mut hints = Vec::new();
        hints
            .try_reserve_exact(held.len())
            .map_err(|_| Error::Allocation)?;
        let mut jobs = Vec::new();
        jobs.try_reserve_exact(held.len())
            .map_err(|_| Error::Allocation)?;
        let mut prepared = Ok(());
        for held in held {
            let mut backward = Vec::new();
            match held
                .lowres
                .search(&look.lowres, &mut backward)
                .and_then(|_| self.hints(&held.lowres, &held.forward, &backward))
            {
                Ok(seeds) => hints.push(seeds),
                Err(error) => {
                    prepared = Err(error);
                    break;
                }
            }
        }
        for ((presentation, held), hints) in (first..).zip(held).zip(&hints) {
            let job = (|| {
                let input = self.view(held)?;
                Ok(codec::Job {
                    input,
                    slice: syntax::Slice {
                        idr: false,
                        b: true,
                        reference: false,
                        release: false,
                        keep: None,
                        dropped: None,
                        forget: false,
                        active: [1; 2],
                        id: self.next_idr_id,
                        frame_num,
                        order: order(presentation)?,
                        qp: picture_qp(held, false, crate::rate::B_QP_OFFSET.max(offset))?,
                        compact,
                        brightness,
                        eight,
                    },
                    refs,
                    distances: [1; REFERENCES],
                    colocated: &motion,
                    hints,
                    spare: None,
                    reference: None,
                })
            })();
            match job {
                Ok(mut job) => {
                    job.spare = spares.pop();
                    jobs.push(job);
                }
                Err(error) => {
                    prepared = Err(error);
                    break;
                }
            }
        }
        let (encoded, coded) = codec::pictures(self, jobs);
        for table in hints {
            self.spare_motion.recycle(table);
        }
        for (presentation, encoded) in (first..).zip(encoded) {
            self.spare_motion.recycle(encoded.motion);
            units.push(self.unit(
                encoded.nal,
                false,
                encoded.reconstruction,
                presentation,
                &mut bytes,
            )?);
            spares.push(encoded.planes);
        }
        coded.and(prepared)?;
        Ok((units, (bytes, frame_num), (spares, motion), None))
    }

    /// Search seeds for the picture with quarter-resolution luma `lowres`:
    /// in each macroblock, its quarter-resolution `forward` vector from the
    /// last reference picture's source in list 0 and its `backward` vector
    /// from the next one's, when given, in list 1.
    fn hints(
        &self,
        lowres: &Lowres,
        forward: &[(i32, i32)],
        backward: &[(i32, i32)],
    ) -> Result<Vec<crate::motion::MotionMb>> {
        let (columns, rows) = lowres.macroblocks();
        let (width, height) = (self.coded_width / 16, self.coded_height / 16);
        let mut field = self.spare_motion.take(width * height)?;
        let vector = |vectors: &[(i32, i32)], at: usize| {
            vectors.get(at).map(|&(x, y)| crate::motion::Mv {
                x: x * 16,
                y: y * 16,
            })
        };
        for y in 0..height {
            for x in 0..width {
                let at = y.min(rows.saturating_sub(1)) * columns + x.min(columns.saturating_sub(1));
                field.push(crate::motion::MotionMb {
                    intra: false,
                    vectors: [vector(forward, at).ok_or(Error::Internal)?; 16],
                    back: [vector(backward, at).unwrap_or_default(); 16],
                    lists: [crate::motion::L0; 16],
                    refs: [[0; 16]; 2],
                });
            }
        }
        Ok(field)
    }

    /// The access unit of a coded slice, after the sequence and all picture
    /// parameter sets when it is an IDR picture, counted into the sequence's
    /// `bytes`.
    fn unit(
        &self,
        slice: Vec<u8>,
        idr: bool,
        reconstruction: Vec<u8>,
        presentation: u64,
        bytes: &mut u64,
    ) -> Result<AccessUnit> {
        let mut nals = Vec::new();
        nals.try_reserve_exact(6).map_err(|_| Error::Allocation)?;
        if idr {
            let mut sps = Bits::new(self.limits.access_unit_bytes);
            syntax::sps(&mut sps, self)?;
            nals.push(sps.nal(0x67)?);
            let sets: &[_] = if self.sizes_transform() {
                &[(true, true), (false, false), (true, false), (false, true)]
            } else {
                &[(true, false), (false, false)]
            };
            for (cabac, eight) in sets {
                let mut pps = Bits::new(self.limits.access_unit_bytes);
                syntax::pps(&mut pps, self, *cabac, *eight)?;
                nals.push(pps.nal(0x68)?);
            }
        }
        nals.push(slice);
        let size: usize = nals.iter().map(Vec::len).sum();
        let total = bytes.checked_add(size as u64).ok_or(Error::Limit)?;
        if size > self.limits.access_unit_bytes || total > self.limits.total_bytes {
            return Err(Error::Limit);
        }
        *bytes = total;
        Ok(AccessUnit {
            nals,
            reconstruction,
            presentation,
        })
    }
}

fn extend(units: &mut Vec<AccessUnit>, more: Vec<AccessUnit>) -> Result<()> {
    units
        .try_reserve(more.len())
        .map_err(|_| Error::Allocation)?;
    units.extend(more);
    Ok(())
}

/// Debug builds and tests stop when a picture takes the frame_num of an
/// `older` short-term reference picture that the decoder still holds: clause
/// 8.2.5.3 would then remove another picture than the oldest.
fn check_number(number: u8, older: &[(Arc<codec::Reference>, u64)]) {
    if cfg!(any(test, debug_assertions)) {
        assert!(older.iter().all(|(store, _)| store.number != number));
    }
}

/// More bytes than the parameter sets of a sequence that may use the 8x8
/// transform take beyond those of one that may not.
const TRANSFORM_SET_BYTES: usize = 12;

/// How much coarser still a group is quantized that is too large with the
/// quantizer of outer B pictures, which outer B pictures always have.
const EXTRA_QP: u8 = 3;

/// Whether a group failed because a picture or macroblock of it is too large.
fn too_large(error: Error) -> bool {
    matches!(
        error,
        Error::MacroblockLimit | Error::Limit | Error::Coefficient | Error::Syntax
    )
}

pub(crate) fn duplicate<T: Copy>(from: &[T]) -> Result<Vec<T>> {
    let mut v = Vec::new();
    v.try_reserve_exact(from.len())
        .map_err(|_| Error::Allocation)?;
    v.extend_from_slice(from);
    Ok(v)
}

pub(crate) fn zeros<T: Clone + Default>(n: usize) -> Result<Vec<T>> {
    let mut v = Vec::new();
    v.try_reserve_exact(n).map_err(|_| Error::Allocation)?;
    v.resize(n, T::default());
    Ok(v)
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::indexing_slicing)]
mod state;
