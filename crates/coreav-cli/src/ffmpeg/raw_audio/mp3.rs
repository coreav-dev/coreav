use super::super::args::{AudioEncoder, Codec, Command, Encoding};
use super::super::{Refusal, Stop, args, encode};
use super::{RawS16Format, SampleFrames, command_shape, effective_codec};
use crate::error::Failure;
use crate::output::{self, WriteFailure};
use crate::strict_safe::StrictSafe;
use coreav_isobmff_write::ExtractError;
use coreav_transcode::Error;
use coreav_transcode::audio::LiveMp3;
use coreav_transcode::encoder::{EncoderChoice, find_encoder};
use coreav_worker::{EXEC_ARG, ExecLauncher, WorkerCommand};
use std::io::Read;

/// Writes raw PCM as MP3 to standard output, each frame as soon as it is
/// encoded. Everything that can refuse the command comes before the first
/// read: a pipe cannot be read again for the fallback.
pub fn write(
    command: &Command,
    format: RawS16Format,
    strict_safe: StrictSafe,
) -> Result<serde_json::Value, Stop> {
    encode::authorize_audio(AudioEncoder::Libmp3lame, strict_safe)?;
    let mp3 = Codec::Audio(AudioEncoder::Libmp3lame);
    let mut others = command.clone();
    others.encoding = Encoding {
        audio_bitrate: None,
        audio_quality: None,
        video_quality: false,
        ..others.encoding
    };
    command_shape(&others)?;
    if command.no_audio || !command.maps.is_empty() || effective_codec(command, mp3) != mp3 {
        return Err(Refusal::not_native(
            "raw PCM to MP3 with stream mapping, disabled audio or another codec",
        )
        .into());
    }
    if command
        .sample_rate
        .is_some_and(|rate| rate != format.rate())
        || command
            .channels
            .is_some_and(|channels| channels != format.channels())
    {
        return Err(Refusal::not_native(
            "raw PCM to MP3 with a changed sample rate or channel count",
        )
        .into());
    }
    let mode = encode::mp3_mode(
        command.encoding.audio_quality.as_deref(),
        super::super::audio::bitrate(command)?,
    )?;
    let program = find_encoder(EncoderChoice::Ffmpeg, None, None)
        .ok_or_else(|| Refusal::not_native("no ffmpeg program for MP3 audio"))?;
    let this = std::env::current_exe()
        .map_err(|_| Refusal::not_native("encoding without the path of the running program"))?;
    let launcher = ExecLauncher {
        command: WorkerCommand {
            program: this,
            args: strict_safe.entry(EXEC_ARG),
        },
    };
    let failed = |error| Stop::Failed(WriteFailure::Rejected(Failure::io(error)));
    let input: Box<dyn Read> = if args::stdin(&command.input) {
        Box::new(crate::stdin::Stdin::lock())
    } else {
        if !std::fs::metadata(&command.input).map_err(failed)?.is_file() {
            return Err(
                Refusal::not_native("raw PCM to MP3 from another file than a regular one").into(),
            );
        }
        Box::new(std::fs::File::open(&command.input).map_err(failed)?)
    };
    let mut encoder = LiveMp3::start(
        format,
        mode,
        program.path(),
        Some(&launcher),
        super::super::ENCODE_LIMIT,
        Box::new(output::media_stdout()),
    )
    .map_err(|error| {
        encode::failed(
            crate::transcode::failure(error),
            Some(AudioEncoder::Libmp3lame),
        )
    })?;
    let mut input = SampleFrames::new(input, format);
    let mut empty = true;
    while let Some(samples) = input
        .next()
        .map_err(|error| Stop::Failed(super::audio_failure(error)))?
    {
        empty = false;
        encoder.write(samples).map_err(terminal)?;
    }
    encoder.finish().map_err(terminal)?;
    if empty && input.cut() {
        return Err(Stop::Failed(WriteFailure::from(
            coreav_audio::Error::Invalid("raw PCM input ends inside its first sample frame"),
        )));
    }
    Ok(serde_json::Value::Null)
}

/// A failure once the input has been read, which no fallback can replace.
fn terminal(error: Error) -> Stop {
    Stop::Failed(match error {
        Error::Remux(ExtractError::Write(kind)) => WriteFailure::Rejected(Failure::Io(kind)),
        error => crate::transcode::failure(error),
    })
}
