//! Raw `rgb24` frames from a pipe or a file, and numbered PNG files, encoded
//! with `libx264` (`docs/design/transcode.md`, "Raw RGB input" and "Numbered
//! PNG files").

use std::fs::File;
use std::io::{ErrorKind, Read};
use std::path::{Path, PathBuf};
use std::time::Duration;

use coreav_thumbnail::PngImage;
use coreav_transcode::encoder::FrameRate;
use coreav_transcode::{RawSummary, RawVideo, read_frame};

use super::args::{self, Codec, Command, Demuxer, Muxer, PngFiles, Spec};
use super::{Refusal, Stop, TranscodeJob, encode};
use crate::error::Failure;
use crate::fallback::NotNative;
use crate::ffprobe::args::Kind2;
use crate::interrupt;
use crate::output::{self, WriteFailure};
use crate::split::Pattern;
use crate::strict_safe::StrictSafe;
use crate::transcode;

/// A pipe can stay open far longer than a file takes to encode, and what was
/// read from it cannot be handed to FFmpeg.
const LIMIT: Duration = Duration::from_secs(7 * 24 * 3_600);

/// Most bytes of a PNG file, and of the samples in it.
const MAX_PNG: u64 = 512 << 20;

/// FFmpeg filters the chroma of lower pictures with other weights.
const LEAST_ROWS: u32 = 12;

/// Numbers from the first allowed one on that the first file can have.
const FIRST_NUMBERS: usize = 5;

/// Refuses what the encode of raw frames does not take of the options that
/// [`args::parse`] lets through.
fn admit(command: &Command) -> Result<(), Refusal> {
    let video = |spec: &Spec| {
        matches!(
            spec,
            Spec::All | Spec::Index(0) | Spec::Kind(Kind2::Video, None | Some(0))
        )
    };
    if cfg!(not(unix)) {
        return Err(Refusal::not_native(
            "raw video input on this system, where no encoder can be started",
        ));
    }
    if !command.more_inputs.is_empty() {
        return Err(Refusal::not_native(
            "raw video or PNG input beside another input",
        ));
    }
    if command.muxer != Muxer::Mp4 || command.hls.is_some() {
        return Err(Refusal::not_native(
            "raw video or PNG input with other than an MP4 output",
        ));
    }
    if !command
        .codecs
        .iter()
        .all(|(spec, codec)| *codec == Codec::Libx264 && video(spec))
    {
        return Err(Refusal::not_native(
            "raw video or PNG input with another codec than libx264",
        ));
    }
    if command.encoding.pixel_format.as_deref() != Some("yuv420p") {
        return Err(Refusal::not_native(
            "raw rgb24 or PNG input without -pix_fmt yuv420p after it (ffmpeg would encode 4:4:4)",
        ));
    }
    Ok(())
}

/// Encodes the frames of the command's input. Everything that can be refused
/// is, before the first byte of a pipe is read.
pub(super) fn write(command: &Command, strict_safe: StrictSafe) -> Result<serde_json::Value, Stop> {
    admit(command)?;
    encode::preflight(command, strict_safe)?;
    let job = TranscodeJob {
        video: 0,
        audio: Vec::new(),
        audio_encoder: None,
        pcm: None,
        shape: None,
        reordered: false,
        asked_size: None,
        frame_size: None,
        left_out_covers: Vec::new(),
        chapters: coreav_isobmff_write::Chapters::default(),
        flv_tags: None,
        pace: None,
    };
    let encoder = encode::encoder(&job, strict_safe)?;
    let request = transcode::Request {
        timeout: LIMIT.as_secs(),
        ..encode::request(command, &job, encoder, strict_safe)?
    };
    match command.demuxer {
        Some(Demuxer::RawVideo(video)) => write_raw(command, video, &request),
        Some(Demuxer::PngFiles(files)) => write_files(command, files, &request),
        _ => Err(Refusal::not_native("an input that is not raw frames here").into()),
    }
}

fn write_raw(
    command: &Command,
    video: args::RawVideo,
    request: &transcode::Request,
) -> Result<serde_json::Value, Stop> {
    let video = RawVideo {
        width: video.width,
        height: video.height,
        rate: rate(video.rate),
        aspect: None,
    };
    transcode::check_raw(request, video)?;
    let piped = args::stdin(&command.input);
    if !piped && !std::fs::metadata(&command.input).is_ok_and(|found| found.is_file()) {
        return Err(Refusal::not_native("an input that is not a regular file").into());
    }
    let place = Place::new(command)?;
    let read = |error| WriteFailure::Rejected(Failure::io(error));
    let _armed = interrupt::arm().map_err(read)?;
    let mut input = Live(if piped {
        standard_input().map_err(read)?
    } else {
        File::open(&command.input).map_err(read)?
    });
    let mut first = vec![0; video.frame_bytes().unwrap_or_default()];
    let size = read_frame(&mut input, &mut first, &mut || Ok(())).map_err(read)?;
    if size < first.len() {
        if interrupt::requested() {
            return Err(Stop::Interrupted);
        }
        let refusal = NotNative::property(
            "raw video of less than one frame",
            "not supported by coreav ffmpeg: raw video of less than one frame",
        );
        if !piped {
            return Err(Refusal::NotNative(refusal).into());
        }
        first.truncate(size);
        return Err(Stop::Consumed(refusal, first));
    }
    let written = place.encode(request, video, first, &mut input);
    let summary = written.map_err(|failure| {
        if piped {
            Stop::Failed(failure)
        } else {
            Stop::from(failure)
        }
    })?;
    if interrupt::requested() {
        return Err(Stop::Interrupted);
    }
    if summary.left_over > 0 && command.warnings {
        eprintln!(
            "coreav ffmpeg: warning: the last {} bytes of the input are not a whole frame and are left out",
            summary.left_over
        );
    }
    Ok(document(video, summary))
}

fn write_files(
    command: &Command,
    files: PngFiles,
    request: &transcode::Request,
) -> Result<serde_json::Value, Stop> {
    let armed = interrupt::arm();
    let _armed = armed.map_err(|error| WriteFailure::Rejected(Failure::io(error)))?;
    let written = encode_files(command, files, request);
    if matches!(written, Err(Stop::Refused(_))) && interrupt::requested() {
        return Err(Stop::Interrupted);
    }
    written
}

fn encode_files(
    command: &Command,
    files: PngFiles,
    request: &transcode::Request,
) -> Result<serde_json::Value, Stop> {
    let mut frames = Frames::find(command, files)?;
    let first = frames
        .open()?
        .ok_or_else(|| Refusal::not_native("a PNG file that is gone"))?;
    if first.picture.height() < LEAST_ROWS {
        return Err(Refusal::not_native("PNG files of less than 12 rows").into());
    }
    let video = RawVideo {
        width: first.picture.width(),
        height: first.picture.height(),
        rate: rate(files.rate),
        aspect: first.square.then_some((1, 1)),
    };
    transcode::check_raw(request, video)?;
    let place = Place::new(command)?;
    let samples = packed(first)?;
    let written = place.encode(request, video, samples, &mut frames);
    if let Some(refusal) = frames.refused {
        return Err(refusal.into());
    }
    let summary = written?;
    if interrupt::requested() {
        return Err(Stop::Interrupted);
    }
    Ok(document(video, summary))
}

fn rate((num, den): (u32, u32)) -> FrameRate {
    FrameRate { num, den }
}

fn document(video: RawVideo, summary: RawSummary) -> serde_json::Value {
    serde_json::json!({
        "frames": summary.frames,
        "encoder": summary.encoder,
        "width": video.width,
        "height": video.height,
        "bytes": summary.bytes_written,
    })
}

/// Where the output goes, checked before the frames are encoded.
struct Place<'a> {
    this: PathBuf,
    path: &'a Path,
    placement: output::Placement,
}

impl<'a> Place<'a> {
    fn new(command: &'a Command) -> Result<Self, Stop> {
        let this = std::env::current_exe()
            .map_err(|_| Refusal::not_native("encoding without the path of the running program"))?;
        let path = Path::new(&command.output);
        let placement = super::check_output(command, path)?;
        Ok(Self {
            this,
            path,
            placement,
        })
    }

    fn encode(
        self,
        request: &transcode::Request,
        video: RawVideo,
        first: Vec<u8>,
        input: &mut dyn Read,
    ) -> Result<RawSummary, WriteFailure> {
        output::to_file(self.path, self.placement, |out| {
            transcode::make_raw(request, &self.this, video, first, input, self.path, out)
        })
    }
}

/// The samples of numbered PNG files, one after the other.
struct Frames {
    pattern: Pattern,
    number: u32,
    /// The last number, settled before the first file is read.
    last: u32,
    size: Option<(u32, u32)>,
    samples: std::io::Cursor<Vec<u8>>,
    /// Why a file ended the reading with an error.
    refused: Option<Refusal>,
}

impl Frames {
    /// Finds the first and the last file. As in FFmpeg, files that appear
    /// later don't count.
    fn find(command: &Command, files: PngFiles) -> Result<Self, Refusal> {
        let named = Path::new(&command.input).file_name();
        let pattern = named
            .is_some_and(|name| name.to_string_lossy().contains('%'))
            .then(|| Pattern::parse(&command.input))
            .flatten()
            .filter(|_| std::fs::symlink_metadata(&command.input).is_err())
            .ok_or_else(|| Refusal::not_native("PNG input without a number in its file name"))?;
        let mut frames = Self {
            pattern,
            number: files.start,
            last: files.start,
            size: None,
            samples: std::io::Cursor::default(),
            refused: None,
        };
        for number in (files.start..).take(FIRST_NUMBERS) {
            if frames.exists(number) {
                frames.number = number;
                frames.last = (number..)
                    .take_while(|number| frames.exists(*number))
                    .last()
                    .unwrap_or(number);
                return Ok(frames);
            }
        }
        Err(Refusal::not_native(
            "numbered PNG files of which none exists",
        ))
    }

    fn path(&self, number: u32) -> String {
        self.pattern.name(number as usize)
    }

    fn exists(&self, number: u32) -> bool {
        std::fs::metadata(self.path(number)).is_ok()
    }

    /// The next file, or nothing after the last one or when it is gone.
    fn open(&mut self) -> Result<Option<PngImage>, Refusal> {
        if self.number > self.last {
            return Ok(None);
        }
        let path = self.path(self.number);
        let found = match std::fs::metadata(&path) {
            Ok(found) => found,
            Err(error) if error.kind() == ErrorKind::NotFound => return Ok(None),
            Err(_) => return Err(Refusal::not_native("a PNG file that cannot be read")),
        };
        if !found.is_file() || found.len() > MAX_PNG {
            return Err(Refusal::not_native(
                "a PNG file that is not a regular file of up to 512 MiB",
            ));
        }
        let bytes = std::fs::read(&path)
            .map_err(|_| Refusal::not_native("a PNG file that cannot be read"))?;
        let image = coreav_thumbnail::decode_png(&bytes, MAX_PNG).map_err(Refusal::not_native)?;
        let size = (image.picture.width(), image.picture.height());
        if *self.size.get_or_insert(size) != size {
            return Err(Refusal::not_native("PNG files of different sizes"));
        }
        self.number = self.number.saturating_add(1);
        Ok(Some(image))
    }
}

impl Read for Frames {
    fn read(&mut self, buffer: &mut [u8]) -> std::io::Result<usize> {
        let count = self.samples.read(buffer)?;
        if count > 0 || buffer.is_empty() {
            return Ok(count);
        }
        if interrupt::requested() {
            return Ok(0);
        }
        let next = self.open().and_then(|image| image.map(packed).transpose());
        match next {
            Ok(Some(samples)) => self.samples = std::io::Cursor::new(samples),
            Ok(None) => return Ok(0),
            Err(_) if interrupt::requested() => return Ok(0),
            Err(refusal) => {
                self.refused = Some(refusal);
                return Err(ErrorKind::InvalidData.into());
            }
        }
        self.samples.read(buffer)
    }
}

fn packed(image: PngImage) -> Result<Vec<u8>, Refusal> {
    let mut samples = Vec::with_capacity(image.picture.packed_len());
    image
        .picture
        .write_packed(&mut samples)
        .map_err(|_| Refusal::not_native("a PNG file whose samples cannot be read"))?;
    Ok(samples)
}

/// How long a read waits before it says that nothing has come yet.
#[cfg(unix)]
const WAIT: rustix::event::Timespec = rustix::event::Timespec {
    tv_sec: 0,
    tv_nsec: 100_000_000,
};

/// An input that ends at the first signal ([`interrupt`]). A read fails with
/// `WouldBlock` when nothing comes for [`WAIT`].
struct Live(File);

impl Read for Live {
    fn read(&mut self, buffer: &mut [u8]) -> std::io::Result<usize> {
        #[cfg(unix)]
        {
            use rustix::event::{PollFd, PollFlags, poll};
            let mut ready = [PollFd::new(&self.0, PollFlags::IN)];
            match poll(&mut ready, Some(&WAIT)) {
                Ok(0) if !interrupt::requested() => {
                    return Err(std::io::ErrorKind::WouldBlock.into());
                }
                Ok(_) => {}
                // Also EINTR: the signal may not be recorded yet.
                Err(errno) => return Err(errno.into()),
            }
        }
        if interrupt::requested() {
            return Ok(0);
        }
        self.0.read(buffer)
    }
}

/// Standard input without the buffer of [`std::io::stdin`], whose content a
/// poll does not see.
#[cfg(unix)]
fn standard_input() -> std::io::Result<File> {
    use std::os::fd::AsFd;
    std::io::stdin()
        .as_fd()
        .try_clone_to_owned()
        .map(File::from)
}

#[cfg(windows)]
fn standard_input() -> std::io::Result<File> {
    use std::os::windows::io::AsHandle;
    std::io::stdin()
        .as_handle()
        .try_clone_to_owned()
        .map(File::from)
}
