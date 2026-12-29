//! The opt-in native AV1 backend of the decode boundary.
//! It is not part of default or release builds (`docs/design/av1-decoder.md`).

#![forbid(unsafe_code)]

use std::collections::VecDeque;
use std::time::Instant;

use coreav_av1::{ColorConfig, Obu, ObuHeader, ObuType, Parser, Picture as Av1Picture, Row, Shown};
use coreav_decode::{
    Backend, BackendKind, Codec, ConfigKind, Decoder, DecoderInfo, Error, ErrorKind, Isolation,
    Limits, Packet, StreamConfig, StreamTraits, Support,
};
use coreav_frame::{Chroma, ChromaLocation, ColorInfo, Frame, Picture, PixelFormat, Pixels, Plane};

/// Options of the native AV1 backend.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct NativeOptions {
    /// Decode key frames only: a temporal unit gives out a frame only when
    /// the last frame it shows is a decoded key frame.
    pub keyframes_only: bool,
    /// Frames decoded at once, each on a thread of its own
    /// ([`coreav_av1::Parser::with_threads`]), from 1 to 16; `None` takes
    /// the host's cores. The number is lowered, down to one, while the frames
    /// in flight would not fit `Limits::max_memory_bytes`, which the frames
    /// not received yet may pass by an eighth, and is one where
    /// threads cannot be started. The frames and the error that ends the
    /// stream are the same whatever the number, for a caller that receives
    /// what is ready after each packet. With more than one, a frame
    /// comes up to one packet per thread later, and the error of a packet
    /// comes from [`Decoder::receive_frame`] after the frames before it.
    pub threads: Option<usize>,
}

/// The most frames decoded at once, whatever the caller asks for.
const MAX_THREADS: usize = 16;

/// The threads to decode with where the caller does not say.
fn host_threads() -> usize {
    std::thread::available_parallelism().map_or(1, std::num::NonZeroUsize::get)
}

/// CoreAV's native AV1 backend, in the calling process.
#[derive(Clone, Copy, Debug, Default)]
pub struct NativeAv1 {
    options: NativeOptions,
}

impl NativeAv1 {
    /// Decodes every frame.
    pub fn new() -> Self {
        Self::default()
    }

    /// Decodes with `options`.
    pub fn with_options(options: NativeOptions) -> Self {
        Self { options }
    }
}

impl Backend for NativeAv1 {
    fn kind(&self) -> BackendKind {
        BackendKind::Native
    }

    fn supports(&self, stream: &StreamConfig, _: &StreamTraits) -> Support {
        match configuration(stream) {
            Ok(_) => Support::Yes,
            Err(error) => Support::No(error.message),
        }
    }

    fn open(&self, stream: &StreamConfig, limits: &Limits) -> Result<Box<dyn Decoder>, Error> {
        Ok(Box::new(self.session(stream, limits)?))
    }
}

impl NativeAv1 {
    fn session(&self, stream: &StreamConfig, limits: &Limits) -> Result<NativeDecoder, Error> {
        let obus = configuration(stream)?;
        if limits.max_reference_frames < coreav_av1::NUM_REF_FRAMES as u32 {
            return Err(limit("AV1 requires eight reference slots"));
        }
        if obus.len() as u64 > limits.max_packet_bytes {
            return Err(limit("the av1C record exceeds the packet limit"));
        }
        if stream.width.is_some_and(|width| width > limits.max_width)
            || stream
                .height
                .is_some_and(|height| height > limits.max_height)
        {
            return Err(limit("declared AV1 dimensions exceed the frame limit"));
        }
        if let (Some(width), Some(height)) = (stream.width, stream.height) {
            limits.check_frame(
                width,
                height,
                declared_bytes(&stream.traits(), width, height),
            )?;
        }
        let own = coreav_av1::Limits {
            max_width: limits.max_width,
            max_height: limits.max_height,
            max_pixels: limits.max_pixels,
            max_frame_bytes: limits.max_frame_bytes,
            max_memory_bytes: limits.max_memory_bytes,
        };
        let keyframes_only = self.options.keyframes_only;
        let threads = self.options.threads.unwrap_or_else(host_threads);
        let threads = threads.clamp(1, MAX_THREADS);
        let parser = || {
            let parser = Parser::new(own).with_threads(threads);
            if keyframes_only {
                parser.with_keyframes_only()
            } else {
                parser
            }
        };
        let first = parser();
        let slots = first.frames_in_flight().max(QUEUE_SLOTS);
        let mut decoder = NativeDecoder {
            threads: first.frames_in_flight(),
            parser: first,
            info: DecoderInfo {
                backend: BackendKind::Native,
                isolation: Isolation::InProcess,
                decoder: "coreav av1, scalar".into(),
            },
            limits: limits.clone(),
            deadline: limits.deadline(),
            color: stream.color,
            units: VecDeque::with_capacity(slots),
            decoded: 0,
            keyframes_only,
            eof: false,
            ended: None,
            failed: false,
        };
        // A sync sample carries its own sequence header; the record's copy
        // only serves a stream whose first sample lacks it, so a record the
        // parser refuses leaves the decision to the samples.
        match decoder.read_config(obus) {
            Err(error) if error.kind == ErrorKind::Timeout => return Err(error),
            Err(_) => decoder.parser = parser(),
            Ok(()) => {}
        }
        Ok(decoder)
    }
}

fn limit(reason: &'static str) -> Error {
    Error::new(ErrorKind::Limit, reason)
}
fn invalid(reason: &'static str) -> Error {
    Error::new(ErrorKind::InvalidData, reason)
}
fn unsupported(reason: &'static str) -> Error {
    Error::new(ErrorKind::Unsupported, reason)
}

/// Checks that `stream` is AV1 with no record or a valid `av1C`, and
/// returns the record's OBUs (`configOBUs`).
fn configuration(stream: &StreamConfig) -> Result<&[u8], Error> {
    if stream.codec != Codec::Av1 {
        return Err(unsupported("this backend decodes AV1 only"));
    }
    let Some(config) = &stream.config else {
        return Ok(&[]);
    };
    if config.kind != ConfigKind::Av1c {
        return Err(unsupported("AV1 requires an av1C record"));
    }
    let data = config.data.as_slice();
    let (Some(&first), Some(obus)) = (data.first(), data.get(4..)) else {
        return Err(invalid("truncated av1C"));
    };
    // `marker` (1) and `version` (1) of the AV1 ISOBMFF binding.
    if first != 0x81 {
        return Err(invalid("invalid av1C marker or version"));
    }
    Ok(obus)
}

/// The bytes of a frame of the declared size: from the bit depth and
/// chroma format the record gives, else those of 8-bit monochrome, the
/// smallest; each frame's own bytes are checked once it is decoded.
fn declared_bytes(traits: &StreamTraits, width: u32, height: u32) -> u64 {
    let pixels = u64::from(width) * u64::from(height);
    let (Some(depth), Some(chroma)) = (traits.bit_depth, traits.chroma) else {
        return pixels;
    };
    let sample = if depth > 8 { 2 } else { 1 };
    let chroma_eighths = match chroma {
        Chroma::Mono => 0,
        Chroma::Cs420 => 4,
        Chroma::Cs422 => 8,
        Chroma::Cs444 => 16,
    };
    pixels.saturating_mul(sample * (8 + chroma_eighths)) / 8
}

/// The frame a temporal unit gives out, to be received.
struct Unit {
    output: Output,
    layout: Layout,
    color: ColorInfo,
    pts: Option<i64>,
}

enum Output {
    /// A frame that may still be decoding.
    Decoding(Av1Picture),
    /// A frame waited for, for the caller to receive now.
    Decoded(Av1Picture),
    Ready(Frame),
}

impl Unit {
    fn is_decoding(&self) -> bool {
        matches!(self.output, Output::Decoding(_))
    }

    /// Whether [`Unit::frame`] returns without waiting.
    fn is_ready(&self) -> bool {
        match &self.output {
            Output::Decoding(picture) => picture.is_ready(),
            Output::Decoded(_) | Output::Ready(_) => true,
        }
    }

    /// The frame, once it is decoded, or the first error of the frames up to
    /// it.
    fn frame(self) -> Result<Frame, Error> {
        match self.output {
            Output::Decoding(picture) | Output::Decoded(picture) => {
                picture.wait().map_err(codec_error)?;
                convert(&picture, &self.layout, self.color, self.pts)
            }
            Output::Ready(frame) => Ok(frame),
        }
    }
}

struct NativeDecoder {
    parser: Parser,
    info: DecoderInfo,
    limits: Limits,
    deadline: Instant,
    color: ColorInfo,
    threads: usize,
    /// The units not received yet, those still decoding last.
    units: VecDeque<Unit>,
    decoded: u64,
    keyframes_only: bool,
    eof: bool,
    /// With threads, the error that ends the stream after `units`.
    ended: Option<Error>,
    failed: bool,
}

/// The part of the memory budget the pictures that other threads are still
/// decoding may take when a packet has been read. They come beside what one
/// thread needs for the next packet, which is not refused for them.
const WAITING_SHARE: u64 = 8;

/// The slots the queue starts with.
const QUEUE_SLOTS: usize = 4;

impl NativeDecoder {
    fn check(&self) -> Result<(), Error> {
        if self.failed {
            return Err(invalid("the AV1 decode request failed"));
        }
        if Instant::now() >= self.deadline {
            return Err(Error::new(ErrorKind::Timeout, "the decode deadline passed"));
        }
        Ok(())
    }

    fn fail(&mut self) {
        self.failed = true;
        self.units.clear();
    }

    /// Reads the sequence headers and metadata of `configOBUs` and skips
    /// their other OBUs, so that this backend decodes no frame before the
    /// first packet.
    fn read_config(&mut self, mut obus: &[u8]) -> Result<(), Error> {
        while !obus.is_empty() {
            self.check()?;
            let header = ObuHeader::read(obus).map_err(codec_error)?;
            let (obu, rest) = obus
                .split_at_checked(header.total_bytes())
                .ok_or(invalid("truncated av1C OBU"))?;
            if matches!(header.obu_type, ObuType::SequenceHeader | ObuType::Metadata) {
                self.parser.read_obu(obu).map_err(codec_error)?;
            }
            obus = rest;
        }
        Ok(())
    }

    /// The units the caller could have received: all but those that
    /// [`NativeDecoder::settle`] leaves to the other threads.
    fn pending(&self) -> impl Iterator<Item = &Layout> {
        let ready = self.units.iter().filter(|unit| !unit.is_decoding());
        ready.map(|unit| &unit.layout)
    }

    /// The bytes of memory the pending units hold, with the queue's slots
    /// but one for each other thread, so that a caller that receives what
    /// is ready has the same budget at every number of threads.
    fn queue_memory(&self) -> Result<u64, Error> {
        let slots = self.units.capacity().max(self.units.len() + 1);
        let slots = (slots + 1 - self.threads.min(slots)).max(QUEUE_SLOTS) * size_of::<Unit>();
        self.pending()
            .try_fold(slots as u64, |sum, layout| sum.checked_add(layout.memory))
            .ok_or(limit("AV1 queue memory overflow"))
    }

    /// Reads the temporal unit `packet` and queues the last frame it shows.
    fn send(&mut self, packet: &Packet<'_>) -> Result<(), Error> {
        self.limits.check_packet(packet)?;
        self.copy_out()?;
        let mut rest = packet.data;
        let mut shown: Option<Unit> = None;
        while !rest.is_empty() {
            self.check()?;
            let held = shown.as_ref().map_or(0, |s| s.layout.memory);
            let budget = self
                .limits
                .max_memory_bytes
                .checked_sub(self.queue_memory()?)
                .and_then(|n| n.checked_sub(held))
                .ok_or(limit("pending AV1 frames exceed the memory budget"))?;
            self.parser.set_max_memory_bytes(budget);
            let (obu, used) = self.parser.read_obu(rest).map_err(codec_error)?;
            rest = rest.get(used..).unwrap_or_default();
            let (Obu::FrameHeader { shown: Some(frame) }
            | Obu::TileGroup {
                shown: Some(frame), ..
            }) = obu
            else {
                continue;
            };
            if packet.discard {
                continue;
            }
            drop(shown.take());
            let Some(picture) = self.parser.picture() else {
                if self.keyframes_only {
                    continue;
                }
                return Err(invalid("a shown AV1 frame has no samples"));
            };
            let color = self
                .color
                .or(in_band(self.parser.sequence_header().map(|s| &s.color)));
            let layout = Layout::new(picture, &frame, &self.limits)?;
            let total = self
                .parser
                .held_bytes()
                .checked_add(self.queue_memory()?)
                .and_then(|n| n.checked_add(layout.memory))
                .ok_or(limit("AV1 memory overflow"))?;
            if total > self.limits.max_memory_bytes {
                return Err(limit("AV1 frames exceed the memory budget"));
            }
            let mut unit = Unit {
                output: Output::Decoding(picture.clone()),
                layout,
                color,
                pts: packet.pts,
            };
            if self.threads == 1 {
                unit = ready(unit)?;
            }
            shown = Some(unit);
        }
        if let Some(unit) = shown {
            self.decoded = self
                .decoded
                .checked_add(unit.layout.bytes)
                .filter(|n| *n <= self.limits.max_decoded_bytes)
                .ok_or(limit("decoded AV1 frames exceed the output budget"))?;
            self.units
                .try_reserve(1)
                .map_err(|_| limit("out of memory for pending AV1 frames"))?;
            let bytes = unit.layout.bytes;
            self.units.push_back(unit);
            self.settle()?;
            let pending = self
                .pending()
                .try_fold(0u64, |sum, layout| sum.checked_add(layout.bytes));
            if pending.is_none_or(|n| n.max(bytes) > self.limits.max_pending_bytes) {
                self.units.pop_back();
                return Err(limit("pending AV1 frames exceed the output budget"));
            }
        }
        self.check()
    }

    /// Waits for the units the caller can receive: those with more after them
    /// than frames may be in flight, or than fit [`WAITING_SHARE`].
    fn settle(&mut self) -> Result<(), Error> {
        let mut room = self.limits.max_memory_bytes / WAITING_SHARE;
        let waiting = self.units.iter().rev().take_while(|unit| {
            let Output::Decoding(picture) = &unit.output else {
                return false;
            };
            let rest = room.checked_sub(picture.held_bytes());
            room = rest.unwrap_or(0);
            rest.is_some()
        });
        let waiting = waiting.take(self.parser.frames_in_flight() - 1).count();
        let done = self.units.len() - waiting;
        for unit in self.units.iter_mut().take(done) {
            if let Output::Decoding(picture) = &unit.output {
                picture.wait().map_err(codec_error)?;
                unit.output = Output::Decoded(picture.clone());
            }
        }
        Ok(())
    }

    /// Copies out the units the caller did not receive, whose pictures hold
    /// more than their frames.
    fn copy_out(&mut self) -> Result<(), Error> {
        for unit in &mut self.units {
            if let Output::Decoded(picture) = &unit.output {
                let frame = convert(picture, &unit.layout, unit.color, unit.pts)?;
                unit.output = Output::Ready(frame);
            }
        }
        Ok(())
    }
}

/// `unit` with its frame decoded and copied out.
fn ready(unit: Unit) -> Result<Unit, Error> {
    let (layout, color, pts) = (unit.layout, unit.color, unit.pts);
    Ok(Unit {
        output: Output::Ready(unit.frame()?),
        layout,
        color,
        pts,
    })
}

impl NativeDecoder {
    /// The next frame, waiting for it when no packet follows.
    fn receive(&mut self) -> Result<Option<Frame>, Error> {
        let last = self.eof || self.ended.is_some();
        if self.units.front().is_some_and(|u| last || u.is_ready())
            && let Some(unit) = self.units.pop_front()
        {
            return unit.frame().map(Some);
        }
        if !last || !self.units.is_empty() {
            return Ok(None);
        }
        match self.ended.take() {
            Some(error) => Err(error),
            None => self.parser.finish().map_err(codec_error).map(|()| None),
        }
    }
}

impl Decoder for NativeDecoder {
    fn send_packet(&mut self, packet: &Packet<'_>) -> Result<(), Error> {
        let mut result = self.check();
        if result.is_ok() && self.eof {
            result = Err(invalid("a packet after the end of the stream"));
        }
        if result.is_ok() && self.ended.is_none() {
            result = self.send(packet);
            if self.threads > 1
                && let Err(error) = result
            {
                if error.kind == ErrorKind::Timeout {
                    self.fail();
                    return Err(error);
                }
                let first = self.parser.finish().map_err(codec_error);
                self.ended = Some(first.err().unwrap_or(error));
                result = self.check();
            }
        }
        if result.is_err() {
            self.fail();
        }
        result
    }
    fn send_eof(&mut self) -> Result<(), Error> {
        let result = self.check();
        if result.is_err() {
            self.fail();
        }
        result?;
        self.eof = true;
        Ok(())
    }
    fn receive_frame(&mut self) -> Result<Option<Frame>, Error> {
        let result = self
            .check()
            .and_then(|()| self.receive())
            .and_then(|frame| self.check().map(|()| frame));
        if result.is_err() {
            self.fail();
        }
        result
    }
    fn info(&self) -> &DecoderInfo {
        &self.info
    }

    fn hold(&mut self, work: &mut dyn FnMut() -> std::time::Duration) {
        if let Some(later) = self.deadline.checked_add(work()) {
            self.deadline = later;
        }
    }
}

fn codec_error(error: coreav_av1::Error) -> Error {
    let kind = match error {
        coreav_av1::Error::Limit(_) => ErrorKind::Limit,
        coreav_av1::Error::Unsupported(_) => ErrorKind::Unsupported,
        coreav_av1::Error::Invalid(_) | coreav_av1::Error::Truncated(_) => ErrorKind::InvalidData,
    };
    Error::new(kind, error.to_string())
}

/// The colour description of the sequence header's `color_config`, with
/// the value 2 (unspecified) of each code as none.
fn in_band(color: Option<&ColorConfig>) -> ColorInfo {
    let Some(c) = color else {
        return ColorInfo::default();
    };
    let code = |v: u8| (v != 2).then_some(v);
    ColorInfo {
        primaries: code(c.color_primaries),
        transfer: code(c.transfer_characteristics),
        matrix: code(c.matrix_coefficients),
        full_range: Some(c.color_range),
        // `chroma_sample_position` (6.4.2): 1 is vertically between rows
        // and horizontally with the left luma sample, 2 with the top-left one.
        chroma_location: match (c.subsampling_x && c.subsampling_y, c.chroma_sample_position) {
            (true, 1) => Some(ChromaLocation::Left),
            (true, 2) => Some(ChromaLocation::TopLeft),
            _ => None,
        },
    }
}

/// How a frame is packed.
#[derive(Clone, Copy)]
struct Layout {
    format: PixelFormat,
    width: u32,
    height: u32,
    /// The bytes of its samples, and of the heap memory it holds.
    bytes: u64,
    memory: u64,
}

impl Layout {
    /// The layout of `picture`, the frame `shown`, which need not be decoded
    /// yet, checked against the frame limits.
    fn new(picture: &Av1Picture, shown: &Shown, limits: &Limits) -> Result<Layout, Error> {
        let chroma = match (shown.mono_chrome, shown.subsampling_x, shown.subsampling_y) {
            (true, _, _) => Chroma::Mono,
            (false, true, true) => Chroma::Cs420,
            (false, true, false) => Chroma::Cs422,
            (false, false, false) => Chroma::Cs444,
            (false, false, true) => return Err(invalid("AV1 subsampling of rows only")),
        };
        let format = PixelFormat::Yuv {
            chroma,
            depth: picture.bit_depth(),
        };
        if picture.planes() != format.plane_count() {
            return Err(invalid("AV1 planes differ from the frame's format"));
        }
        let (width, height) = picture
            .size(0)
            .and_then(|(w, h)| Some((u32::try_from(w).ok()?, u32::try_from(h).ok()?)))
            .ok_or(invalid("AV1 frame size"))?;
        let mut bytes = 0u64;
        for plane in 0..format.plane_count() {
            let rows = format
                .plane_size(plane, width, height)
                .map(|(_, rows)| u64::from(rows))
                .zip(format.row_bytes(plane, width, height))
                .and_then(|(rows, row)| rows.checked_mul(u64::try_from(row).ok()?))
                .ok_or(limit("AV1 plane size overflow"))?;
            bytes = bytes
                .checked_add(rows)
                .ok_or(limit("AV1 frame size overflow"))?;
        }
        limits.check_frame(width, height, bytes)?;
        let memory = bytes
            .checked_add((format.plane_count() * size_of::<Plane>()) as u64)
            .ok_or(limit("AV1 memory overflow"))?;
        Ok(Layout {
            format,
            width,
            height,
            bytes,
            memory,
        })
    }
}

/// Copies `picture`, once decoded, into a packed frame.
fn convert(
    picture: &Av1Picture,
    layout: &Layout,
    color: ColorInfo,
    pts: Option<i64>,
) -> Result<Frame, Error> {
    let Layout {
        format,
        width,
        height,
        ..
    } = *layout;
    let mut planes = Vec::new();
    planes
        .try_reserve_exact(format.plane_count())
        .map_err(|_| limit("out of memory for AV1 plane descriptors"))?;
    for plane in 0..format.plane_count() {
        let (columns, rows) = picture.size(plane).ok_or(invalid("AV1 plane size"))?;
        let row_bytes = format
            .row_bytes(plane, width, height)
            .ok_or(invalid("AV1 plane size"))?;
        let mut data = Vec::new();
        data.try_reserve_exact(
            row_bytes
                .checked_mul(rows)
                .ok_or(limit("AV1 plane size overflow"))?,
        )
        .map_err(|_| limit("out of memory for an AV1 frame"))?;
        for y in 0..rows {
            match picture.row(plane, y).ok_or(invalid("AV1 plane rows"))? {
                Row::Eight(row) if row.len() == columns && row_bytes == columns => {
                    data.extend_from_slice(row);
                }
                Row::High(row) if row.len() == columns && row_bytes == 2 * columns => {
                    data.extend(row.iter().flat_map(|s| s.to_le_bytes()));
                }
                _ => return Err(invalid("AV1 sample storage differs from its depth")),
            }
        }
        planes.push(Plane::new(data, row_bytes));
    }
    let pixels = Picture::new(width, height, format, planes)?;
    Ok(Frame {
        pts,
        color,
        pixels: Pixels::Cpu(pixels),
    })
}

#[cfg(test)]
mod tests;
