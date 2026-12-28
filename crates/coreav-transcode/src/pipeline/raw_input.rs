//! Raw R'G'B' frames, which no container holds, encoded into an MP4 file
//! (`docs/design/transcode.md`, "Raw RGB input").

use std::io::{ErrorKind as IoKind, Read, Seek, SeekFrom};

use coreav_frame::{Picture, Plane};
use coreav_isobmff::FourCc;
use coreav_isobmff_write::mux::{
    Edit, FileType, MovieHeader, Muxer, RawBox, Sample, TrackHeader, TrackMedia,
};

use super::*;

/// The size and rate of packed 8-bit R, G, B frames.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct RawVideo {
    /// Width in pixels.
    pub width: u32,
    /// Height in pixels.
    pub height: u32,
    /// Frames a second, in lowest terms.
    pub rate: FrameRate,
    /// The width of a pixel to its height, where the source states it.
    pub aspect: Option<(u32, u32)>,
}

/// What [`encode_raw`] wrote.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct RawSummary {
    /// Frames encoded.
    pub frames: u64,
    /// Bytes after the last whole frame, which are left out.
    pub left_over: usize,
    /// The encoder program: `x264` or `ffmpeg`.
    pub encoder: &'static str,
    /// Bytes of the MP4 file.
    pub bytes_written: u64,
}

impl RawVideo {
    /// The bytes of one frame.
    pub fn frame_bytes(&self) -> Option<usize> {
        let rows = usize::try_from(self.height).ok()?;
        PixelFormat::Rgb24
            .row_bytes(0, self.width, self.height)?
            .checked_mul(rows)
    }

    /// The ticks a second and the ticks of a frame that FFmpeg's MP4 writer
    /// takes: the rate's terms, doubled until there are 10,000 a second.
    fn clock(&self) -> Option<(u32, u32)> {
        let (mut ticks, mut frame) = (self.rate.num, self.rate.den);
        while ticks > 0 && ticks < 10_000 {
            (ticks, frame) = (ticks.checked_mul(2)?, frame.checked_mul(2)?);
        }
        (ticks > 0 && frame > 0).then_some((ticks, frame))
    }

    fn picture(&self, bytes: Vec<u8>) -> Result<Picture, coreav_frame::FrameError> {
        let stride = PixelFormat::Rgb24
            .row_bytes(0, self.width, self.height)
            .unwrap_or_default();
        let planes = vec![Plane::new(bytes, stride)];
        Picture::new(self.width, self.height, PixelFormat::Rgb24, planes)?.to_yuv420p()
    }

    fn settings(&self, options: &TranscodeOptions) -> Result<EncoderSettings, Error> {
        let settings = EncoderSettings {
            preset: options.preset.clone(),
            constraints: options.constraints,
            rate: options.rate,
            threads: options.threads,
            keyint: options.keyint,
            sample_aspect: self.aspect,
            ..EncoderSettings::new(self.width, self.height, PixelFormat::YUV420P, self.rate)
        };
        settings
            .validate()
            .map_err(|e| Error::Unsupported(e.message))?;
        // x264 encodes a CRF below 1 without loss.
        if settings.constraints.profile.is_some()
            && matches!(settings.rate, RateControl::Crf(crf) if crf < 1.0)
        {
            return Err(unsupported("a CRF below 1 with an H.264 profile"));
        }
        Ok(settings)
    }

    /// Checks that [`encode_raw`] takes the video and the options and finds
    /// an encoder, so that nothing has to be read to refuse them.
    pub fn check(&self, options: &TranscodeOptions) -> Result<(), Error> {
        self.settings(options)?;
        self.clock().ok_or_else(|| unsupported("this frame rate"))?;
        self.frame_bytes().ok_or_else(|| unsupported("this size"))?;
        program(options).map(|_| ())
    }
}

fn program(options: &TranscodeOptions) -> Result<EncoderProgram, Error> {
    find_encoder(
        options.encoder,
        options.x264.clone(),
        options.ffmpeg.clone(),
    )
    .ok_or_else(|| unsupported("no encoder program: install x264 or ffmpeg with libx264"))
}

/// Fills `buffer` from `input` as far as the input goes, and returns how far.
/// `idle` runs whenever the input has nothing yet (`WouldBlock`); its error
/// ends the wait.
pub fn read_frame(
    input: &mut dyn Read,
    buffer: &mut [u8],
    idle: &mut dyn FnMut() -> std::io::Result<()>,
) -> std::io::Result<usize> {
    let mut filled = 0;
    while let Some(rest) = buffer.get_mut(filled..).filter(|rest| !rest.is_empty()) {
        match input.read(rest) {
            Ok(0) => break,
            Ok(count) => filled += count,
            Err(error) if error.kind() == IoKind::Interrupted => {}
            Err(error) if error.kind() == IoKind::WouldBlock => idle()?,
            Err(error) => return Err(error),
        }
    }
    Ok(filled)
}

/// Encodes `first` and the frames that follow it in `input` to H.264 as
/// limited-range BT.601 4:2:0, and writes an MP4 file with `movie_boxes` at
/// the end of its movie box to `out`. The spool file is created next to
/// `output` and removed before this returns.
#[allow(clippy::too_many_arguments)]
pub fn encode_raw(
    first: Vec<u8>,
    input: &mut dyn Read,
    video: RawVideo,
    options: &TranscodeOptions,
    movie_boxes: Vec<RawBox>,
    launcher: Option<&ExecLauncher>,
    output: &Path,
    out: &mut dyn Write,
) -> Result<RawSummary, Error> {
    let deadline = Instant::now()
        .checked_add(options.timeout)
        .ok_or_else(|| unsupported("timeout out of range"))?;
    let settings = video.settings(options)?;
    let program = program(options)?;
    let (ticks_a_second, frame_ticks) = video
        .clock()
        .ok_or_else(|| unsupported("this frame rate"))?;
    let frame_bytes = video
        .frame_bytes()
        .ok_or_else(|| unsupported("this size"))?;
    let spool = Spool::create(output, "spool")?;
    let sent = Arc::new(AtomicU64::new(0));
    let sink = SpoolSink::new(&spool, Arc::clone(&sent), options)?;
    let limits = EncoderLimits::new(encoder_memory(
        &settings,
        options.decode_limits.max_memory_bytes,
        host_memory(),
    ));
    let mut encoder = Encoder::spawn(&program, &settings, launcher, &limits, deadline, sink)
        .map_err(Error::Encode)?;
    let mut frame = first;
    let left_over = loop {
        let picture = video
            .picture(frame)
            .map_err(|e| unsupported(format!("frame: {e}")))?;
        // Before the frame is queued, as the encoder may write its picture at
        // once.
        sent.fetch_add(1, Ordering::SeqCst);
        encoder.send_frame(picture).map_err(Error::Encode)?;
        if Instant::now() >= deadline {
            return Err(timed_out());
        }
        frame = vec![0; frame_bytes];
        let mut failed = None;
        let read = read_frame(input, &mut frame, &mut || {
            encoder.check().map_err(|error| {
                failed = Some(error);
                IoKind::Other.into()
            })
        });
        if let Some(error) = failed {
            return Err(Error::Encode(error));
        }
        let read = read.map_err(|e| Error::Isobmff(coreav_isobmff::Error::Io(e.kind())))?;
        if read < frame_bytes {
            break read;
        }
    };
    let frames = encoder.frames_sent();
    let encoded = encoder.finish().map_err(Error::Encode)?.close(frames)?;
    if (encoded.config.width, encoded.config.height) != (settings.width, settings.height) {
        return Err(encode_error("the encoder's stream has another size".into()));
    }
    let times: Vec<i64> = (0..i64::try_from(frames).unwrap_or(i64::MAX))
        .map(|index| index.saturating_mul(i64::from(frame_ticks)))
        .collect();
    let order: Vec<u64> = encoded.pictures.iter().map(|p| p.presentation).collect();
    let samples = timing::sample_times_reordered(
        &times,
        &order,
        u64::from(frame_ticks),
        encoded.config.max_num_reorder_frames,
    )
    .map_err(|e| encode_error(e.to_string()))?;
    let start = samples.first().map_or(0, |sample| -sample.dts);
    // FFmpeg's movie clock: the rate's numerator, and at least 1,000.
    let movie_ticks = video.rate.num.max(1_000);
    let length = u64::from(frame_ticks).saturating_mul(frames);
    let in_movie_ticks = |time: u64| {
        let time = u128::from(time) * u128::from(movie_ticks);
        u64::try_from(time.div_ceil(u128::from(ticks_a_second)))
            .map_err(|_| encode_error("the output is too long".into()))
    };
    let shown = in_movie_ticks(length)?;
    // FFmpeg rounds both ends of the edit, moved by how much later than it
    // is decoded the second picture shown is, if others are decoded before it.
    let moved = order
        .iter()
        .position(|presentation| *presentation == 1)
        .filter(|decoded| *decoded > 1)
        .and_then(|decoded| samples.get(decoded))
        .map_or(0, |sample| sample.composition_offset);
    let edited = in_movie_ticks(length.saturating_add(moved))? - in_movie_ticks(moved)?;
    let written = |error: coreav_isobmff::Error| Error::Remux(ExtractError::from(error));
    let mut muxer = Muxer::new(
        FileType {
            major: FourCc(*b"isom"),
            minor: 512,
            compatible: [*b"isom", *b"iso2", *b"avc1", *b"mp41"].map(FourCc).into(),
        },
        MovieHeader {
            timescale: movie_ticks,
            creation_time: 0,
            boxes: movie_boxes,
        },
        &options.isobmff_limits,
    )
    .map_err(written)?;
    let (width, height) = presentation_size(&settings)?;
    let track = muxer
        .add_track(TrackHeader {
            media: TrackMedia::Video {
                matrix: [0x1_0000, 0, 0, 0, 0x1_0000, 0, 0, 0, 0x4000_0000],
                width,
                height,
            },
            timescale: ticks_a_second,
            language: *b"und",
            creation_time: 0,
            media_creation_time: 0,
            flags: 3,
            layer: 0,
            alternate_group: 0,
            edits: vec![Edit {
                duration: edited,
                media_time: start,
                rate: Edit::UNIT_RATE,
            }],
            duration: Some(shown),
            media_duration: None,
            sample_entry: sample_entry(&encoded.config, &settings)?,
            sample_table_boxes: Vec::new(),
            boxes: Vec::new(),
        })
        .map_err(written)?;
    for (picture, time) in encoded.pictures.iter().zip(&samples) {
        let sample = Sample {
            size: picture.size,
            duration: frame_ticks,
            sync: picture.idr,
            composition_offset: i64::try_from(time.composition_offset)
                .map_err(|_| encode_error("a sample time is out of range".into()))?,
        };
        muxer.push_sample(track, sample).map_err(written)?;
    }
    let mut out = out;
    let head = muxer.write_head(&mut out).map_err(Error::Remux)?;
    let mut data = spool.handle()?;
    data.seek(SeekFrom::Start(0))
        .map_err(|e| Error::Spool(e.kind()))?;
    let copied = std::io::copy(&mut data.take(head.data_bytes), &mut out)
        .map_err(|e| Error::Remux(ExtractError::Write(e.kind())))?;
    if copied != head.data_bytes {
        return Err(Error::Spool(IoKind::UnexpectedEof));
    }
    Ok(RawSummary {
        frames,
        left_over,
        encoder: program.name(),
        bytes_written: head.total(),
    })
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]

    use super::*;

    #[test]
    fn clocks_are_those_of_ffmpegs_mp4_writer() {
        for (num, den, ticks, frame) in [
            (1, 1, 16_384, 16_384),
            (1, 2, 16_384, 32_768),
            (7, 1, 14_336, 2_048),
            (10, 1, 10_240, 1_024),
            (25, 2, 12_800, 1_024),
            (25, 1, 12_800, 512),
            (1_000, 1, 16_000, 16),
            (2_997, 100, 11_988, 400),
            (5_000, 1_001, 10_000, 2_002),
            (24_000, 1_001, 24_000, 1_001),
            (90_000, 1, 90_000, 1),
        ] {
            let video = RawVideo {
                width: 2,
                height: 2,
                rate: FrameRate { num, den },
                aspect: None,
            };
            assert_eq!(video.clock(), Some((ticks, frame)), "{num}/{den}");
        }
    }
}
