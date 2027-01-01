//! HLS output (`docs/design/hls-output.md`): MPEG-TS segments and their
//! playlist, copied from the input or from an MP4 file that an encode of it
//! wrote first.

use super::args::Stage;
use super::args::{
    AudioEncoder, Codec, Command, Encoding, FrameOptions, Hls, MapMetadata, Muxer, Overwrite,
};
use super::{
    Job, Refusal, Stop, also_an_input, codecs, format_name, plan, probe_failure, select, ts,
};
use crate::error::Failure;
use crate::ffprobe::model::Value;
use crate::ffprobe::{Report, Stream, StreamKind};
use crate::output::{self, Held, PlaceError, WriteFailure};
use coreav_isobmff::{FileSource, Limits, Source};
use coreav_isobmff_write::ts_output::{self, AudioType, Cutting, Service, Streams};
use std::fmt::Write as _;
use std::io::{BufWriter, Write as _};
use std::path::{Path, PathBuf};

/// Writes the playlist and the segments of `command`, all or none. `read`
/// becomes what the input holds once it is read, and `encode` runs a command
/// that writes an MP4 file.
pub(super) fn run(
    command: &Command,
    hls: Hls,
    read: &mut Option<Vec<Report>>,
    encode: impl FnOnce(Command) -> Result<serde_json::Value, Stop>,
) -> Result<serde_json::Value, Stop> {
    let playlist = PathBuf::from(&command.output);
    let names = Names::of(&playlist)?;
    admit(command)?;
    destination(command, &playlist)?;
    let input = Path::new(&command.input);
    // A pipe can be read once, and the fallback has to read it.
    if std::fs::metadata(input).is_ok_and(|found| !found.is_file()) {
        return Err(Refusal::not_native("an input that is not a regular file").into());
    }
    let [report] = read.insert(vec![probe(input)?]).as_slice() else {
        return Err(Refusal::not_native("HLS output of several inputs").into());
    };
    let mut temporary = None;
    let (origin, service) = source(command, report)?;
    let (source, streams, encoded) = match origin {
        Origin::Input(streams) => (input, streams, false),
        Origin::Encode { audio } => {
            let path = output::tagged_temporary_path(&playlist, "-mp4");
            encode(Command {
                output: path.to_str().ok_or_else(unnameable)?.to_owned(),
                overwrite: Overwrite::No,
                // The HLS output's own run prints them.
                errors: false,
                without_tags: true,
                encoding: Encoding {
                    exact_rate: true,
                    ..command.encoding.clone()
                },
                ..command.clone()
            })
            .map_err(|stop| match stop {
                Stop::Refused(Refusal::Exists(_)) => {
                    Refusal::not_native("HLS output beside a file with its temporary name").into()
                }
                stop => stop,
            })?;
            let streams = Streams {
                video: 0,
                audio: audio.then_some(1),
                repeats_sets: false,
                audio_type: AudioType::Undefined,
            };
            // The encode replaces no file, so this one is its own only now.
            (temporary.insert(Temporary(path)).0.as_path(), streams, true)
        }
    };
    let cutting = Cutting {
        every: hls.time,
        encoded,
    };
    let source = FileSource::open(source).map_err(WriteFailure::from)?;
    let mut held: Vec<Held> = Vec::new();
    let mut refused = None;
    let mut open = |path: &Path| {
        destination(command, path).map_err(|refusal| {
            refused = Some(refusal);
            std::io::Error::from(std::io::ErrorKind::PermissionDenied)
        })?;
        let number = output::free_number(path, held.len(), &[]);
        let file = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(output::held_path(path, number))?;
        held.push(Held::new(path.to_owned(), number, true));
        Ok(BufWriter::new(file))
    };
    let lengths = ts_output::segments(
        source,
        streams,
        &service,
        cutting,
        &Limits::default(),
        |index| open(&names.segment(hls.start_number, index)),
    );
    let lengths = match lengths {
        Ok(lengths) => lengths,
        Err(error) => return Err(refused.map_or_else(|| ts::stopped(error), Stop::from)),
    };
    let text = names.playlist(hls, &lengths);
    let written = open(&playlist).and_then(|mut file| {
        file.write_all(text.as_bytes())?;
        file.flush()
    });
    if let Err(error) = written {
        return Err(refused.map_or_else(|| WriteFailure::output(&error).into(), Stop::from));
    }
    output::place_listed(&held).map_err(|error| match error {
        PlaceError::Undone(_) => Refusal::not_native("replacing HLS segments here").into(),
        PlaceError::Partial(error) => Stop::Failed(WriteFailure::output(&error)),
    })?;
    Ok(serde_json::Value::Null)
}

/// Where the segments' packets come from.
enum Origin {
    /// The input itself.
    Input(Streams),
    /// An encode, of the video as well or only of the audio.
    Encode { audio: bool },
}

fn source(command: &Command, report: &Report) -> Result<(Origin, Service), Refusal> {
    // `ffmpeg` writes no chapters into HLS. Their track is a data stream, which it
    // selects only when it is mapped.
    let plain = |stream: &Stream| match stream.kind {
        StreamKind::Video | StreamKind::Audio => !stream.attached_pic,
        _ => is_codec(stream, "bin_data"),
    };
    if !report.streams.iter().all(plain) {
        return Err(Refusal::not_native(
            "HLS output of an input with other streams than video, audio and chapters",
        ));
    }
    let selected = select(command, &report.streams)?;
    let output: Vec<(usize, &Stream)> = selected
        .iter()
        .filter_map(|index| report.streams.get(*index).map(|stream| (*index, stream)))
        .collect();
    let service = ts::service(report)?;
    let decided = codecs(command, &output);
    if decided.iter().all(|codec| *codec == Some(Codec::Copy)) {
        if command.encoding != Encoding::default() {
            return Err(Refusal::not_native(
                "encoder options while every selected stream is copied",
            ));
        }
        let command = Command {
            muxer: Muxer::Mpegts,
            ..command.clone()
        };
        return match plan(&command, report, None)? {
            Job::Mpegts(mut streams, _) => {
                // FFmpeg's segments do not state it.
                streams.audio_type = AudioType::Undefined;
                Ok((Origin::Input(streams), service))
            }
            _ => Err(Refusal::not_native("this copy into HLS")),
        };
    }
    let few = |stream: &Stream| {
        let mut entries = stream.entries.iter();
        entries.any(|(name, value)| {
            *name == "channels"
                && matches!(value, Value::Int(channels) if (1..=2).contains(channels))
        })
    };
    let audio = match (output.as_slice(), decided.as_slice()) {
        ([(_, video)], [Some(Codec::Libx264)]) if video.kind == StreamKind::Video => false,
        ([(_, video), (_, sound)], [Some(Codec::Libx264), Some(codec)])
            if video.kind == StreamKind::Video
                && sound.kind == StreamKind::Audio
                && few(sound)
                && (*codec == Codec::Audio(AudioEncoder::Aac)
                    || *codec == Codec::Copy && is_codec(sound, "aac")) =>
        {
            true
        }
        _ => {
            return Err(Refusal::not_native(
                "HLS output other than H.264 video with at most one mono or stereo AAC stream",
            ));
        }
    };
    Ok((Origin::Encode { audio }, service))
}

fn is_codec(stream: &Stream, codec: &str) -> bool {
    let mut entries = stream.entries.iter();
    entries.any(|(name, value)| {
        *name == "codec_name" && matches!(value, Value::Str(name) if name == codec)
    })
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
    if trims.iter().any(Option::is_some)
        || command.frames
            != (FrameOptions {
                rate: command.frames.rate,
                ..FrameOptions::default()
            })
        || command.encoding.passthrough()
        || command.realtime
        || !command.more_inputs.is_empty()
        || command.demuxer.is_some()
        || command.map_metadata != MapMetadata::Default
        || command.stage != Stage::Alone
    {
        return Err(Refusal::not_native(
            "HLS output that seeks, trims, joins, changes metadata or reads at the pace of the input",
        ));
    }
    Ok(())
}

/// Checks a file that the output replaces if it is there: FFmpeg asks for no
/// `-y` and heeds no `-n` here.
fn destination(command: &Command, path: &Path) -> Result<(), Refusal> {
    also_an_input(command, path, &[])?;
    output::check_regular_file(path).map_err(|_| {
        Refusal::not_native("output to a non-regular destination, linked file or unwritable file")
    })
}

fn probe(path: &Path) -> Result<Report, Stop> {
    let mut file = FileSource::open(path).map_err(WriteFailure::from)?;
    let size = file.len().map_err(WriteFailure::from)?;
    let name = path.display().to_string();
    let probed = crate::ffprobe::probe(&mut file, size, &name, None).map_err(probe_failure)?;
    if format_name(&probed.report).is_none() {
        return Err(Stop::Failed(WriteFailure::Rejected(Failure::Unsupported(
            "an input without a container".into(),
        ))));
    }
    Ok(probed.report)
}

/// The names of an output, which all start with the playlist's.
struct Names {
    playlist: PathBuf,
    stem: String,
}

impl Names {
    fn of(playlist: &Path) -> Result<Self, Refusal> {
        let path = playlist.to_str().ok_or_else(unnameable)?;
        // Not `Path::parent`, which leaves out the period of `a/./b`.
        let (folder, name) = path.rsplit_once('/').unwrap_or(("", path));
        let stem = name.rsplit_once('.').map_or(name, |(stem, _)| stem);
        // FFmpeg cuts the whole path at its last period, also one in a folder.
        let elsewhere = playlist.file_name() != Some(name.as_ref())
            || !name.contains('.') && folder.contains('.');
        if elsewhere || stem.is_empty() || stem.contains(['%', '#', '?', '\n', '\r']) {
            return Err(unnameable());
        }
        Ok(Self {
            playlist: playlist.to_owned(),
            stem: stem.to_owned(),
        })
    }

    fn file(&self, number: u64) -> String {
        format!("{}{number}.ts", self.stem)
    }

    fn segment(&self, start: u64, index: usize) -> PathBuf {
        let index = u64::try_from(index).unwrap_or(u64::MAX);
        let name = self.file(start.saturating_add(index));
        self.playlist.with_file_name(name)
    }

    /// The playlist of segments that last `lengths` seconds (RFC 8216).
    fn playlist(&self, hls: Hls, lengths: &[f64]) -> String {
        let left_out = match hls.list_size {
            0 => 0,
            size => lengths.len().saturating_sub(size),
        };
        let first = hls.start_number + left_out as u64;
        let listed = lengths.get(left_out..).unwrap_or_default();
        let longest = listed.iter().map(|length| length.round_ties_even());
        let mut text = format!(
            "#EXTM3U\n#EXT-X-VERSION:3\n#EXT-X-TARGETDURATION:{}\n#EXT-X-MEDIA-SEQUENCE:{first}\n",
            longest.fold(0.0, f64::max)
        );
        for (number, length) in (first..).zip(listed) {
            let _ = writeln!(text, "#EXTINF:{:.6},\n{}", length, self.file(number));
        }
        text.push_str("#EXT-X-ENDLIST\n");
        text
    }
}

fn unnameable() -> Refusal {
    Refusal::not_native("this name for an HLS playlist")
}

/// A file that is removed with this.
struct Temporary(PathBuf);

impl Drop for Temporary {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_period_elsewhere_in_the_path_is_left_to_ffmpeg() {
        for path in [
            "o",
            "a/o",
            "o.",
            "a.b/o.m3u8",
            ".a/o.m3u8",
            "a/./o.m3u8",
            "../o.m3u8",
        ] {
            assert!(Names::of(Path::new(path)).is_ok(), "{path}");
        }
        for path in [
            "a.b/o", "a./o", ".a/o", "a/./o", "./o", "../o", "a/../o", "a/.", "a/..", "a/o/",
            "a/.m3u8",
        ] {
            assert!(Names::of(Path::new(path)).is_err(), "{path}");
        }
    }
}
