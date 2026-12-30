use super::args::{Codec, Command};
use super::{Container, Job, Refusal, Stop};
use crate::fallback::NotNative;
use crate::ffprobe::model::Value;
use crate::ffprobe::{Report, Stream, StreamKind};
use crate::output::{self, WriteFailure};
use coreav_isobmff::{FileSource, Limits};
use coreav_isobmff_write::ExtractError;
use coreav_isobmff_write::ts_output::{self, AudioType, Service, Streams};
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
    let service = service(report)?;
    let marked = |role: &str| {
        let sounds = output.iter().filter(|(index, _)| Some(*index) == audio);
        let mut marks = sounds.flat_map(|(_, stream)| &stream.disposition);
        marks.any(|(name, set)| *name == role && *set != Value::Int(0))
    };
    let audio_type = if marked("hearing_impaired") {
        AudioType::HearingImpaired
    } else if marked("visual_impaired") {
        AudioType::VisualImpaired
    } else {
        AudioType::Undefined
    };
    let streams = Streams {
        video,
        audio,
        repeats_sets: command.annexb_filter,
        audio_type,
    };
    Ok(Job::Mpegts(streams, service))
}

/// What a transport stream says of itself, from the tags in `report`.
pub(super) fn service(report: &Report) -> Result<Service, Refusal> {
    let tag = |wanted: &str| {
        let mut tags = report.format_tags.iter();
        let found = tags.find(|(name, _)| name.eq_ignore_ascii_case(wanted));
        found.map(|(_, value)| value.as_str())
    };
    let name = tag("service_name").or_else(|| tag("title"));
    let provider = tag("service_provider");
    // The report has this character where the text is not UTF-8. FFmpeg writes
    // the bytes of the file.
    if [name, provider]
        .iter()
        .flatten()
        .any(|text| text.contains('\u{fffd}'))
    {
        return Err(Refusal::not_native(
            "MPEG-TS with a title or provider that may not be UTF-8",
        ));
    }
    Service::new(provider, name).ok_or_else(|| {
        Refusal::not_native("MPEG-TS with a title or provider that a service cannot have")
    })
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

pub(super) fn write(
    command: &Command,
    streams: Streams,
    service: &Service,
) -> Result<serde_json::Value, Stop> {
    let path = Path::new(&command.output);
    let placement = super::check_output(command, path)?;
    let source = FileSource::open(Path::new(&command.input)).map_err(WriteFailure::from)?;
    let mut stop = None;
    let written = output::to_file(path, placement, |out| {
        ts_output::copy(source, streams, service, &Limits::default(), out).map_err(|error| {
            stop = Some(stopped(error.clone()));
            WriteFailure::from(error)
        })
    });
    match written {
        Ok(()) => Ok(serde_json::Value::Null),
        Err(failure) => Err(stop.unwrap_or_else(|| failure.into())),
    }
}
