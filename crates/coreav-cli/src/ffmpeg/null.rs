//! `-f null`: the selected streams are decoded and nothing is written
//! (`docs/design/null-output.md`).

use super::args::Command;
use super::{Refusal, Stop, format_name, probe_failure, select};
use crate::fallback::NotNative;
use crate::ffprobe::model::Value;
use crate::ffprobe::{Stream, StreamKind};
use crate::output::WriteFailure;
use coreav_isobmff::{FileSource, Source};
use std::path::Path;

mod structure;

/// Decodes the streams of `command`. FFmpeg names each fault it finds and
/// goes on, or stops with `-xerror`, so an input with any fault is left to it.
pub(super) fn run(command: &Command) -> Result<serde_json::Value, Stop> {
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
            Stop::Refused(_) | Stop::Consumed(..) | Stop::Interrupted => return stop,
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
    if let Some(fault) = structure::fault(&mut file, size).map_err(WriteFailure::from)? {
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

#[cfg(feature = "native-h264")]
fn video(input: &Path, index: usize) -> Result<u64, Stop> {
    use crate::error::Failure;
    use coreav_backend_h264::{HeaderCheck, NativeH264, NativeOptions};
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
    let header = |e: coreav_backend_h264::HeaderError| fault(&e.to_string());
    let record = video.stream.config.as_ref();
    let record = record.ok_or_else(|| fault("no configuration record"))?;
    let mut headers = HeaderCheck::new(&record.data).map_err(header)?;
    let mut decoder = backend.open(&video.stream, &limits).map_err(failed)?;
    let (mut frames, mut last) = (0u64, None);
    type Next = fn(
        &mut dyn coreav_decode::Decoder,
    ) -> Result<Option<coreav_decode::Frame>, coreav_decode::Error>;
    let mut take = |decoder: &mut dyn coreav_decode::Decoder, next: Next| -> Result<(), Stop> {
        while let Some(frame) = next(decoder).map_err(failed)? {
            if frame.pts.is_none() || frame.pts <= last {
                return Err(fault("the frames are not in the order of their times"));
            }
            last = frame.pts;
            frames += 1;
        }
        Ok(())
    };
    let mut stopped = None;
    for (at, packet) in video.packets.iter().enumerate() {
        let read = video.read_packet(&mut source, at, limits.max_packet_bytes);
        let checked = read.map_err(thumbnail).and_then(|data| {
            headers.access_unit(&data).map_err(header)?;
            Ok(data)
        });
        let data = match checked {
            Ok(data) => data,
            Err(stop) => {
                stopped = Some(stop);
                break;
            }
        };
        let packet = Packet {
            data: &data,
            pts: Some(packet.pts),
            dts: packet.dts,
            keyframe: packet.keyframe,
            discard: false,
        };
        decoder.send_packet(&packet).map_err(failed)?;
        take(decoder.as_mut(), |decoder| decoder.receive_frame())?;
    }
    take(decoder.as_mut(), |decoder| decoder.settled_frame())?;
    if let Some(stop) = stopped {
        return Err(stop);
    }
    decoder.send_eof().map_err(failed)?;
    take(decoder.as_mut(), |decoder| decoder.receive_frame())?;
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
    // Some writers leave the default of 2 in the sample entry beside a mono
    // configuration, which is the one that counts. A packet that widens such
    // a stream to stereo has failed before.
    let template = coreav_audio::Warning::ContainerMismatch {
        field: "channels",
        container: 2,
        codec: 1,
    };
    if let Some(warning) = summary.warnings.iter().find(|w| **w != template) {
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
