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
    let copied = |stream: &Stream| {
        stream
            .disposition
            .iter()
            .all(|(name, set)| *set == Value::Int(0) || *name == "default")
    };
    let streams = match output {
        [(video, stream)] if stream.kind == StreamKind::Video => Some((*video, None)),
        [(video, stream), (audio, sound)]
            if stream.kind == StreamKind::Video && sound.kind == StreamKind::Audio =>
        {
            Some((*video, Some(*audio)))
        }
        _ => None,
    };
    let Some((video, audio)) = streams.filter(|_| output.iter().all(|(_, s)| copied(s))) else {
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
    let named = ["title", "service_name", "service_provider"];
    if report
        .format_tags
        .iter()
        .any(|(name, _)| named.contains(&name.to_ascii_lowercase().as_str()))
    {
        return Err(Refusal::not_native("MPEG-TS with a title"));
    }
    Ok(Job::Mpegts(Streams {
        video,
        audio,
        repeats_sets: command.annexb_filter,
    }))
}

pub(super) fn write(command: &Command, streams: Streams) -> Result<serde_json::Value, Stop> {
    let path = Path::new(&command.output);
    let placement = super::check_output(command, path)?;
    let source = FileSource::open(Path::new(&command.input)).map_err(WriteFailure::from)?;
    let mut refused = None;
    let written = output::to_file(path, placement, |out| {
        ts_output::copy(source, streams, &Limits::default(), out).map_err(|error| {
            if !matches!(
                error,
                ExtractError::Source(coreav_isobmff::Error::Io(_)) | ExtractError::Write(_)
            ) {
                refused = Some(error.to_string());
            }
            WriteFailure::from(error)
        })
    });
    match (written, refused) {
        (Err(_), Some(reason)) => Err(Stop::Refused(Refusal::NotNative(NotNative::property(
            "an unqualified MPEG-TS copy source",
            format!("not supported by coreav ffmpeg: {reason}"),
        )))),
        (written, _) => {
            written?;
            Ok(serde_json::Value::Null)
        }
    }
}
