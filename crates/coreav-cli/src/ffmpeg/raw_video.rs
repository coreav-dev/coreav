//! Raw `rgb24` frames from a pipe or a file, encoded with `libx264`
//! (`docs/design/transcode.md`, "Raw RGB input").

use std::fs::File;
use std::io::Read;
use std::path::Path;
use std::time::Duration;

use coreav_transcode::encoder::FrameRate;
use coreav_transcode::{RawVideo, read_frame};

use super::args::{self, Codec, Command, Muxer, Spec};
use super::{Refusal, Stop, TranscodeJob, encode};
use crate::error::Failure;
use crate::fallback::NotNative;
use crate::ffprobe::args::Kind2;
use crate::interrupt;
use crate::output::{self, WriteFailure};
use crate::strict_safe::StrictSafe;
use crate::transcode;

/// A pipe can stay open far longer than a file takes to encode, and what was
/// read from it cannot be handed to FFmpeg.
const LIMIT: Duration = Duration::from_secs(7 * 24 * 3_600);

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
        return Err(Refusal::not_native("raw video input beside another input"));
    }
    if command.muxer != Muxer::Mp4 || command.hls.is_some() {
        return Err(Refusal::not_native(
            "raw video input with other than an MP4 output",
        ));
    }
    if !command
        .codecs
        .iter()
        .all(|(spec, codec)| *codec == Codec::Libx264 && video(spec))
    {
        return Err(Refusal::not_native(
            "raw video input with another codec than libx264",
        ));
    }
    if command.encoding.pixel_format.as_deref() != Some("yuv420p") {
        return Err(Refusal::not_native(
            "raw rgb24 input without -pix_fmt yuv420p after it (ffmpeg would encode 4:4:4)",
        ));
    }
    Ok(())
}

/// Encodes the frames of the command's input. Everything that can be refused
/// is, before the first byte of a pipe is read.
pub(super) fn write(
    command: &Command,
    video: args::RawVideo,
    strict_safe: StrictSafe,
) -> Result<serde_json::Value, Stop> {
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
        matroska_tags: None,
        pace: None,
    };
    let encoder = encode::encoder(&job, strict_safe)?;
    let request = transcode::Request {
        timeout: LIMIT.as_secs(),
        ..encode::request(command, &job, encoder, strict_safe)?
    };
    let video = RawVideo {
        width: video.width,
        height: video.height,
        rate: FrameRate {
            num: video.rate.0,
            den: video.rate.1,
        },
    };
    transcode::check_raw(&request, video)?;
    let this = std::env::current_exe()
        .map_err(|_| Refusal::not_native("encoding without the path of the running program"))?;
    let piped = args::stdin(&command.input);
    if !piped && !std::fs::metadata(&command.input).is_ok_and(|found| found.is_file()) {
        return Err(Refusal::not_native("an input that is not a regular file").into());
    }
    let path = Path::new(&command.output);
    let placement = super::check_output(command, path)?;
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
    let written = output::to_file(path, placement, |out| {
        transcode::make_raw(&request, &this, video, first, &mut input, path, out)
    });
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
    Ok(serde_json::json!({
        "frames": summary.frames,
        "encoder": summary.encoder,
        "width": video.width,
        "height": video.height,
        "bytes": summary.bytes_written,
    }))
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
