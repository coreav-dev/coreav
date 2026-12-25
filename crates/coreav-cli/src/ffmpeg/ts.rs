use super::args::{Codec, Command};
use super::{Container, Job, Refusal, Stop};
use crate::fallback::NotNative;
use crate::ffprobe::model::Value;
use crate::ffprobe::{Report, Stream, StreamKind};
use crate::output::{self, WriteFailure};
use coreav_isobmff::{FileSource, Limits};
use coreav_isobmff_write::ExtractError;
use coreav_isobmff_write::ts_output::{self, Streams};
use std::path::Path;

pub(super) fn plan(
    command: &Command,
    report: &Report,
    output: &[(usize, &Stream)],
    codecs: &[Option<Codec>],
    container: Container,
    concat: bool,
    trims: bool,
) -> Result<Job, Refusal> {
    let streams = match output {
        [(video, stream)] if stream.kind == StreamKind::Video => Some((*video, None)),
        [(video, stream), (audio, sound)]
            if stream.kind == StreamKind::Video && sound.kind == StreamKind::Audio =>
        {
            Some((*video, Some(*audio)))
        }
        _ => None,
    };
    let Some((video, audio)) = streams else {
        return Err(Refusal::not_native(
            "MPEG-TS other than one video and at most one audio stream after it",
        ));
    };
    if container != Container::Isobmff
        || Path::new(&command.output)
            .extension()
            .is_some_and(|extension| extension.eq_ignore_ascii_case("m2ts"))
        || concat
        || trims
        || !command.more_inputs.is_empty()
        || codecs.iter().any(|codec| *codec != Some(Codec::Copy))
    {
        return Err(Refusal::not_native(
            "MPEG-TS other than a whole copy of one MP4 file",
        ));
    }
    describes_nothing(report, output)?;
    Ok(Job::Mpegts(Streams {
        video,
        audio,
        repeats_sets: command.annexb_filter,
    }))
}

/// Checks that nothing in `report` changes what a transport stream says of
/// itself or its streams, but for the language of the audio.
pub(super) fn describes_nothing(
    report: &Report,
    output: &[(usize, &Stream)],
) -> Result<(), Refusal> {
    let marked = |stream: &Stream| {
        let mut marks = stream.disposition.iter();
        marks.any(|(name, set)| *set != Value::Int(0) && *name != "default")
    };
    if output.iter().any(|(_, stream)| marked(stream)) {
        return Err(Refusal::not_native("MPEG-TS with a disposition"));
    }
    let named = ["title", "service_name", "service_provider"];
    if report
        .format_tags
        .iter()
        .any(|(name, _)| named.contains(&name.to_ascii_lowercase().as_str()))
    {
        return Err(Refusal::not_native("MPEG-TS with a title"));
    }
    Ok(())
}

/// The failure of a copy, as a refusal unless reading or writing failed.
pub(super) fn stopped(error: ExtractError) -> Stop {
    if matches!(
        error,
        ExtractError::Source(coreav_isobmff::Error::Io(_)) | ExtractError::Write(_)
    ) {
        return WriteFailure::from(error).into();
    }
    Stop::Refused(Refusal::NotNative(NotNative::property(
        "an unqualified MPEG-TS copy source",
        format!("not supported by coreav ffmpeg: {error}"),
    )))
}

pub(super) fn write(command: &Command, streams: Streams) -> Result<serde_json::Value, Stop> {
    let path = Path::new(&command.output);
    let placement = super::check_output(command, path)?;
    let source = FileSource::open(Path::new(&command.input)).map_err(WriteFailure::from)?;
    let mut stop = None;
    let written = output::to_file(path, placement, |out| {
        ts_output::copy(source, streams, &Limits::default(), out).map_err(|error| {
            stop = Some(stopped(error.clone()));
            WriteFailure::from(error)
        })
    });
    match written {
        Ok(()) => Ok(serde_json::Value::Null),
        Err(failure) => Err(stop.unwrap_or_else(|| failure.into())),
    }
}
