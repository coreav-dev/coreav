use super::args::{AudioEncoder, Command, Encoding, MapMetadata, Muxer};
use super::{Job, Refusal};
use crate::ffprobe::{Report, Stream, StreamKind};
use coreav_isobmff_write::mkv_output::SourceChapter;
#[cfg(feature = "transcode")]
use coreav_transcode::audio::Mp4Tags;

pub(super) fn plan(
    command: &Command,
    report: &Report,
    output: &[(usize, &Stream)],
    encoded: &[(usize, AudioEncoder)],
    trims: bool,
) -> Result<Job, Refusal> {
    let ([(index, stream)], [(chosen, encoder)]) = (output, encoded) else {
        return Err(Refusal::not_native(match encoded.first().map(|(_, e)| e) {
            Some(AudioEncoder::Libopus) => {
                "encoding audio with libopus without encoding the video with libx264"
            }
            Some(AudioEncoder::Libmp3lame) => {
                "encoding other than one selected audio stream with libmp3lame"
            }
            _ => "encoding audio with aac without encoding the video with libx264",
        }));
    };
    if index != chosen || stream.kind != StreamKind::Audio {
        return Err(Refusal::not_native(
            "encoding a non-audio stream with an audio encoder",
        ));
    }
    if trims {
        return Err(Refusal::not_native("seeking or trimming while encoding"));
    }
    if command.muxer != Muxer::Mp3
        && super::delay(report, stream).is_some()
        && !super::start_known(report)
    {
        return Err(Refusal::not_native(
            "an audio-only encode of a delayed stream beside one whose start is unknown",
        ));
    }
    if !matches!(
        (command.muxer, encoder),
        (Muxer::Mp4, AudioEncoder::Aac | AudioEncoder::Libopus)
            | (Muxer::Ipod, AudioEncoder::Aac)
            | (Muxer::Mp3 | Muxer::Mp4, AudioEncoder::Libmp3lame)
            | (
                Muxer::Ogg | Muxer::Opus | Muxer::Matroska | Muxer::MatroskaAudio | Muxer::Webm,
                AudioEncoder::Libopus
            )
    ) {
        return Err(Refusal::not_native(
            "the selected audio encoder in this output container",
        ));
    }
    let mut options = command.encoding.clone();
    options.audio_bitrate = None;
    if *encoder == AudioEncoder::Libopus {
        options.opus.clear();
    }
    if *encoder == AudioEncoder::Libmp3lame {
        options.audio_quality = None;
        options.video_quality = false;
    }
    if options != Encoding::default() {
        return Err(Refusal::not_native(
            "video encoder options on an audio-only encode",
        ));
    }
    let has_chapters = matches!(command.muxer, Muxer::Mp3 | Muxer::Mp4 | Muxer::Ipod);
    if !has_chapters && !report.chapters.is_empty() {
        return Err(Refusal::not_native(
            "chapters on an audio-only encode other than MP3, MP4 or M4A",
        ));
    }
    super::whole_chapters(std::slice::from_ref(report))?;
    super::audio_kept_late(command, std::slice::from_ref(report))?;
    if matches!(command.map_metadata, MapMetadata::Stream(_)) {
        return Err(Refusal::not_native(
            "metadata from a selected stream on an audio-only encode",
        ));
    }
    // Ogg has no place for a disposition, and takes every tag.
    if command.muxer != Muxer::Mp3 && !command.muxer.ogg() && super::has_disposition(report, stream)
    {
        return Err(Refusal::not_native(
            "source dispositions on an audio-only encode",
        ));
    }
    let unpreserved = match command.muxer {
        Muxer::Mp3 | Muxer::Ogg | Muxer::Opus => false,
        _ if command.muxer.matroska().is_some() => {
            report.tags_incomplete || has_tag_languages(report, stream)
        }
        _ => cut_handler_name(report, stream),
    };
    if command.map_metadata == MapMetadata::Default && unpreserved {
        return Err(Refusal::not_native(
            "source metadata on an audio-only encode",
        ));
    }
    let mask = super::speaker_mask(report, *index);
    super::audio_source(*encoder, stream, mask, command.channels)?;
    if command.muxer == Muxer::Mp4 && *encoder == AudioEncoder::Libmp3lame {
        super::mp3_in_mp4(stream)?;
    }
    Ok(Job::AudioEncode {
        stream: *index,
        encoder: *encoder,
        chapters: super::source_chapters(report, super::copy_origin(report))
            .map(|chapter| match command.map_metadata {
                MapMetadata::Strip => SourceChapter {
                    tags: Vec::new(),
                    shared_tags: None,
                    ..chapter
                },
                _ => chapter,
            })
            .collect(),
    })
}

/// Whether a tag may need a language of its own in Matroska, where FFmpeg
/// turns the end of a name such as `title-eng` into one, or the stream's
/// language is not the three letters the writer takes.
fn has_tag_languages(report: &Report, stream: &Stream) -> bool {
    let suffixed = |(key, _): &(String, String)| {
        key.rsplit_once('-').is_some_and(|(_, end)| {
            matches!(end.len(), 2 | 3) && end.bytes().all(|b| b.is_ascii_alphabetic())
        })
    };
    report.format_tags.iter().chain(&stream.tags).any(suffixed)
        || stream.tags.iter().any(|(key, value)| {
            key.eq_ignore_ascii_case("language")
                && (value.len() != 3 || !value.bytes().all(|b| b.is_ascii_lowercase()))
        })
}

/// What the MP4 output of an encode of `stream` says of the source: the tags
/// of the file given, those of the stream, and its language.
pub(super) fn mp4_tags(
    report: &Report,
    stream: usize,
    file: &[(String, String)],
    room: u64,
) -> (coreav_isobmff_write::AudioTags, [u8; 3]) {
    let own = report.streams.get(stream).map(|stream| &stream.tags);
    let mut own = own.cloned().unwrap_or_default();
    let iso = report.iso_names_supported.is_some();
    // FFmpeg reads the name of an MP4 track as `name`, writes that of a
    // `title`, and so loses it.
    if iso && !own.iter().any(|(key, _)| key.eq_ignore_ascii_case("title")) {
        let name = report.iso_track_names.get(stream).cloned().flatten();
        own.extend(name.map(|name| ("title".to_owned(), name)));
    }
    let language = own
        .iter()
        .find(|(key, _)| key.eq_ignore_ascii_case("language"))
        .map_or("und", |(_, language)| language);
    let stated = <[u8; 3]>::try_from(language.as_bytes()).ok();
    let language = stated
        .filter(|code| iso && code.iter().all(u8::is_ascii_lowercase))
        .unwrap_or_else(|| coreav_isobmff_write::mp4_language(language));
    let tags = coreav_isobmff_write::AudioTags::new(file, &own, &report.replaced_texts, room);
    (tags, language)
}

/// Whether the source may have tags that MP4 output of `stream` alone holds
/// and that were not read.
pub(super) fn tags_unread(report: &Report, stream: usize) -> bool {
    if report.iso_names_supported.is_none() {
        return report.tags_incomplete;
    }
    let own = report.iso_track_tags_unread.get(stream);
    report.iso_tags_unread || own.is_some_and(|unread| *unread)
}

/// Whether the reader may have cut the name of an MP4 track's handler.
pub(super) fn cut_handler_name(report: &Report, stream: &Stream) -> bool {
    report.iso_names_supported.is_some()
        && stream.tags.iter().any(|(key, name)| {
            key == "handler_name" && name.len() >= coreav_isobmff::MAX_HANDLER_NAME
        })
}

/// Whether the file has other tags than those that every MP4 file states. In
/// Matroska their names are in upper case.
#[cfg(feature = "transcode")]
pub(super) fn has_file_tags(report: &Report) -> bool {
    report.format_tags.iter().any(|(key, _)| {
        !matches!(
            key.to_ascii_lowercase().as_str(),
            "major_brand" | "minor_version" | "compatible_brands" | "encoder"
        )
    })
}

/// The `-b:a` of the command, in bits a second.
#[cfg(feature = "transcode")]
pub(super) fn bitrate(command: &Command) -> Result<Option<u32>, Refusal> {
    let Some(text) = command.encoding.audio_bitrate.as_deref() else {
        return Ok(None);
    };
    super::encode::bits(text)
        .and_then(|n| u32::try_from(n).ok())
        .map(Some)
        .ok_or_else(|| {
            Refusal::NotNative(crate::fallback::NotNative::option(
                "-b:a",
                Some(text),
                "an audio bit rate outside the native unsigned integer and SI-suffix syntax",
            ))
        })
}

/// The program that encodes AAC.
#[cfg(feature = "transcode")]
pub(super) fn aac_program() -> Result<std::path::PathBuf, Refusal> {
    use coreav_transcode::encoder::{EncoderChoice, find_encoder};
    find_encoder(EncoderChoice::Ffmpeg, None, None)
        .map(|program| program.path().to_path_buf())
        .ok_or_else(|| {
            Refusal::NotNative(super::NotNative::property(
                "no ffmpeg program for AAC audio",
                "no ffmpeg program for AAC audio: install FFmpeg with its built-in aac encoder",
            ))
        })
}

#[cfg(feature = "transcode")]
pub(super) fn write(
    command: &Command,
    report: &Report,
    stream: usize,
    encoder: AudioEncoder,
    chapters: &[SourceChapter],
    strict_safe: crate::strict_safe::StrictSafe,
) -> Result<serde_json::Value, super::Stop> {
    use crate::error::Failure;
    use crate::output::{self, Placement, WriteFailure};
    use coreav_isobmff::{BufferedSource, FileSource, FourCc};
    use coreav_isobmff_write::ExtractError;
    use coreav_isobmff_write::mux::FileType;
    use coreav_mkv::write::describes_encoding;
    use coreav_transcode::audio::{self, AudioPlacement, Encode};
    use coreav_transcode::encoder::{EncoderChoice, find_encoder};
    use coreav_worker::{EXEC_ARG, ExecLauncher, WorkerCommand};
    use std::io::Write as _;
    use std::path::Path;

    super::encode::authorize_audio(encoder, strict_safe)?;
    let this = std::env::current_exe()
        .map_err(|_| Refusal::not_native("encoding without the path of the running program"))?;
    let bitrate = bitrate(command)?;
    let opus = coreav_transcode::OpusAudio {
        stream: Some(stream),
        bitrate,
        options: match (encoder, report.streams.get(stream)) {
            (AudioEncoder::Libopus, Some(source)) => super::encode::opus_options(command, source)?,
            _ => coreav_transcode::audio::OpusOptions::default(),
        },
        program: this.clone(),
    };
    let aac = coreav_transcode::AacAudio {
        stream: Some(stream),
        bitrate,
        #[cfg(feature = "input-capture")]
        input_capture: None,
    };
    let mp3 = coreav_transcode::mp3::Mp3Audio {
        stream: Some(stream),
        mode: super::encode::mp3_mode(command.encoding.audio_quality.as_deref(), bitrate)?,
    };
    let encode = match encoder {
        AudioEncoder::Libopus => Encode::Opus(&opus),
        AudioEncoder::Aac => Encode::Aac(&aac, aac_program()?),
        AudioEncoder::Libmp3lame => {
            let program = find_encoder(EncoderChoice::Ffmpeg, None, None).ok_or_else(|| {
                Refusal::NotNative(super::NotNative::property(
                    "no ffmpeg program for MP3 audio",
                    "no ffmpeg program for MP3 audio: install FFmpeg with libmp3lame",
                ))
            })?;
            Encode::Mp3(&mp3, program.path().to_path_buf())
        }
    };
    let input = Path::new(&command.input);
    let pipe = super::args::stdout(&command.output);
    let spool_beside;
    let path = if pipe {
        spool_beside = std::env::temp_dir().join("coreav-stdout");
        &spool_beside
    } else {
        Path::new(&command.output)
    };
    let placement = if pipe {
        Placement::Now { force: false }
    } else {
        super::check_output(command, path)?
    };
    let launcher = ExecLauncher {
        command: WorkerCommand {
            program: this,
            args: strict_safe.entry(EXEC_ARG),
        },
    };
    let start = report
        .streams
        .get(stream)
        .and_then(|audio| super::delay(report, audio));
    // What the source says of its own encoding is false for the output.
    let without = |tags: &[(String, String)], stale: fn(&str) -> bool| {
        let kept = tags.iter().filter(|(key, _)| !stale(key));
        kept.cloned().collect::<Vec<_>>()
    };
    let (stream_tags, file_tags) = match report.streams.get(stream) {
        _ if command.map_metadata == MapMetadata::Strip => Default::default(),
        Some(audio) => (
            without(&audio.tags, describes_encoding),
            without(&report.format_tags, |key| {
                // The writers replace the file's `encoder`, in its place.
                describes_encoding(key) && !key.eq_ignore_ascii_case("encoder")
            }),
        ),
        None => Default::default(),
    };
    let tags = audio::SourceTags {
        stream: &stream_tags,
        file: &file_tags,
        replaced: &report.replaced_texts,
    };
    let time = super::encode_limit()?;
    let run = |out: &mut dyn std::io::Write| {
        let source = BufferedSource::new(FileSource::open(input).map_err(WriteFailure::from)?);
        let mut limits = coreav_audio::Limits::default();
        limits.matroska.max_large_tag_bytes = crate::ffprobe::LARGE_TAG_BYTES;
        let encoded = audio::encode(
            source,
            &encode,
            start.map_or(AudioPlacement::Source { origin_ns: 0 }, AudioPlacement::At),
            audio::Timing {
                gaps: if command.muxer.ogg() {
                    coreav_audio::Gaps::Fill
                } else if command.muxer == Muxer::Mp3 {
                    coreav_audio::Gaps::Join
                } else {
                    coreav_audio::Gaps::Report
                },
                two_packets_if_late: command.muxer.ogg(),
                two_packets_if_padded: command.muxer.matroska().is_some(),
            },
            &limits,
            Some(&launcher),
            &time,
            path,
            coreav_transcode::pipeline::MAX_SPOOL_BYTES,
        )
        .map_err(crate::transcode::failure)?;
        if command.muxer == Muxer::Mp3 {
            encoded
                .write_mp3(tags, chapters, &time, out)
                .map(|replaced| command.replaced_texts.set(replaced))
                .map_err(crate::transcode::failure)?;
            return Ok(serde_json::Value::Null);
        }
        let matroska = command.muxer.matroska();
        if matroska.is_some() || command.muxer.ogg() {
            let source = report.streams.get(stream);
            match matroska {
                Some(doc_type) => encoded.write_matroska(
                    doc_type,
                    source.is_some_and(super::is_default),
                    tags,
                    &time,
                    out,
                ),
                None => encoded.write_ogg(tags, &time, out),
            }
            .map(|replaced| command.replaced_texts.set(replaced))
            .map_err(|error| match error {
                coreav_transcode::Error::Remux(ExtractError::Write(kind)) if pipe => {
                    WriteFailure::Rejected(Failure::Io(kind))
                }
                error => crate::transcode::failure(error),
            })?;
            return Ok(serde_json::Value::Null);
        }
        let file_type = if command.muxer == Muxer::Ipod {
            FileType {
                major: FourCc(*b"M4A "),
                minor: 512,
                compatible: vec![FourCc(*b"M4A "), FourCc(*b"isom"), FourCc(*b"iso2")],
            }
        } else {
            FileType {
                major: FourCc(*b"isom"),
                minor: 512,
                compatible: vec![FourCc(*b"isom"), FourCc(*b"iso2"), FourCc(*b"mp41")],
            }
        };
        let tags = match command.map_metadata {
            MapMetadata::Strip => Mp4Tags {
                language: *b"und",
                ..Mp4Tags::default()
            },
            _ => {
                let room = limits.isobmff.max_retained_bytes;
                let (tags, language) = mp4_tags(report, stream, &file_tags, room);
                Mp4Tags { tags, language }
            }
        };
        let incomplete =
            tags_unread(report, stream) && command.map_metadata == MapMetadata::Default;
        let left_out = tags.tags.left_out;
        encoded
            .write_mp4(
                file_type,
                chapters
                    .iter()
                    .map(|chapter| super::mp4_chapter(chapter, &report.replaced_texts))
                    .collect(),
                tags,
                &limits.isobmff,
                &time,
                out,
            )
            .map(|replaced| command.replaced_texts.set(replaced))
            .map_err(crate::transcode::failure)?;
        super::warn_of_missing_tags(command, incomplete, left_out);
        Ok(serde_json::Value::Null)
    };
    if pipe {
        let mut out = coreav_transcode::progress::Piped {
            out: output::media_stdout(),
            limit: time.clone(),
        };
        run(&mut out).and_then(|value| {
            out.flush()
                .map_err(|e| WriteFailure::Rejected(Failure::io(e)))?;
            Ok(value)
        })
    } else {
        output::to_file(path, placement, run)
    }
    .map_err(|failure| super::encode::failed(failure, Some(encoder)))
}

#[cfg(all(test, feature = "transcode"))]
mod tests {
    use super::*;
    use crate::ffmpeg::{Stop, args};
    use crate::strict_safe::StrictSafe;

    #[test]
    fn resolved_external_encoders_are_refused_before_discovery() {
        let report = Report::default();
        for (name, output, encoder) in [
            ("AAC", "out.m4a", AudioEncoder::Aac),
            ("MP3", "out.mp3", AudioEncoder::Libmp3lame),
        ] {
            let command =
                args::parse(&["-i", "missing.mp4", "-vn", output].map(String::from)).unwrap();
            let Err(Stop::Refused(Refusal::NotNative(refusal))) =
                write(&command, &report, 0, encoder, &[], StrictSafe::new(true))
            else {
                panic!("{name}: resolved external encoder was not refused");
            };
            assert!(
                refusal
                    .message
                    .contains(&format!("cannot encode {name} audio")),
                "{name}: {}",
                refusal.message
            );
        }
    }
}
