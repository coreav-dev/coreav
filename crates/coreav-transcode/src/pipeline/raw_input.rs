//! Raw R'G'B' frames, which no container holds, encoded into an MP4 file
//! (`docs/design/transcode.md`, "Raw RGB input").

use std::io::{ErrorKind as IoKind, Read, Seek, SeekFrom};

use coreav_frame::{FrameError, Picture, Plane};
use coreav_isobmff::FourCc;
use coreav_isobmff_write::mux::{
    Edit, FileType, MovieHeader, Muxer, RawBox, Sample, TrackHeader, TrackMedia,
};

use super::in_order::{self, Frames, Idle};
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

/// Packed R'G'B' frames of a stream.
pub struct RawFrames<'a> {
    input: &'a mut dyn Read,
    video: RawVideo,
    live: bool,
    /// Memory of frames that were converted.
    spare: Vec<Vec<u8>>,
    left_over: Vec<u8>,
}

impl<'a> RawFrames<'a> {
    /// The frames of `input`, of the size that `video` states. `live` says
    /// that the input can still be written, as a pipe can.
    pub fn new(input: &'a mut dyn Read, video: RawVideo, live: bool) -> Self {
        Self {
            input,
            video,
            live,
            spare: Vec::new(),
            left_over: Vec::new(),
        }
    }

    /// The bytes after the last whole frame, once there are no more frames.
    pub fn left_over(&self) -> &[u8] {
        &self.left_over
    }
}

/// The bytes of a frame and of the converted picture, which takes half as much.
fn with_converted(frame: u64) -> u64 {
    frame.saturating_add(frame / 2)
}

impl Frames for RawFrames<'_> {
    type Job = (RawVideo, Vec<u8>);
    type Made = (Result<Picture, FrameError>, Option<Vec<u8>>);

    fn take(&mut self, idle: &mut Idle<'_>) -> std::io::Result<Option<(Self::Job, u64)>> {
        let size = self.video.frame_bytes().ok_or(IoKind::InvalidInput)?;
        let mut frame = self.spare.pop().unwrap_or_else(|| vec![0; size]);
        let mut filled = 0;
        while let Some(rest) = frame.get_mut(filled..).filter(|rest| !rest.is_empty()) {
            match self.input.read(rest) {
                Ok(0) => {
                    frame.truncate(filled);
                    self.left_over = frame;
                    return Ok(None);
                }
                Ok(count) => filled += count,
                Err(error) if error.kind() == IoKind::Interrupted => {}
                Err(error) if error.kind() == IoKind::WouldBlock => idle()?,
                Err(error) => return Err(error),
            }
        }
        let bytes = u64::try_from(size).map_or(u64::MAX, with_converted);
        Ok(Some(((self.video, frame), bytes)))
    }

    fn usual_bytes(&self) -> Option<u64> {
        let frame = self.video.frame_bytes().filter(|_| !self.live)?;
        u64::try_from(frame).ok().map(with_converted)
    }

    fn make((video, frame): Self::Job) -> Self::Made {
        let (size, frame) = (frame.len(), Arc::new(frame));
        let stride = PixelFormat::Rgb24.row_bytes(0, video.width, video.height);
        let plane = Plane::shared(frame.clone(), 0..size, stride.unwrap_or_default());
        let picture = Picture::new(video.width, video.height, PixelFormat::Rgb24, vec![plane])
            .and_then(|picture| picture.to_yuv420p());
        (picture, Arc::into_inner(frame))
    }

    fn give(&mut self, (picture, frame): Self::Made) -> std::io::Result<Option<Picture>> {
        self.spare.extend(frame);
        picture.map(Some).map_err(std::io::Error::other)
    }
}

/// Encodes `first` and the pictures that follow it to H.264, and writes an MP4
/// file with `movie_boxes` at the end of its movie box to `out`. The spool file
/// is created next to `output` and removed before this returns.
#[allow(clippy::too_many_arguments)]
pub fn encode_raw<F: Frames>(
    first: Picture,
    rest: &mut F,
    video: RawVideo,
    options: &TranscodeOptions,
    movie_boxes: Vec<RawBox>,
    launcher: Option<&ExecLauncher>,
    output: &Path,
    out: &mut dyn Write,
) -> Result<RawSummary, Error> {
    let time = options.time_limit()?;
    let settings = video.settings(options)?;
    let program = program(options)?;
    let (ticks_a_second, frame_ticks) = video
        .clock()
        .ok_or_else(|| unsupported("this frame rate"))?;
    let spool = Spool::create(output, "spool")?;
    let sent = Arc::new(AtomicU64::new(0));
    let sink = SpoolSink::new(&spool, Arc::clone(&sent), options)?;
    let limits = EncoderLimits::new(encoder_memory(
        &settings,
        options.decode_limits.max_memory_bytes,
        host_memory(),
    ));
    let mut encoder = Encoder::spawn(&program, &settings, launcher, &limits, &time, sink)
        .map_err(Error::Encode)?;
    in_order::run(rest, in_order::workers(), |rest| {
        let mut next = Some(first);
        while let Some(picture) = next {
            // Before the frame is queued, as the encoder may write its picture
            // at once.
            sent.fetch_add(1, Ordering::SeqCst);
            encoder.send_frame(picture).map_err(Error::Encode)?;
            if time.reached() {
                return Err(timed_out(&time));
            }
            let mut failed = None;
            let read = rest(&mut || {
                // Time without input doesn't count.
                time.moved();
                encoder.check().map_err(|error| {
                    failed = Some(error);
                    IoKind::Other.into()
                })
            });
            if let Some(error) = failed {
                return Err(Error::Encode(error));
            }
            time.moved();
            next = read.map_err(|e| Error::Isobmff(coreav_isobmff::Error::Io(e.kind())))?;
        }
        Ok(())
    })?;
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
    let mut data = spool.handle()?;
    data.seek(SeekFrom::Start(0))
        .map_err(|e| Error::Spool(e.kind()))?;
    let head = time.while_writing(
        out,
        |mut out| {
            let head = muxer.write_head(&mut out).map_err(Error::Remux)?;
            let copied = std::io::copy(&mut data.take(head.data_bytes), &mut out)
                .map_err(|e| Error::Remux(ExtractError::Write(e.kind())))?;
            if copied != head.data_bytes {
                return Err(Error::Spool(IoKind::UnexpectedEof));
            }
            Ok(head)
        },
        Error::Decode,
    )?;
    Ok(RawSummary {
        frames,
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
