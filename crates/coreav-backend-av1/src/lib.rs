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
        let parser = || {
            let parser = Parser::new(own);
            if keyframes_only {
                parser.with_keyframes_only()
            } else {
                parser
            }
        };
        let mut decoder = NativeDecoder {
            parser: parser(),
            info: DecoderInfo {
                backend: BackendKind::Native,
                isolation: Isolation::InProcess,
                decoder: "coreav av1, scalar".into(),
            },
            limits: limits.clone(),
            deadline: limits.deadline(),
            color: stream.color,
            ready: VecDeque::new(),
            pending: 0,
            pending_memory: 0,
            decoded: 0,
            keyframes_only,
            eof: false,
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
        Ok(Box::new(decoder))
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

/// A frame ready to be received, with its sample bytes and the heap
/// memory it holds.
struct Ready {
    frame: Frame,
    bytes: u64,
    memory: u64,
}

struct NativeDecoder {
    parser: Parser,
    info: DecoderInfo,
    limits: Limits,
    deadline: Instant,
    color: ColorInfo,
    ready: VecDeque<Ready>,
    pending: u64,
    pending_memory: u64,
    decoded: u64,
    keyframes_only: bool,
    eof: bool,
    failed: bool,
}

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
        self.ready.clear();
        self.pending = 0;
        self.pending_memory = 0;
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

    /// The bytes of memory the queue holds: its frames and its slots.
    fn queue_memory(&self, extra_slots: usize) -> Result<u64, Error> {
        self.ready
            .capacity()
            .max(self.ready.len() + extra_slots)
            .checked_mul(size_of::<Ready>())
            .and_then(|n| u64::try_from(n).ok())
            .and_then(|n| n.checked_add(self.pending_memory))
            .ok_or(limit("AV1 queue memory overflow"))
    }

    /// Reads the temporal unit `packet` and queues the last frame it shows.
    fn send(&mut self, packet: &Packet<'_>) -> Result<(), Error> {
        self.check()?;
        if self.eof {
            return Err(invalid("a packet after the end of the stream"));
        }
        self.limits.check_packet(packet)?;
        let mut rest = packet.data;
        let mut shown: Option<Ready> = None;
        while !rest.is_empty() {
            self.check()?;
            let held = shown.as_ref().map_or(0, |s| s.memory);
            let budget = self
                .limits
                .max_memory_bytes
                .checked_sub(self.queue_memory(1)?)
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
            let ready = convert(picture, &frame, color, packet.pts, &self.limits)?;
            let total = self
                .parser
                .held_bytes()
                .checked_add(self.queue_memory(1)?)
                .and_then(|n| n.checked_add(ready.memory))
                .ok_or(limit("AV1 memory overflow"))?;
            if total > self.limits.max_memory_bytes {
                return Err(limit("AV1 frames exceed the memory budget"));
            }
            shown = Some(ready);
        }
        if let Some(ready) = shown {
            let decoded = self
                .decoded
                .checked_add(ready.bytes)
                .filter(|n| *n <= self.limits.max_decoded_bytes)
                .ok_or(limit("decoded AV1 frames exceed the output budget"))?;
            let pending = self
                .pending
                .checked_add(ready.bytes)
                .filter(|n| *n <= self.limits.max_pending_bytes)
                .ok_or(limit("pending AV1 frames exceed the output budget"))?;
            self.ready
                .try_reserve(1)
                .map_err(|_| limit("out of memory for pending AV1 frames"))?;
            self.pending_memory = self
                .pending_memory
                .checked_add(ready.memory)
                .ok_or(limit("AV1 memory overflow"))?;
            self.ready.push_back(ready);
            self.decoded = decoded;
            self.pending = pending;
        }
        self.check()
    }
}

impl Decoder for NativeDecoder {
    fn send_packet(&mut self, packet: &Packet<'_>) -> Result<(), Error> {
        let result = self.send(packet);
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
        if let Err(error) = self.check() {
            self.fail();
            return Err(error);
        }
        Ok(self.ready.pop_front().map(|ready| {
            self.pending -= ready.bytes;
            self.pending_memory -= ready.memory;
            ready.frame
        }))
    }
    fn info(&self) -> &DecoderInfo {
        &self.info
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

/// Copies `picture`, the frame `shown`, into a packed frame.
fn convert(
    picture: &Av1Picture,
    shown: &Shown,
    color: ColorInfo,
    pts: Option<i64>,
    limits: &Limits,
) -> Result<Ready, Error> {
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
    let mut planes = Vec::new();
    planes
        .try_reserve_exact(format.plane_count())
        .map_err(|_| limit("out of memory for AV1 plane descriptors"))?;
    let mut memory = planes.capacity() * size_of::<Plane>();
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
        memory += data.capacity();
        planes.push(Plane::new(data, row_bytes));
    }
    let pixels = Picture::new(width, height, format, planes)?;
    Ok(Ready {
        frame: Frame {
            pts,
            color,
            pixels: Pixels::Cpu(pixels),
        },
        bytes,
        memory: u64::try_from(memory).map_err(|_| limit("AV1 memory overflow"))?,
    })
}

#[cfg(test)]
mod tests;
