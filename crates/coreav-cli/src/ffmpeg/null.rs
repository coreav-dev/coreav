//! `-f null`: the selected streams are decoded and nothing is written
//! (`docs/design/null-output.md`).

use super::args::{Command, Encoding, FrameOptions, MapMetadata, Stage};
use super::{Refusal, Stop, format_name, probe_failure, select};
use crate::fallback::NotNative;
use crate::ffprobe::model::Value;
use crate::ffprobe::{Stream, StreamKind};
use crate::output::WriteFailure;
use coreav_isobmff::{FileSource, Source};
use std::path::Path;

/// Decodes the streams of `command`. FFmpeg names each fault it finds and
/// goes on, or stops with `-xerror`, so an input with any fault is left to it.
pub(super) fn run(command: &Command) -> Result<serde_json::Value, Stop> {
    admit(command)?;
    let input = Path::new(&command.input);
    // A pipe can be read once, and the fallback has to read it.
    if !std::fs::metadata(input).is_ok_and(|found| found.is_file()) {
        return Err(Refusal::not_native("an input that is not a regular file").into());
    }
    decode(command, input).map_err(|stop| {
        let message = match stop {
            Stop::Failed(failure) => {
                let json = failure.to_json();
                let message = json.get("message").and_then(serde_json::Value::as_str);
                message.unwrap_or_default().to_owned()
            }
            // Such as a map that matches no stream.
            Stop::Refused(Refusal::Usage(message)) => message,
            Stop::Refused(_) => return stop,
        };
        faulty(&message).into()
    })
}

fn faulty(message: &str) -> Refusal {
    Refusal::NotNative(NotNative::property(
        "-f null with an input that does not decode without a fault",
        format!(
            "not supported by coreav ffmpeg: -f null with an input that does not decode without a fault: {message}"
        ),
    ))
}

fn admit(command: &Command) -> Result<(), Refusal> {
    let trims = [
        command.input_seek,
        command.input_duration,
        command.input_until,
        command.seek,
        command.duration,
        command.until,
    ];
    let encoding = Encoding {
        threads: None,
        ..command.encoding.clone()
    };
    if trims.iter().any(Option::is_some)
        || encoding != Encoding::default()
        || command.frames != FrameOptions::default()
        || !command.codecs.is_empty()
        || command.sample_rate.is_some()
        || command.channels.is_some()
        || command.realtime
        || command.aac_filter
        || command.annexb_filter
        || !command.more_inputs.is_empty()
        || command.demuxer.is_some()
        || command.map_metadata != MapMetadata::Default
        || command.stage != Stage::Alone
    {
        return Err(Refusal::not_native(
            "-f null with options other than stream selection and -threads",
        ));
    }
    Ok(())
}

fn text<'a>(stream: &'a Stream, key: &str) -> Option<&'a str> {
    stream.entries.iter().find_map(|(name, value)| match value {
        Value::Str(text) if *name == key => Some(text.as_str()),
        _ => None,
    })
}

fn decode(command: &Command, input: &Path) -> Result<serde_json::Value, Stop> {
    let mut file = FileSource::open(input).map_err(WriteFailure::from)?;
    let size = file.len().map_err(WriteFailure::from)?;
    let name = input.display().to_string();
    let report = crate::ffprobe::probe(&mut file, size, &name, None)
        .map_err(probe_failure)?
        .report;
    if !format_name(&report).is_some_and(|name| name.starts_with("mov,")) {
        return Err(Refusal::not_native("-f null with an input other than MP4 or MOV").into());
    }
    // The null muxer takes no subtitles or data by itself.
    let automatic = command.maps.is_empty();
    let command = Command {
        no_subtitle: command.no_subtitle || automatic,
        no_data: command.no_data || automatic,
        ..command.clone()
    };
    let selected = select(&command, &report.streams)?;
    if selected.is_empty() {
        return Err(Refusal::not_native("-f null without a stream").into());
    }
    // FFmpeg reads the start of the streams that it does not decode too.
    if report.streams.iter().enumerate().any(|(index, stream)| {
        matches!(stream.kind, StreamKind::Video | StreamKind::Audio) && !selected.contains(&index)
    }) {
        return Err(Refusal::not_native("-f null that leaves out a video or audio stream").into());
    }
    if let Some(fault) = index::fault(&mut file, size).map_err(WriteFailure::from)? {
        return Err(faulty(fault).into());
    }
    let mut streams = Vec::new();
    for index in selected {
        let stream = report.streams.get(index).filter(|s| !s.attached_pic);
        match stream.and_then(|s| Some((s.kind, text(s, "codec_name")?))) {
            Some((StreamKind::Video, "h264")) => streams.push((index, true)),
            Some((StreamKind::Audio, "aac")) => streams.push((index, false)),
            _ => {
                return Err(
                    Refusal::not_native("-f null with a stream other than H.264 or AAC").into(),
                );
            }
        }
    }
    let mut decoded = Vec::new();
    for (index, is_video) in streams {
        let count = if is_video {
            video(input, index)?
        } else {
            audio(&command, input, index)?
        };
        if count == 0 {
            return Err(Refusal::not_native("-f null with a stream without packets").into());
        }
        decoded.push(serde_json::json!({"stream": index, "decoded": count}));
    }
    Ok(serde_json::json!({"streams": decoded}))
}

/// The sample tables of a file, checked against each other. The other
/// readers take what they can use of tables that disagree.
mod index {
    use coreav_isobmff::{Error, Source};

    /// The largest `moov` that is checked.
    const MAX_MOOV: u64 = 256 << 20;

    fn u32_at(data: &[u8], at: usize) -> Option<u32> {
        let bytes = data.get(at..at.checked_add(4)?)?;
        Some(u32::from_be_bytes(bytes.try_into().ok()?))
    }

    /// The boxes of `data`, or none where one does not fit.
    fn boxes(data: &[u8]) -> Option<Vec<(&[u8], &[u8])>> {
        let (mut found, mut rest) = (Vec::new(), data);
        // QuickTime may end a container with a zero of four bytes.
        while rest.len() >= 8 {
            let size = u32_at(rest, 0)? as usize;
            let (head, size) = match size {
                0 => (8, rest.len()),
                1 => (
                    16,
                    u64::from_be_bytes(rest.get(8..16)?.try_into().ok()?) as usize,
                ),
                _ => (8, size),
            };
            found.push((rest.get(4..8)?, rest.get(head..size)?));
            rest = rest.get(size..)?;
        }
        Some(found)
    }

    fn child<'a>(data: &'a [u8], kind: &[u8; 4]) -> Option<&'a [u8]> {
        boxes(data)?
            .into_iter()
            .find(|(found, _)| found == kind)
            .map(|(_, body)| body)
    }

    /// What is wrong in the `moov` of `file`, if anything.
    pub(super) fn fault<S: Source>(file: &mut S, size: u64) -> Result<Option<&'static str>, Error> {
        let mut at = 0u64;
        while at.saturating_add(8) <= size {
            let mut head = [0u8; 16];
            let have = if size - at >= 16 { 16 } else { 8 };
            file.read_exact_at(at, head.get_mut(..have).unwrap_or_default())?;
            let (short, long) = (
                u64::from(u32_at(&head, 0).unwrap_or(0)),
                u64::from_be_bytes(head.last_chunk::<8>().copied().unwrap_or_default()),
            );
            let (start, length) = match short {
                0 => (8, size - at),
                1 => (16, long),
                _ => (8, short),
            };
            if length < start || length > size - at {
                return Ok(Some("a box that does not fit the file"));
            }
            if head.get(4..8) == Some(b"moov") {
                if length > MAX_MOOV {
                    return Ok(Some("a very large index"));
                }
                let mut moov = vec![0; (length - start) as usize];
                file.read_exact_at(at + start, &mut moov)?;
                return Ok(movie(&moov));
            }
            at += length;
        }
        Ok(Some("no index"))
    }

    fn movie(moov: &[u8]) -> Option<&'static str> {
        const BROKEN: Option<&str> = Some("an index that cannot be read");
        let Some(children) = boxes(moov) else {
            return BROKEN;
        };
        // The samples of a fragmented file are outside this box.
        let fragmented = children.iter().any(|(kind, _)| kind == b"mvex");
        for (_, track) in children.iter().filter(|(kind, _)| kind == b"trak") {
            match consistent(track, fragmented) {
                Some(true) => {}
                Some(false) => return Some("sample tables that contradict each other"),
                None => return BROKEN,
            }
        }
        None
    }

    /// Whether the tables of a track count the same samples and chunks
    /// (ISO/IEC 14496-12 8.6.1.2, 8.7.3, 8.7.4 and 8.7.5), and its media
    /// header has a known version (8.4.2). `None` where one is missing or
    /// cut.
    fn consistent(track: &[u8], fragmented: bool) -> Option<bool> {
        let media = child(track, b"mdia")?;
        if *child(media, b"mdhd")?.first()? > 1 {
            return Some(false);
        }
        let tables = child(child(media, b"minf")?, b"stbl")?;
        let rows = |table: &[u8], width: usize| -> Option<Vec<u32>> {
            let count = u32_at(table, 4)? as usize;
            let body = table.get(8..8usize.checked_add(count.checked_mul(width)?)?)?;
            body.chunks_exact(4).map(|v| u32_at(v, 0)).collect()
        };
        let sizes = child(tables, b"stsz").or_else(|| child(tables, b"stz2"))?;
        let samples = u64::from(u32_at(sizes, 8)?);
        let chunks = match child(tables, b"stco") {
            Some(table) => rows(table, 4)?.len() as u64,
            None => (rows(child(tables, b"co64")?, 8)?.len() / 2) as u64,
        };
        if samples == 0 {
            return Some(fragmented);
        }
        let timed: u64 = rows(child(tables, b"stts")?, 8)?
            .chunks_exact(2)
            .filter_map(|row| row.first())
            .map(|&count| u64::from(count))
            .sum();
        let runs = rows(child(tables, b"stsc")?, 12)?;
        let first = |run: usize| runs.get(run * 3).map(|&chunk| u64::from(chunk));
        let mut mapped = 0u64;
        for (run, row) in runs.chunks_exact(3).enumerate() {
            let (from, to) = (first(run)?, first(run + 1).unwrap_or(chunks + 1));
            if from >= to || run == 0 && from != 1 {
                return Some(false);
            }
            mapped = mapped.checked_add((to - from).checked_mul(u64::from(*row.get(1)?))?)?;
        }
        Some(timed == samples && mapped == samples)
    }
}

#[cfg(feature = "native-h264")]
fn video(input: &Path, index: usize) -> Result<u64, Stop> {
    use crate::error::Failure;
    use coreav_backend_h264::{NativeH264, NativeOptions};
    use coreav_decode::{Backend, Packet};
    let fault = |what: &str| {
        Stop::Failed(WriteFailure::Rejected(Failure::VideoDecode(
            coreav_decode::Error::new(coreav_decode::ErrorKind::InvalidData, what),
        )))
    };
    let failed = |e| Stop::Failed(WriteFailure::Rejected(Failure::VideoDecode(e)));
    let thumbnail = |e| Stop::Failed(crate::thumbnail::failure(e));
    let mut source =
        coreav_isobmff::BufferedSource::new(FileSource::open(input).map_err(WriteFailure::from)?);
    let mut options = coreav_thumbnail::ThumbnailOptions::at(coreav_isobmff::Rational::from_int(0));
    options.stream = Some(index);
    let video = coreav_thumbnail::video_stream(&mut source, &options).map_err(thumbnail)?;
    if !video.warnings.is_empty() {
        return Err(fault("the times of the video are ambiguous"));
    }
    let limits = coreav_decode::Limits {
        max_decoded_bytes: u64::MAX,
        timeout: super::ENCODE_LIMIT,
        ..options.decode_limits
    };
    let backend = NativeH264::with_options(NativeOptions {
        strict: true,
        ..NativeOptions::default()
    });
    if let coreav_decode::Support::No(why) = backend.supports(&video.stream, &video.stream.traits())
    {
        return Err(fault(&why));
    }
    let mut decoder = backend.open(&video.stream, &limits).map_err(failed)?;
    let (mut frames, mut last) = (0u64, None);
    let mut take = |decoder: &mut dyn coreav_decode::Decoder| -> Result<(), Stop> {
        while let Some(frame) = decoder.receive_frame().map_err(failed)? {
            if frame.pts.is_none() || frame.pts <= last {
                return Err(fault("the frames are not in the order of their times"));
            }
            last = frame.pts;
            frames += 1;
        }
        Ok(())
    };
    for (at, packet) in video.packets.iter().enumerate() {
        let data = video
            .read_packet(&mut source, at, limits.max_packet_bytes)
            .map_err(thumbnail)?;
        let packet = Packet {
            data: &data,
            pts: Some(packet.pts),
            dts: packet.dts,
            keyframe: packet.keyframe,
            discard: false,
        };
        decoder.send_packet(&packet).map_err(failed)?;
        take(decoder.as_mut())?;
    }
    decoder.send_eof().map_err(failed)?;
    take(decoder.as_mut())?;
    if frames != video.packets.len() as u64 {
        return Err(fault("a packet without a picture"));
    }
    Ok(frames)
}

#[cfg(not(feature = "native-h264"))]
fn video(_: &Path, _: usize) -> Result<u64, Stop> {
    Err(Refusal::not_native("-f null with H.264, in a build without its decoder").into())
}

#[cfg(feature = "aac")]
fn audio(command: &Command, input: &Path, index: usize) -> Result<u64, Stop> {
    struct Discard;
    impl coreav_audio::Sink for Discard {
        fn start(&mut self, _: &coreav_audio::OutputFormat) -> Result<(), coreav_audio::Error> {
            Ok(())
        }

        fn write(&mut self, _: &[u8]) -> Result<(), coreav_audio::Error> {
            Ok(())
        }
    }
    let source =
        coreav_isobmff::BufferedSource::new(FileSource::open(input).map_err(WriteFailure::from)?);
    let options = coreav_audio::Options {
        stream: Some(index),
        threads: command.decoder_threads()?,
        strict: true,
        ..Default::default()
    };
    let limits = coreav_audio::Limits {
        max_decode_errors: 0,
        ..Default::default()
    };
    let summary = coreav_audio::decode(source, &options, &limits, &mut Discard)
        .map_err(|e| Stop::Failed(WriteFailure::from(e)))?;
    if let Some(warning) = summary.warnings.first() {
        return Err(Refusal::NotNative(NotNative::property(
            "-f null with audio that does not decode without a fault",
            format!(
                "not supported by coreav ffmpeg: -f null with audio that does not decode without a fault: {warning}"
            ),
        ))
        .into());
    }
    Ok(summary.packets)
}

#[cfg(not(feature = "aac"))]
fn audio(_: &Command, _: &Path, _: usize) -> Result<u64, Stop> {
    Err(Refusal::not_native("-f null with AAC, in a build without its decoder").into())
}
