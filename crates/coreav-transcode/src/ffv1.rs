//! Sample-preserving FFV1 output through the existing Matroska writer.

use std::fmt;
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::Path;
use std::time::Instant;

use coreav_decode::{Backend, Frame, Packet};
use coreav_frame::{ColorInfo, Orientation, Picture, PixelFormat, Pixels};
use coreav_isobmff::{Color, Rational, Source};
use coreav_mkv::write::{
    CodecId, Display, Flags, Media, Metadata, Options as WriteOptions, PACKET_CHARGE,
    Packet as OutputPacket, Track,
};
use coreav_thumbnail::{StreamPacket, ThumbnailOptions};

use crate::encoder::PixelShape;
use crate::pipeline::{Colors, opening};
use crate::progress::{TimeLimit, followed};

/// Source admission and independent resource limits for one encode.
#[derive(Clone, Debug)]
pub struct Options {
    /// Demuxer, selected stream, decoder policy and decoder limits.
    pub source: ThumbnailOptions,
    /// Whether the caller's source-header preflight established progressive video.
    pub progressive: bool,
    /// A required decoded format, without conversion.
    pub pixel_format: Option<PixelFormat>,
    /// The pixel shape that the FFV1 stream and the Matroska header state.
    /// [`PixelShape::File`] takes the one of the source's container and says
    /// nothing without one; `Stream(None)` states it as unknown.
    pub shape: PixelShape,
    /// The time in a Matroska source that is 0 in the output. Without one, that
    /// is the file's earliest packet.
    pub start: Option<Rational>,
    /// The rate, a fraction, to whose nearest frames the pictures move. They
    /// keep their times without one, and where two would share a frame.
    pub rate: Option<(u64, u64)>,
    /// The source's frame rate, a fraction, that gives the track's frame
    /// duration where the pictures keep to it.
    pub frame_rate: Option<(u64, u64)>,
    /// Refuses a source whose pictures keep their times.
    pub whole_frames: bool,
    /// The tags of the source's file, then those of its stream.
    pub tags: [Vec<(String, String)>; 2],
    /// Which of them replace bytes that are not UTF-8.
    pub replaced_texts: coreav_mkv::ReplacedTexts,
    /// Whether the source selects its stream by default.
    pub default: bool,
    /// Limits for sample coding and its returned packet.
    pub encoder: coreav_ffv1::Limits,
    /// Maximum size of the temporary encoded-packet file.
    pub max_spool_bytes: u64,
    /// When the work ends, in place of the decoder's `timeout`.
    pub time: Option<TimeLimit>,
}

impl Default for Options {
    fn default() -> Self {
        Self {
            source: ThumbnailOptions::at(Rational::from_int(0)),
            progressive: false,
            pixel_format: None,
            shape: PixelShape::File,
            start: None,
            rate: None,
            frame_rate: None,
            whole_frames: false,
            tags: Default::default(),
            replaced_texts: Default::default(),
            default: true,
            encoder: coreav_ffv1::Limits::default(),
            max_spool_bytes: crate::pipeline::MAX_SPOOL_BYTES,
            time: None,
        }
    }
}

/// A failed encode, without external-encoder discovery or fallback.
#[derive(Debug)]
pub enum Error {
    /// A source or requested transformation outside the supported subset.
    Unsupported(&'static str),
    /// A decoded frame violates an encode that has already started.
    InvalidFrame(&'static str),
    /// An index, spool, dimension, timestamp or allocation bound was exceeded.
    Limit,
    /// The command deadline elapsed.
    Timeout,
    /// Source demuxing failed.
    Source(coreav_thumbnail::Error),
    /// The selected decoder failed.
    Decode(coreav_decode::Error),
    /// Sample coding failed.
    Encode(coreav_ffv1::Error),
    /// Matroska layout or output failed.
    Matroska(coreav_mkv::Error),
    /// Creating or reopening the bounded spool failed.
    Storage(crate::pipeline::Error),
    /// Reading or writing the spool or destination failed.
    Io(std::io::ErrorKind),
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Unsupported(why) | Self::InvalidFrame(why) => write!(f, "FFV1: {why}"),
            Self::Limit => f.write_str("FFV1 resource or arithmetic limit exceeded"),
            Self::Timeout => f.write_str("FFV1 command deadline exceeded"),
            Self::Source(e) => write!(f, "{e}"),
            Self::Decode(e) => write!(f, "{e}"),
            Self::Encode(e) => write!(f, "{e}"),
            Self::Matroska(e) => write!(f, "{e}"),
            Self::Storage(e) => write!(f, "{e}"),
            Self::Io(e) => write!(f, "FFV1 I/O: {e}"),
        }
    }
}

impl std::error::Error for Error {}

impl Error {
    /// The failure class used by native command adapters.
    pub fn kind(&self) -> coreav_decode::ErrorKind {
        use coreav_decode::ErrorKind;
        match self {
            Self::Unsupported(_) => ErrorKind::Unsupported,
            Self::InvalidFrame(_) => ErrorKind::InvalidData,
            Self::Limit => ErrorKind::Limit,
            Self::Timeout => ErrorKind::Timeout,
            Self::Encode(coreav_ffv1::Error::Unsupported(_)) => ErrorKind::Unsupported,
            Self::Encode(coreav_ffv1::Error::Limit(_) | coreav_ffv1::Error::Allocation) => {
                ErrorKind::Limit
            }
            Self::Encode(coreav_ffv1::Error::Timeout) => ErrorKind::Timeout,
            Self::Encode(coreav_ffv1::Error::InvalidFrame) => ErrorKind::InvalidData,
            Self::Decode(e) => e.kind,
            Self::Storage(_) | Self::Io(_) | Self::Matroska(coreav_mkv::Error::Io(_)) => {
                ErrorKind::Io
            }
            Self::Source(_) | Self::Matroska(_) => ErrorKind::InvalidData,
        }
    }
}

fn encode_error(error: coreav_ffv1::Error) -> Error {
    match error {
        coreav_ffv1::Error::Unsupported(why) => Error::Unsupported(why),
        error => Error::Encode(error),
    }
}

/// Complete frame and container counts after successful output.
#[derive(Clone, Copy, Debug)]
pub struct Summary {
    /// Number of encoded and presented frames.
    pub frames: u64,
    /// Complete Matroska file size.
    pub bytes_written: u64,
    /// Texts written with the character U+FFFD in place of bytes of the source
    /// that are not UTF-8.
    pub replaced_texts: usize,
}

fn checked<T>(value: Option<T>) -> Result<T, Error> {
    value.ok_or(Error::Limit)
}

/// Ends a step, or the work.
fn step(time: &TimeLimit) -> Result<(), Error> {
    if time.step() {
        Ok(())
    } else {
        Err(Error::Timeout)
    }
}

fn io(error: std::io::Error) -> Error {
    Error::Io(error.kind())
}

fn ns(value: Rational) -> Result<i64, Error> {
    let n = checked(value.num.checked_mul(1_000_000_000))?;
    let d = i128::from(value.den);
    if d == 0 {
        return Err(Error::Limit);
    }
    let q = n.div_euclid(d);
    let up = checked(n.rem_euclid(d).checked_mul(2))? >= d;
    i64::try_from(checked(q.checked_add(i128::from(up)))?).map_err(|_| Error::Limit)
}

fn tick(ns: i64) -> Result<i64, Error> {
    let n = i128::from(ns) + 500_000;
    i64::try_from(n.div_euclid(1_000_000)).map_err(|_| Error::Limit)
}

#[derive(Clone, Copy)]
struct Expected {
    pts: i64,
    time_ns: i64,
    duration_ns: Option<u64>,
}

fn reserve<T>(count: usize) -> Result<Vec<T>, Error> {
    let mut values = Vec::new();
    values.try_reserve_exact(count).map_err(|_| Error::Limit)?;
    Ok(values)
}

fn expected(
    packets: &[StreamPacket],
    time_base: Rational,
    budget: u64,
) -> Result<Vec<Expected>, Error> {
    let count = packets.iter().filter(|p| p.presented).count();
    if count == 0 {
        return Err(Error::Unsupported("no presented video frames"));
    }
    let retained = std::mem::size_of::<Expected>() + std::mem::size_of::<OutputPacket>() + 8;
    if checked((count as u64).checked_mul(retained as u64 + PACKET_CHARGE))? > budget {
        return Err(Error::Limit);
    }
    let mut values: Vec<Expected> = reserve(count)?;
    for packet in packets.iter().filter(|p| p.presented) {
        let time_ns = ns(packet.time.ok_or(Error::Unsupported(
            "source presentation timestamps are unknown",
        ))?)?;
        let duration_ns = packet
            .duration
            .filter(|d| *d != 0)
            .map(|d| {
                let duration = checked(Rational::new(
                    checked(time_base.num.checked_mul(i128::from(d)))?,
                    time_base.den,
                ))?;
                u64::try_from(ns(duration)?).map_err(|_| Error::Limit)
            })
            .transpose()?;
        if duration_ns == Some(0) {
            return Err(Error::Unsupported("source frame duration rounds to zero"));
        }
        values.push(Expected {
            pts: packet.pts,
            time_ns,
            duration_ns,
        });
    }
    values.sort_unstable_by_key(|p| p.pts);
    for pair in values.windows(2) {
        let a = pair.first().ok_or(Error::Limit)?;
        let b = pair.get(1).ok_or(Error::Limit)?;
        if a.pts >= b.pts || tick(a.time_ns)? >= tick(b.time_ns)? {
            return Err(Error::Unsupported(
                "duplicate, decreasing or unrepresentable presentation timestamps",
            ));
        }
    }
    for index in 0..values.len().saturating_sub(1) {
        let next = values.get(index + 1).ok_or(Error::Limit)?.time_ns;
        let value = values.get_mut(index).ok_or(Error::Limit)?;
        if value.duration_ns.is_none() {
            value.duration_ns = Some(
                u64::try_from(checked(next.checked_sub(value.time_ns))?)
                    .map_err(|_| Error::Limit)?,
            );
        }
    }
    Ok(values)
}

/// Counts the times of `pictures` from `start`, unless one is before it.
fn count_from(pictures: &mut [Expected], time_base: Rational, start: Rational) {
    let time = |picture: &Expected| {
        let ticks = time_base.num.checked_mul(i128::from(picture.pts))?;
        let before = Rational::new(start.num.checked_neg()?, start.den)?;
        let time = Rational::new(ticks, time_base.den)?.checked_add(before)?;
        ns(time).ok().filter(|time| *time >= 0)
    };
    if pictures.iter().all(|picture| time(picture).is_some()) {
        for picture in pictures {
            picture.time_ns = time(picture).unwrap_or(picture.time_ns);
        }
    }
}

/// States the frame duration of `rate`, a fraction, if the pictures keep to it
/// in a clock of `time_base`.
fn state_rate(
    track: &mut Track,
    packets: &mut [OutputPacket],
    time_base: Rational,
    (frames, seconds): (u64, u64),
) {
    let (Ok(frames), Ok(seconds)) = (u32::try_from(frames), u32::try_from(seconds)) else {
        return;
    };
    let timed = packets.iter_mut().map(|packet| {
        let time = packet.pts_ns;
        (packet, time)
    });
    let rate = Some((frames, seconds));
    coreav_isobmff_write::mkv_output::state_frame_duration(track, time_base, rate, false, timed);
}

/// Moves `pictures` to the nearest frames of the rate `num / den`, and says
/// whether each has its own; they stay as they are otherwise.
fn place(pictures: &mut [Expected], (num, den): (u64, u64)) -> bool {
    let frames = |ns: i64| {
        let ticks = i128::from(ns).checked_mul(i128::from(num))?;
        Some(Rational::new(ticks, den.checked_mul(1_000_000_000)?)?.round())
    };
    let start = |frames: i128| {
        let ticks = frames.checked_mul(i128::from(den))?;
        ns(Rational::new(ticks, num)?).ok()
    };
    let moved = |picture: &Expected| {
        let first = frames(picture.time_ns)?;
        let duration = match picture.duration_ns {
            Some(length) => {
                let frames = frames(i64::try_from(length).ok()?)?.max(1);
                Some(u64::try_from(start(frames)?).ok()?)
            }
            None => None,
        };
        let picture = Expected {
            time_ns: start(first)?,
            duration_ns: duration,
            ..*picture
        };
        Some((first, picture))
    };
    let mut last = None;
    for picture in pictures.iter() {
        match moved(picture) {
            Some((frame, _)) if last.is_none_or(|last| last < frame) => last = Some(frame),
            _ => return false,
        }
    }
    for picture in pictures {
        *picture = moved(picture).map_or(*picture, |(_, picture)| picture);
    }
    true
}

fn colour(stream: ColorInfo, frame: ColorInfo) -> Result<ColorInfo, &'static str> {
    if [
        (stream.primaries, frame.primaries),
        (stream.transfer, frame.transfer),
        (stream.matrix, frame.matrix),
    ]
    .iter()
    .any(|(a, b)| a.zip(*b).is_some_and(|(a, b)| a != b))
        || stream
            .full_range
            .zip(frame.full_range)
            .is_some_and(|(a, b)| a != b)
        || stream
            .chroma_location
            .zip(frame.chroma_location)
            .is_some_and(|(a, b)| a != b)
    {
        return Err("conflicting stream and frame colour");
    }
    let colour = stream.or(frame);
    if colour
        .chroma_location
        .is_some_and(|location| location != coreav_frame::ChromaLocation::Left)
    {
        return Err("unsupported chroma sample location");
    }
    Ok(colour)
}

fn display(width: u32, height: u32, aspect: Option<(u32, u32)>) -> Result<Display, Error> {
    let Some((n, d)) = aspect else {
        return Ok(Display::Encoded);
    };
    if n == 0 || d == 0 {
        return Err(Error::Unsupported("zero sample aspect ratio"));
    }
    if n == d {
        return Ok(Display::Encoded);
    }
    let (mut a, mut b) = (n, d);
    while b != 0 {
        (a, b) = (b, a % b);
    }
    Ok(Display::Pixels(
        u64::from(width) * u64::from(n / a),
        u64::from(height) * u64::from(d / a),
    ))
}

/// What the first frame states, what the decoder names for it, and what every
/// frame gets.
#[derive(Clone, Copy)]
struct First {
    own: ColorInfo,
    named: ColorInfo,
    label: ColorInfo,
}

/// Gives all frames the colours of the first one.
struct Alike {
    colors: Colors,
    /// The decoder names the container's colours for every frame, whatever the
    /// frames state, as those of AV1 do.
    by_container: bool,
    /// What the track states where the frames state nothing.
    container: ColorInfo,
    /// Some frame stated a matrix.
    named: bool,
    first: Option<First>,
    /// What the frames were converted to, where the first one doesn't state it.
    converted: Option<ColorInfo>,
}

impl Alike {
    /// A later frame keeps the colours that the decoder names where its matrix
    /// has no conversion to those of the first one, which ends the output unless
    /// they are the same.
    fn take(&mut self, mut frame: Frame) -> Result<Frame, Error> {
        let (format, coded) = (frame.format(), frame.color);
        let [own, target] = self.colors.follow(&mut frame);
        self.named |= own.matrix.is_some();
        let stated = std::mem::replace(&mut frame.color, coded);
        let (colors, by_container) = (&self.colors, self.by_container);
        let container = &mut self.container;
        let first = *self.first.get_or_insert_with(|| {
            let label = colors.stated(coded);
            // A cut can keep the configuration of a part that is gone.
            if !by_container && colour(*container, coded).is_ok() {
                *container = colors.stated(*container);
            }
            // The planes of RGB are stored as they are, which no label names.
            let kept = label.matrix == Some(0) || alike(format, &label, &coded);
            First {
                own,
                named: coded,
                label: if by_container && kept { coded } else { label },
            }
        });
        let differs = own.matrix != first.own.matrix || full(&stated) != full(&target);
        let hidden = by_container && coded == first.named;
        if differs && !hidden && !convertible(format, &own, &target) {
            return Ok(frame);
        }
        frame.color = ColorInfo {
            chroma_location: coded.chroma_location,
            ..first.label
        };
        if let Pixels::Cpu(picture) = &frame.pixels
            && Picture::recolors(format, &own, &target)
        {
            let picture = picture.recolored(&own, &target);
            let refused = |_| Error::InvalidFrame("colours that can't be converted");
            if !alike(format, &first.label, &target) {
                self.converted = Some(target);
            }
            frame.pixels = Pixels::Cpu(picture.map_err(refused)?);
        }
        Ok(frame)
    }
}

/// Encodes a decoded frame in the colours of the first one.
fn pass(alike: &mut Alike, run: &mut Run<'_>, frame: Frame) -> Result<(), Error> {
    let frame = alike.take(frame)?;
    run.stream_colour = alike.container;
    run.take(frame)
}

fn full(color: &ColorInfo) -> bool {
    color.full_range == Some(true)
}

/// Whether the matrices of both have a conversion, needed or not.
fn convertible(format: PixelFormat, from: &ColorInfo, to: &ColorInfo) -> bool {
    let other_range = ColorInfo {
        full_range: Some(!full(from)),
        ..*to
    };
    Picture::recolors(format, from, &other_range)
}

/// Whether the same samples make the same picture under both.
fn alike(format: PixelFormat, a: &ColorInfo, b: &ColorInfo) -> bool {
    let matrix = a.matrix == b.matrix || convertible(format, a, b);
    matrix && full(a) == full(b) && !Picture::recolors(format, a, b)
}

struct Run<'a> {
    options: &'a Options,
    expected: &'a [Expected],
    packets: Vec<OutputPacket>,
    offsets: Vec<u64>,
    encoder: Option<coreav_ffv1::Encoder>,
    track: Option<Track>,
    shape: Option<(u32, u32, PixelFormat, ColorInfo)>,
    aspect: Option<(u32, u32)>,
    stream_colour: ColorInfo,
    spool: std::fs::File,
    bytes: u64,
    time: TimeLimit,
}

impl Run<'_> {
    fn refused(&self, why: &'static str) -> Error {
        if self.encoder.is_some() {
            Error::InvalidFrame(why)
        } else {
            Error::Unsupported(why)
        }
    }

    fn decode_error(&self, mut error: coreav_decode::Error) -> Error {
        if self.encoder.is_some()
            && matches!(
                error.kind,
                coreav_decode::ErrorKind::Unsupported | coreav_decode::ErrorKind::CodecNotAllowed
            )
        {
            error.kind = coreav_decode::ErrorKind::InvalidData;
        }
        Error::Decode(error)
    }

    fn take(&mut self, frame: Frame) -> Result<(), Error> {
        step(&self.time)?;
        let pts = frame
            .pts
            .ok_or_else(|| self.refused("decoded frame has no timestamp"))?;
        let Some(wanted) = self.expected.get(self.packets.len()) else {
            return Err(self.refused("decoder returned extra presented frames"));
        };
        if pts != wanted.pts {
            return Err(self.refused("decoder did not preserve complete presentation order"));
        }
        if self
            .options
            .pixel_format
            .is_some_and(|f| f != frame.format())
        {
            return Err(self.refused("requested pixel format requires conversion"));
        }
        let colour = colour(self.stream_colour, frame.color).map_err(|why| self.refused(why))?;
        if colour.matrix == Some(0) {
            return Err(self.refused("RGB colour representation is not supported"));
        }
        let shape = (frame.width(), frame.height(), frame.format(), frame.color);
        if self.shape.is_some_and(|s| s != shape) {
            return Err(self.refused("video geometry, format or colour changes"));
        }
        let Pixels::Cpu(picture) = frame.pixels else {
            return Err(self.refused("FFV1 requires CPU-owned planar pixels"));
        };
        if self.encoder.is_none() {
            let encoder = coreav_ffv1::Encoder::new(
                coreav_ffv1::Settings {
                    width: shape.0,
                    height: shape.1,
                    format: shape.2,
                    sample_aspect: self.aspect,
                },
                self.options.encoder,
            )
            .map_err(encode_error)?;
            if encoder.configuration().len() as u64
                > self.options.source.matroska_limits.max_element_bytes
                || encoder.configuration().len() as u64 + 259
                    > self.options.source.matroska_limits.max_retained_bytes
            {
                return Err(Error::Limit);
            }
            let mut private = reserve(encoder.configuration().len())?;
            private.extend_from_slice(encoder.configuration());
            self.track = Some(Track {
                codec: CodecId::Ffv1,
                private,
                media: Media::Video {
                    width: shape.0,
                    height: shape.1,
                    display: if self.options.shape == PixelShape::Stream(None) {
                        Display::Unknown
                    } else {
                        display(shape.0, shape.1, self.aspect)?
                    },
                    pose: coreav_mkv::write::Pose::default(),
                    colour: Color {
                        primaries: colour.primaries.map(u16::from),
                        transfer: colour.transfer.map(u16::from),
                        matrix: colour.matrix.map(u16::from),
                        full_range: colour.full_range,
                    },
                    interlaced: 2,
                    field_order: 0,
                },
                default_duration_ns: None,
                codec_delay_ns: 0,
                seek_pre_roll_ns: 0,
                language: "und".to_owned(),
                name: None,
                flags: Flags::default(),
            });
            self.encoder = Some(encoder);
            self.shape = Some(shape);
        }
        let data = self
            .encoder
            .as_mut()
            .ok_or(Error::Limit)?
            .encode_while(&picture, || !self.time.reached())
            .map_err(encode_error)?;
        let end = checked(self.bytes.checked_add(data.len() as u64))?;
        if end > self.options.max_spool_bytes
            || data.len() as u64 > self.options.source.matroska_limits.max_packet_bytes
        {
            return Err(Error::Limit);
        }
        self.spool.write_all(&data).map_err(io)?;
        self.offsets.push(self.bytes);
        self.bytes = end;
        self.packets.push(OutputPacket {
            track: 0,
            pts_ns: wanted.time_ns,
            duration_ns: wanted.duration_ns,
            size: data.len() as u64,
            keyframe: true,
            invisible: false,
            discard_padding_ns: None,
        });
        step(&self.time)
    }
}

/// Decodes exactly the selected progressive presentation and writes one FFV1 track.
/// The caller establishes scan structure from source headers before setting
/// [`Options::progressive`]. Only CPU-owned frames are admitted.
pub fn transcode<S: Source, W: Write>(
    mut source: S,
    options: &Options,
    backends: &[&dyn Backend],
    output: &Path,
    mut out: W,
) -> Result<Summary, Error> {
    if !options.progressive {
        return Err(Error::Unsupported(
            "source scan structure is not known progressive",
        ));
    }
    let time = match &options.time {
        Some(time) => time.clone(),
        None => checked(Instant::now().checked_add(options.source.decode_limits.timeout))?.into(),
    };
    let video =
        coreav_thumbnail::video_stream(&mut source, &options.source).map_err(Error::Source)?;
    step(&time)?;
    if !matches!(
        video.stream.codec,
        coreav_decode::Codec::H264
            | coreav_decode::Codec::Av1
            | coreav_decode::Codec::Vp8
            | coreav_decode::Codec::Vp9
    ) {
        return Err(Error::Unsupported(
            "source codec has no verified progressive decoder for FFV1",
        ));
    }
    if !video.warnings.is_empty() || video.orientation != Some(Orientation::UPRIGHT) {
        return Err(Error::Unsupported(
            "ambiguous timing or rotated source video",
        ));
    }
    if video.packets.iter().any(|p| !p.presented) {
        return Err(Error::Unsupported("source presentation omits video frames"));
    }
    let source_bytes = checked(
        video
            .packets
            .capacity()
            .checked_mul(std::mem::size_of::<StreamPacket>()),
    )?;
    let index_budget = checked(
        options
            .source
            .matroska_limits
            .max_index_bytes
            .checked_sub(source_bytes as u64),
    )?;
    let mut expected = expected(&video.packets, video.time_base, index_budget)?;
    if let Some(start) = options.start {
        count_from(&mut expected, video.time_base, start);
    }
    let placed = options.rate.is_some_and(|rate| place(&mut expected, rate));
    if options.whole_frames && !placed {
        return Err(Error::Unsupported(
            "source pictures that are not on the frames of its rate",
        ));
    }
    if let Some(window) = video.presentation {
        let first = expected.first().ok_or(Error::Limit)?;
        let last = expected.last().ok_or(Error::Limit)?;
        let packet = video
            .packets
            .iter()
            .find(|p| p.pts == last.pts)
            .ok_or(Error::Limit)?;
        let complete_end = packet
            .duration
            .and_then(|d| i64::try_from(d).ok())
            .and_then(|d| last.pts.checked_add(d));
        if window.start != first.pts || window.end.is_some_and(|end| Some(end) != complete_end) {
            return Err(Error::Unsupported(
                "source presentation trims a partial frame",
            ));
        }
    }
    let aspect = match options.shape {
        PixelShape::Stream(shape) => shape,
        PixelShape::File => video
            .pixel_aspect
            .map(|(n, d)| {
                Ok((
                    u32::try_from(n).map_err(|_| Error::Limit)?,
                    u32::try_from(d).map_err(|_| Error::Limit)?,
                ))
            })
            .transpose()?,
    };
    let count = expected.len();
    let mut packets: Vec<OutputPacket> = reserve(count)?;
    let offsets: Vec<u64> = reserve(count)?;
    let retained = checked(
        checked(
            expected
                .capacity()
                .checked_mul(std::mem::size_of::<Expected>()),
        )?
        .checked_add(checked(
            packets
                .capacity()
                .checked_mul(std::mem::size_of::<OutputPacket>()),
        )?),
    )?;
    let retained = checked(retained.checked_add(checked(
        offsets.capacity().checked_mul(std::mem::size_of::<u64>()),
    )?))?;
    let retained = checked(retained.checked_add(source_bytes))?;
    let mut writer_limits = options.source.matroska_limits;
    writer_limits.max_index_bytes =
        checked(writer_limits.max_index_bytes.checked_sub(retained as u64))?;
    if checked((count as u64).checked_mul(PACKET_CHARGE))? > writer_limits.max_index_bytes
        || count as u64 > writer_limits.max_block_work
    {
        return Err(Error::Limit);
    }
    let spool = crate::pipeline::Spool::create(output, "ffv1").map_err(Error::Storage)?;
    let mut decode_limits = options.source.decode_limits.clone();
    decode_limits.timeout = time.left();
    let mut policy = options.source.policy.clone();
    policy.order.retain(|backend| {
        matches!(
            backend,
            coreav_decode::BackendKind::Native
                | coreav_decode::BackendKind::Dav1d
                | coreav_decode::BackendKind::Libvpx
        )
    });
    let opened = coreav_decode::open(&video.stream, &policy, &decode_limits, backends)
        .map_err(Error::Decode)?;
    let decoder = followed(opened.decoder, &time);
    let (initial, given) = opening(&video, &mut source, 0);
    let info = decoder.info();
    let by_container = video.stream.codec == coreav_decode::Codec::Av1;
    let mut alike = Alike {
        colors: Colors::new(&video, &mut source, info, false, (0, given), initial),
        by_container,
        container: match by_container {
            true => ColorInfo::default(),
            false => video.stream.color,
        },
        named: false,
        first: None,
        converted: None,
    };
    let mut decoder = video
        .cut(&mut source, decoder, None, |read| time.go_on(read))
        .map_err(|_| Error::Timeout)?;
    let mut run = Run {
        options,
        expected: &expected,
        packets: std::mem::take(&mut packets),
        offsets,
        encoder: None,
        track: None,
        shape: None,
        aspect,
        stream_colour: alike.container,
        spool: spool.handle().map_err(Error::Storage)?,
        bytes: 0,
        time: time.clone(),
    };
    let mut unread = None;
    for (index, packet) in video.packets.iter().enumerate() {
        if time.reached() {
            return Err(Error::Timeout);
        }
        let data = match video.read_packet(&mut source, index, decode_limits.max_packet_bytes) {
            Ok(data) => data,
            Err(error) => {
                unread = Some(error);
                break;
            }
        };
        decoder
            .send_packet(&Packet {
                data: &data,
                pts: Some(packet.pts),
                dts: packet.dts,
                keyframe: packet.keyframe,
                discard: false,
            })
            .map_err(|error| run.decode_error(error))?;
        alike.colors.note(&video, &mut source, index);
        while let Some(frame) = decoder
            .receive_frame()
            .map_err(|error| run.decode_error(error))?
        {
            pass(&mut alike, &mut run, frame)?;
        }
    }
    while let Some(frame) = decoder
        .settled_frame()
        .map_err(|error| run.decode_error(error))?
    {
        pass(&mut alike, &mut run, frame)?;
    }
    if let Some(error) = unread {
        return Err(Error::Source(error));
    }
    decoder
        .send_eof()
        .map_err(|error| run.decode_error(error))?;
    while let Some(frame) = decoder
        .receive_frame()
        .map_err(|error| run.decode_error(error))?
    {
        pass(&mut alike, &mut run, frame)?;
    }
    drop(decoder);
    if run.packets.len() != count {
        return Err(run.refused("decoder omitted presented frames"));
    }
    run.spool.flush().map_err(io)?;
    let mut track = run
        .track
        .take()
        .ok_or(Error::Unsupported("decoder returned no frames"))?;
    if let (Some(to), Media::Video { colour, .. }) = (alike.converted, &mut track.media) {
        colour.matrix = to.matrix.map(u16::from);
        colour.full_range = to.full_range;
    } else if let Media::Video { colour, .. } = &mut track.media
        && video.stream.codec == coreav_decode::Codec::Vp9
        && !alike.named
        && video.stream.color.matrix != Some(0)
    {
        // VP9 leaves a matrix that it doesn't state to the container (clause 7.2.2).
        let ColorInfo {
            primaries,
            transfer,
            matrix,
            ..
        } = video.stream.color;
        colour.primaries = colour.primaries.or(primaries.map(u16::from));
        colour.transfer = colour.transfer.or(transfer.map(u16::from));
        colour.matrix = colour.matrix.or(matrix.map(u16::from));
    }
    if let Some(rate) = options.frame_rate {
        state_rate(&mut track, &mut run.packets, video.time_base, rate);
    }
    let last = run.packets.iter().max_by_key(|packet| packet.pts_ns);
    let shown_until = last.and_then(|packet| {
        let start = u64::try_from(packet.pts_ns).ok()?;
        start.checked_add(packet.duration_ns?)?.checked_add(500_000)
    });
    let [file_tags, stream_tags] = &options.tags;
    let (title, name, tags) = crate::matroska::tags_of_one(
        file_tags,
        stream_tags,
        "CoreAV ffv1".to_owned(),
        shown_until.map(|ns| ns / 1_000_000),
    );
    let flags = Flags {
        default: options.default,
        ..track.flags
    };
    let tracks = [Track {
        name,
        flags,
        ..track
    }];
    let metadata = Metadata {
        title,
        tags,
        ..Metadata::default()
    };
    let plan = coreav_mkv::write::plan_with_metadata(
        &tracks,
        &run.packets,
        WriteOptions::default(),
        &metadata,
        &writer_limits,
    )
    .map_err(Error::Matroska)?;
    let bytes_written = time.while_writing(
        &mut out,
        |out| {
            plan.write(out, |index, destination| {
                let invalid = || coreav_mkv::Error::Overflow { offset: 0 };
                let offset = run.offsets.get(index).ok_or_else(invalid)?;
                let packet = run.packets.get(index).ok_or_else(invalid)?;
                run.spool
                    .seek(SeekFrom::Start(*offset))
                    .map_err(|e| coreav_mkv::Error::Io(e.kind()))?;
                let mut remaining = packet.size;
                let mut buffer = [0u8; 65_536];
                while remaining != 0 {
                    let length = usize::try_from(remaining.min(buffer.len() as u64))
                        .map_err(|_| invalid())?;
                    let bytes = buffer.get_mut(..length).ok_or_else(invalid)?;
                    run.spool
                        .read_exact(bytes)
                        .map_err(|e| coreav_mkv::Error::Io(e.kind()))?;
                    destination
                        .write_all(bytes)
                        .map_err(|e| coreav_mkv::Error::Io(e.kind()))?;
                    remaining -= length as u64;
                }
                Ok(())
            })
            .map_err(Error::Matroska)
        },
        |_| Error::Timeout,
    )?;
    out.flush().map_err(io)?;
    Ok(Summary {
        frames: count as u64,
        bytes_written,
        replaced_texts: metadata.replaced_texts(&tracks, &options.replaced_texts),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn packet(pts: i64, duration: Option<u64>) -> StreamPacket {
        StreamPacket {
            offset: 0,
            size: 0,
            pts,
            time: Rational::new(i128::from(pts), 1000),
            dts: Some(pts),
            duration,
            keyframe: true,
            presented: true,
        }
    }

    #[test]
    fn timeline_keeps_nonuniform_times_and_does_not_invent_a_final_duration() {
        let packets = [packet(120, None), packet(0, None), packet(40, Some(80))];
        let per = std::mem::size_of::<Expected>() + std::mem::size_of::<OutputPacket>() + 8;
        let budget = (per as u64 + PACKET_CHARGE) * packets.len() as u64;
        let values = expected(&packets, Rational::new(1, 1000).unwrap(), budget).unwrap();
        assert_eq!(
            values.iter().map(|v| v.pts).collect::<Vec<_>>(),
            [0, 40, 120]
        );
        assert_eq!(
            values.iter().map(|v| v.duration_ns).collect::<Vec<_>>(),
            [Some(40_000_000), Some(80_000_000), None]
        );
        assert!(matches!(
            expected(&packets, Rational::new(1, 1000).unwrap(), budget - 1),
            Err(Error::Limit)
        ));
        let duplicates = [packet(0, None), packet(0, None)];
        assert!(expected(&duplicates, Rational::new(1, 1000).unwrap(), budget).is_err());
        let mut collapsed = [packet(0, None), packet(1, None)];
        collapsed[1].time = Rational::new(1, 10_000);
        assert!(expected(&collapsed, Rational::new(1, 1000).unwrap(), budget).is_err());
    }

    /// The end isn't fixed when a picture starts: the clock may leave out time
    /// in which this process was stopped.
    #[test]
    fn a_picture_that_takes_longer_than_the_limit_follows_the_clock() {
        use std::time::Duration;

        let options = Options {
            progressive: true,
            ..Options::default()
        };
        let times = [Expected {
            pts: 0,
            time_ns: 0,
            duration_ns: None,
        }];
        let path = std::env::temp_dir().join(format!("coreav-ffv1-clock-{}", std::process::id()));
        let spool = crate::pipeline::Spool::create(&path, "test").unwrap();
        let mut seed = 1_u32;
        let planes = [(4096, 2160), (2048, 1080), (2048, 1080)].map(|(stride, rows)| {
            let noise = (0..stride * rows).map(|_| {
                seed = seed.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
                (seed >> 24) as u8
            });
            coreav_frame::Plane::new(noise.collect(), stride)
        });
        let format = PixelFormat::YUV420P;
        let picture = coreav_frame::Picture::new(4096, 2160, format, planes.into()).unwrap();
        let encode = |patience: Duration, moves: bool| {
            let limit = TimeLimit::progress(patience).unwrap();
            let mut run = Run {
                options: &options,
                expected: &times,
                packets: reserve(1).unwrap(),
                offsets: reserve(1).unwrap(),
                encoder: None,
                track: None,
                shape: None,
                aspect: Some((1, 1)),
                stream_colour: ColorInfo::default(),
                spool: spool.handle().unwrap(),
                bytes: 0,
                time: limit.clone(),
            };
            let frame = Frame {
                pts: Some(0),
                color: ColorInfo::default(),
                pixels: picture.clone().into(),
            };
            let (done, ended) = std::sync::mpsc::channel::<()>();
            let mover = std::thread::spawn(move || {
                while moves && ended.recv_timeout(patience / 20).is_err() {
                    limit.moved();
                }
            });
            let started = Instant::now();
            let taken = run.take(frame);
            let time = started.elapsed();
            let _ = done.send(());
            mover.join().unwrap();
            (taken, time)
        };
        let (taken, whole) = encode(Duration::from_secs(600), false);
        taken.unwrap();
        println!("one picture takes {whole:?}");
        encode(whole / 3, true).0.unwrap();
        assert!(encode(whole / 3, false).0.is_err());
    }

    #[test]
    fn pictures_move_to_the_frames_of_a_rate_only_if_each_has_its_own() {
        let picture = |ms: i64, duration: Option<u64>| Expected {
            pts: ms,
            time_ns: ms * 1_000_000,
            duration_ns: duration.map(|ms| ms * 1_000_000),
        };
        let read = |pictures: &[Expected]| {
            let ms = pictures.iter().map(|p| {
                let duration = p.duration_ns.map(|ns| ns / 1_000_000);
                (p.time_ns / 1_000_000, duration)
            });
            ms.collect::<Vec<_>>()
        };
        let milliseconds = Rational::new(1, 1000).unwrap();
        let source = [
            picture(521, Some(33)),
            picture(565, Some(5)),
            picture(610, None),
        ];
        let mut moved = source;
        count_from(&mut moved, milliseconds, Rational::new(21, 1000).unwrap());
        assert_eq!(read(&moved), [(500, Some(33)), (544, Some(5)), (589, None)]);
        assert!(place(&mut moved, (25, 1)));
        assert_eq!(
            read(&moved),
            [(520, Some(40)), (560, Some(40)), (600, None)]
        );
        let mut early = source;
        count_from(&mut early, milliseconds, Rational::from_int(1));
        assert_eq!(read(&early), read(&source));
        let mut shared = [picture(0, None), picture(15, None)];
        assert!(!place(&mut shared, (25, 1)));
        assert_eq!(read(&shared), [(0, None), (15, None)]);
    }

    #[test]
    fn packet_admission_refuses_missing_frames_shape_changes_and_spool_overflow() {
        let options = Options {
            progressive: true,
            ..Options::default()
        };
        let times = [
            Expected {
                pts: 0,
                time_ns: 0,
                duration_ns: Some(40_000_000),
            },
            Expected {
                pts: 40,
                time_ns: 40_000_000,
                duration_ns: None,
            },
        ];
        let path = std::env::temp_dir().join(format!("coreav-ffv1-adapter-{}", std::process::id()));
        let spool = crate::pipeline::Spool::create(&path, "test").unwrap();
        let mut run = Run {
            options: &options,
            expected: &times,
            packets: reserve(2).unwrap(),
            offsets: reserve(2).unwrap(),
            encoder: None,
            track: None,
            shape: None,
            aspect: Some((1, 1)),
            stream_colour: ColorInfo::default(),
            spool: spool.handle().unwrap(),
            bytes: 0,
            time: (Instant::now() + std::time::Duration::from_secs(5)).into(),
        };
        let frame = |pts, width| Frame {
            pts: Some(pts),
            color: ColorInfo::default(),
            pixels: coreav_frame::Picture::zeroed(width, 4, PixelFormat::YUV420P)
                .unwrap()
                .into(),
        };
        for location in [
            coreav_frame::ChromaLocation::Center,
            coreav_frame::ChromaLocation::TopLeft,
            coreav_frame::ChromaLocation::Top,
            coreav_frame::ChromaLocation::BottomLeft,
            coreav_frame::ChromaLocation::Bottom,
        ] {
            let mut unsupported = frame(0, 4);
            unsupported.color.chroma_location = Some(location);
            assert!(colour(unsupported.color, ColorInfo::default()).is_err());
            assert_eq!(
                run.take(unsupported).unwrap_err().kind(),
                coreav_decode::ErrorKind::Unsupported
            );
            assert!(run.encoder.is_none());
            assert!(run.packets.is_empty());
            assert_eq!(run.bytes, 0);
        }
        assert!(run.take(frame(40, 4)).is_err());
        assert_eq!(run.bytes, 0);
        run.take(frame(0, 4)).unwrap();
        assert!(run.take(frame(0, 4)).is_err());
        assert!(run.take(frame(40, 8)).is_err());
        run.take(frame(40, 4)).unwrap();
        assert!(run.take(frame(80, 4)).is_err());
        assert_eq!(run.packets.len(), 2);
        drop(run);
        let options = Options {
            max_spool_bytes: 1,
            ..options
        };
        let mut run = Run {
            options: &options,
            expected: &times,
            packets: reserve(2).unwrap(),
            offsets: reserve(2).unwrap(),
            encoder: None,
            track: None,
            shape: None,
            aspect: Some((1, 1)),
            stream_colour: ColorInfo::default(),
            spool: spool.handle().unwrap(),
            bytes: 0,
            time: (Instant::now() + std::time::Duration::from_secs(5)).into(),
        };
        assert!(matches!(run.take(frame(0, 4)), Err(Error::Limit)));
        assert_eq!(run.packets.len(), 0);
        assert_eq!(run.bytes, 0);
    }

    #[test]
    fn the_track_states_only_a_rate_that_the_pictures_keep_to() {
        let time_base = Rational::new(1, 1000).unwrap();
        let stated = |rate, times: [i64; 4]| {
            let packet = |pts: i64| OutputPacket {
                track: 0,
                pts_ns: pts * 1_000_000,
                duration_ns: Some(42_000_000),
                size: 1,
                keyframe: true,
                invisible: false,
                discard_padding_ns: None,
            };
            let mut packets = times.map(packet);
            let mut track = Track {
                codec: CodecId::Ffv1,
                private: Vec::new(),
                media: Media::Video {
                    width: 4,
                    height: 4,
                    display: Display::Unknown,
                    pose: coreav_mkv::write::Pose::default(),
                    colour: Color::default(),
                    interlaced: 2,
                    field_order: 0,
                },
                default_duration_ns: None,
                codec_delay_ns: 0,
                seek_pre_roll_ns: 0,
                language: "und".to_owned(),
                name: None,
                flags: Flags::default(),
            };
            state_rate(&mut track, &mut packets, time_base, rate);
            (
                track.default_duration_ns,
                packets.map(|packet| packet.duration_ns.unwrap()),
            )
        };
        let even = [0, 42, 83, 125];
        // The last picture keeps its own duration, where the file ends.
        assert_eq!(
            stated((24_000, 1001), even),
            (
                Some(41_708_333),
                [41_708_333, 41_708_333, 41_708_333, 42_000_000]
            )
        );
        for (rate, times) in [
            ((25, 1), even),
            ((0, 1), even),
            ((u64::MAX, 1), even),
            ((24, 1), [0, 500, 1000, 1500]),
        ] {
            assert_eq!(stated(rate, times), (None, [42_000_000; 4]));
        }
    }

    #[test]
    fn colours_are_alike_where_the_same_samples_make_the_same_picture() {
        let color = |(matrix, full): (Option<u8>, bool)| ColorInfo {
            matrix,
            full_range: Some(full),
            ..ColorInfo::default()
        };
        for (a, b, expected) in [
            ((Some(1), false), (Some(1), false), true),
            ((Some(5), false), (Some(6), false), true),
            ((None, true), (Some(6), true), true),
            ((Some(1), false), (Some(6), false), false),
            ((Some(1), false), (Some(1), true), false),
            ((Some(8), true), (Some(8), true), true),
            ((Some(8), false), (Some(8), true), false),
            ((Some(8), false), (Some(1), false), false),
        ] {
            let format = PixelFormat::YUV420P;
            assert_eq!(alike(format, &color(a), &color(b)), expected, "{a:?} {b:?}");
        }
    }

    #[test]
    fn late_frame_changes_are_terminal_without_publishing_another_packet() {
        let options = Options {
            progressive: true,
            pixel_format: Some(PixelFormat::YUV420P),
            ..Options::default()
        };
        let times = [
            Expected {
                pts: 0,
                time_ns: 0,
                duration_ns: Some(40_000_000),
            },
            Expected {
                pts: 40,
                time_ns: 40_000_000,
                duration_ns: None,
            },
        ];
        let original = ColorInfo {
            primaries: Some(1),
            ..ColorInfo::default()
        };
        let changed = ColorInfo {
            primaries: Some(9),
            ..original
        };
        let yuv444 = PixelFormat::Yuv {
            chroma: coreav_frame::Chroma::Cs444,
            depth: 8,
        };
        for (index, (width, format, color)) in [
            (8, PixelFormat::YUV420P, original),
            (4, yuv444, original),
            (4, PixelFormat::YUV420P, changed),
            (4, PixelFormat::YUV420P, ColorInfo::default()),
            (
                4,
                PixelFormat::YUV420P,
                ColorInfo {
                    chroma_location: Some(coreav_frame::ChromaLocation::Center),
                    ..original
                },
            ),
        ]
        .into_iter()
        .enumerate()
        {
            let path = std::env::temp_dir()
                .join(format!("coreav-ffv1-late-{}-{index}", std::process::id()));
            let spool = crate::pipeline::Spool::create(&path, "test").unwrap();
            let mut run = Run {
                options: &options,
                expected: &times,
                packets: reserve(2).unwrap(),
                offsets: reserve(2).unwrap(),
                encoder: None,
                track: None,
                shape: None,
                aspect: Some((1, 1)),
                stream_colour: original,
                spool: spool.handle().unwrap(),
                bytes: 0,
                time: (Instant::now() + std::time::Duration::from_secs(5)).into(),
            };
            let frame = |pts, width, format, color| Frame {
                pts: Some(pts),
                color,
                pixels: coreav_frame::Picture::zeroed(width, 4, format)
                    .unwrap()
                    .into(),
            };
            assert_eq!(
                run.take(frame(0, 4, yuv444, original)).unwrap_err().kind(),
                coreav_decode::ErrorKind::Unsupported
            );
            assert_eq!(
                run.decode_error(coreav_decode::Error::new(
                    coreav_decode::ErrorKind::Unsupported,
                    "unsupported source"
                ))
                .kind(),
                coreav_decode::ErrorKind::Unsupported
            );
            run.take(frame(0, 4, PixelFormat::YUV420P, original))
                .unwrap();
            for kind in [
                coreav_decode::ErrorKind::Unsupported,
                coreav_decode::ErrorKind::CodecNotAllowed,
            ] {
                assert_eq!(
                    run.decode_error(coreav_decode::Error::new(kind, "changed source"))
                        .kind(),
                    coreav_decode::ErrorKind::InvalidData
                );
            }
            assert_eq!(
                run.decode_error(coreav_decode::Error::new(
                    coreav_decode::ErrorKind::Timeout,
                    "expired source"
                ))
                .kind(),
                coreav_decode::ErrorKind::Timeout
            );
            let before = run.bytes;
            let error = run.take(frame(40, width, format, color)).unwrap_err();
            assert_eq!(error.kind(), coreav_decode::ErrorKind::InvalidData);
            assert_eq!(run.packets.len(), 1);
            assert_eq!(run.bytes, before);
        }
    }

    #[test]
    fn rounding_is_exact_for_both_signs_and_extremes() {
        for (n, expected) in [(1, 1), (-1, 0), (3, 2), (-3, -1)] {
            assert_eq!(
                ns(Rational::new(n, 2_000_000_000).unwrap()).unwrap(),
                expected
            );
        }
        assert!(ns(Rational::from_int(i128::MAX)).is_err());
        assert_eq!(tick(-500_000).unwrap(), 0);
        assert_eq!(tick(-500_001).unwrap(), -1);
    }

    #[test]
    fn display_preserves_the_exact_ratio() {
        assert_eq!(
            display(720, 480, Some((4, 3))).unwrap(),
            Display::Pixels(2880, 1440)
        );
        assert_eq!(
            display(720, 480, Some((8, 6))).unwrap(),
            Display::Pixels(2880, 1440)
        );
        assert_eq!(display(720, 480, Some((2, 2))).unwrap(), Display::Encoded);
        assert_eq!(display(720, 480, None).unwrap(), Display::Encoded);
        assert_eq!(
            display(720, 480, Some((u32::MAX, 1))).unwrap(),
            Display::Pixels(720 * u64::from(u32::MAX), 480)
        );
        assert!(display(720, 480, Some((0, 1))).is_err());
    }
}
