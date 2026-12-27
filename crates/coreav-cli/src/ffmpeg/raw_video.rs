//! Raw `rgb24` frames from a pipe or a file, encoded with `libx264`
//! (`docs/design/transcode.md`, "Raw RGB input").

use std::io::Read;
use std::path::Path;
use std::time::Duration;

use coreav_transcode::encoder::FrameRate;
use coreav_transcode::{RawVideo, read_frame};

use super::args::{self, Codec, Command, Encoding, FrameOptions, MapMetadata, Muxer, Spec};
use super::{Refusal, Stop, TranscodeJob, encode};
use crate::error::Failure;
use crate::fallback::NotNative;
use crate::ffprobe::args::Kind2;
use crate::output::{self, WriteFailure};
use crate::strict_safe::StrictSafe;
use crate::transcode;

/// A pipe can stay open far longer than a file takes to encode, and what was
/// read from it cannot be handed to FFmpeg.
const LIMIT: Duration = Duration::from_secs(7 * 24 * 3_600);

/// Refuses what the encode of raw frames does not take.
fn admit(command: &Command) -> Result<(), Refusal> {
    let video = |spec: &Spec| {
        matches!(
            spec,
            Spec::All | Spec::Index(0) | Spec::Kind(Kind2::Video, None | Some(0))
        )
    };
    if command.muxer != Muxer::Mp4 || command.hls.is_some() || args::stdout(&command.output) {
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
    let times = [
        command.input_seek,
        command.input_duration,
        command.input_until,
        command.seek,
        command.duration,
        command.until,
    ];
    let encoding = Encoding {
        crf: None,
        bitrate: None,
        preset: None,
        gop: None,
        profile: None,
        level: None,
        threads: None,
        pixel_format: None,
        ..command.encoding.clone()
    };
    if !command.more_inputs.is_empty()
        || times.iter().any(Option::is_some)
        || encoding != Encoding::default()
        || command.frames != FrameOptions::default()
        || !command.maps.is_empty()
        || command.map_metadata != MapMetadata::Default
        || command.sample_rate.is_some()
        || command.channels.is_some()
        || command.no_video
        || command.realtime
        || command.experimental
        || command.aac_filter
        || command.annexb_filter
    {
        return Err(Refusal::not_native(
            "raw video input with mapping, seeking, a limit, filters or audio options",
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
        flv_tags: None,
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
    let mut input: Box<dyn Read> = if piped {
        Box::new(std::io::stdin().lock())
    } else {
        Box::new(std::fs::File::open(&command.input).map_err(read)?)
    };
    let mut first = vec![0; video.frame_bytes().unwrap_or_default()];
    let size = read_frame(input.as_mut(), &mut first).map_err(read)?;
    if size < first.len() {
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
        transcode::make_raw(&request, &this, video, first, input.as_mut(), path, out)
    });
    let summary = written.map_err(|failure| {
        if piped {
            Stop::Failed(failure)
        } else {
            Stop::from(failure)
        }
    })?;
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
