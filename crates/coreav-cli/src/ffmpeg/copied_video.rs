//! One video stream, copied or encoded, beside one audio stream encoded with
//! aac, from MP4 inputs to MP4 (`docs/design/copied-video-aac-fallback.md`).

use super::args::{AudioEncoder, Codec, Command, Encoding, Map, MapMetadata, Muxer, Spec};
use super::{
    Job, Refusal, TranscodeJob, codecs, copy_origin, delay, input_start, input_streams,
    select_sources,
};
use crate::ffprobe::args::Kind2;
use crate::ffprobe::model::Value;
use crate::ffprobe::{Report, Stream, StreamKind};
use coreav_isobmff_write::{Chapters, InputStream, StreamTimecode};

/// The streams of the output and what the copy writes beside them.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct CopiedVideo {
    video: InputStream,
    audio: InputStream,
    /// The audio is mapped before the video.
    audio_first: bool,
    /// The audio's language, `und` for none.
    language: [u8; 3],
    pub(super) left_out_covers: Vec<u64>,
    timecodes: Vec<StreamTimecode>,
    chapters: Chapters,
    /// The video's encode, or `None` to copy it.
    encode: Option<VideoEncode>,
}

/// The command that encodes the video of its one input alone, and its job.
#[derive(Clone, Debug, PartialEq, Eq)]
struct VideoEncode {
    command: Command,
    job: TranscodeJob,
}

/// The job of a command that writes one video stream and one audio stream
/// encoded with aac into MP4, or `None` for any other command and for one that
/// encodes both streams of the first input, which needs no second file.
pub(super) fn plan(command: &Command, reports: &[Report]) -> Result<Option<CopiedVideo>, Refusal> {
    let (streams, ranges) = input_streams(reports);
    if command.muxer != Muxer::Mp4 {
        return Ok(None);
    }
    let selection = Command {
        experimental: false,
        ..command.clone()
    };
    let Ok(selected) = select_sources(&selection, &streams, &ranges) else {
        return Ok(None);
    };
    let output: Vec<(usize, &Stream)> = selected
        .iter()
        .filter_map(|i| streams.get(*i).map(|stream| (*i, *stream)))
        .collect();
    let decided = codecs(command, &output);
    let is_video = |stream: &Stream, codec: &Option<Codec>| {
        stream.kind == StreamKind::Video && matches!(codec, Some(Codec::Copy | Codec::Libx264))
    };
    let is_audio = |stream: &Stream, codec: &Option<Codec>| {
        stream.kind == StreamKind::Audio && *codec == Some(Codec::Audio(AudioEncoder::Aac))
    };
    let ([(a, first), (b, second)], [x, y]) = (output.as_slice(), decided.as_slice()) else {
        return Ok(None);
    };
    let audio_first = is_audio(first, x) && is_video(second, y);
    if !audio_first && !(is_video(first, x) && is_audio(second, y)) {
        return Ok(None);
    }
    let encodes = decided.contains(&Some(Codec::Libx264));
    if encodes
        && ranges
            .first()
            .is_some_and(|range| selected.iter().all(|i| range.contains(i)))
    {
        return Ok(None);
    }
    let refuse = |why: &'static str| Err(Refusal::not_native(why));
    let ((video_index, video), (audio_index, audio)) = if audio_first {
        ((*b, *second), (*a, *first))
    } else {
        ((*a, *first), (*b, *second))
    };
    if reports
        .iter()
        .any(|report| super::format_name(report) != Some("mov,mp4,m4a,3gp,3g2,mj2"))
    {
        return refuse(if encodes {
            "encoded video beside encoded audio from other containers than MP4/MOV"
        } else {
            "copied video beside encoded audio from other containers than MP4/MOV"
        });
    }
    if command.map_metadata != MapMetadata::Default {
        return refuse("-map_metadata with video beside encoded audio");
    }
    if [
        command.input_seek,
        command.input_duration,
        command.input_until,
        command.seek,
        command.duration,
        command.until,
    ]
    .iter()
    .any(Option::is_some)
        || command.frames.limit.is_some()
    {
        return refuse("seeking or trimming video beside encoded audio");
    }
    if !encodes
        && (Encoding {
            threads: None,
            audio_bitrate: None,
            ..command.encoding.clone()
        }) != Encoding::default()
    {
        return refuse("video encoder options while the video is copied");
    }
    super::non_pcm_audio_options(command, &output, &decided)?;
    super::whole_chapters(reports)?;
    super::audio_kept_late(command, reports)?;
    let chapters = super::inputs_chapters(reports);
    let nero_list = chapters.nero_list;
    let mut chapters = super::encoded_chapters(command, chapters.list, &output);
    // The list of a late source goes even where all its chapters end before
    // the start.
    chapters.nero_list |= nero_list;
    if reports
        .iter()
        .any(|report| input_start(report).num < 0 || copy_origin(report).num < 0)
    {
        return refuse("an input that starts before time zero beside encoded audio");
    }
    if video.attached_pic {
        return refuse("a cover picture beside encoded audio");
    }
    if command.experimental
        && !encodes
        && !video
            .entries
            .iter()
            .any(|(key, value)| *key == "codec_name" && *value == Value::Str("h264".to_owned()))
    {
        return refuse("-strict with a copied video other than H.264");
    }
    if audio
        .disposition
        .iter()
        .any(|(key, value)| *key != "default" && !matches!(value, Value::Int(0)))
    {
        return refuse("source dispositions on encoded audio");
    }
    let mapped = |index: usize| {
        ranges
            .iter()
            .enumerate()
            .find(|(_, range)| range.contains(&index))
            .map(|(input, range)| InputStream {
                input,
                stream: index.saturating_sub(range.start),
            })
            .ok_or_else(|| Refusal::Usage("Invalid selected input stream".to_owned()))
    };
    let (video, audio_source) = (mapped(video_index)?, mapped(audio_index)?);
    let mp4 = reports
        .get(audio_source.input)
        .is_some_and(|report| report.iso_names_supported.is_some());
    let Some(language) = language(audio, mp4) else {
        return refuse("source metadata on encoded audio");
    };
    if let Some(report) = reports.get(audio_source.input)
        && delay(report, audio).is_some()
        && !super::start_known(report)
    {
        return refuse("an encode of delayed audio beside a stream whose start is unknown");
    }
    super::audio_source(AudioEncoder::Aac, audio, None, None)?;
    let first_input: Vec<usize> = (video.input == 0)
        .then_some(video.stream)
        .into_iter()
        .collect();
    let order = if audio_first {
        [audio_source, video]
    } else {
        [video, audio_source]
    };
    let timecodes = super::timecodes(reports, order.into_iter());
    let encode = if encodes {
        if !timecodes.is_empty() {
            return refuse("a timecode beside encoded video");
        }
        Some(video_encode(command, reports, video)?)
    } else {
        None
    };
    Ok(Some(CopiedVideo {
        video,
        audio: audio_source,
        audio_first,
        language,
        left_out_covers: reports
            .first()
            .map(|report| super::left_out_covers(report, &first_input))
            .unwrap_or_default(),
        timecodes,
        chapters,
        encode,
    }))
}

/// Whether an MP4 stream has the tag `key` from its track's item list or user
/// data, not from the track's headers.
fn is_track_text(key: &str) -> bool {
    !matches!(
        key,
        "creation_time"
            | "language"
            | "handler_name"
            | "vendor_id"
            | "encoder"
            | "reel_name"
            | "name"
            | "timecode"
    )
}

/// The encode of `video` as a command of its own reads it.
fn video_encode(
    command: &Command,
    reports: &[Report],
    video: InputStream,
) -> Result<VideoEncode, Refusal> {
    let (Some(report), Some(input)) = (
        reports.get(video.input),
        std::iter::once(&command.input)
            .chain(&command.more_inputs)
            .nth(video.input),
    ) else {
        return Err(Refusal::Usage("Invalid selected input stream".to_owned()));
    };
    let named = command
        .codecs
        .iter()
        .any(|(_, codec)| *codec == Codec::Libx264);
    let command = Command {
        input: input.clone(),
        more_inputs: Vec::new(),
        maps: vec![Map {
            file: 0,
            remove: false,
            spec: Spec::Index(video.stream),
        }],
        codecs: named
            .then_some((Spec::Kind(Kind2::Video, None), Codec::Libx264))
            .into_iter()
            .collect(),
        encoding: Encoding {
            audio_bitrate: None,
            ..command.encoding.clone()
        },
        sample_rate: None,
        channels: None,
        no_video: false,
        no_audio: false,
        ..command.clone()
    };
    match super::plan(&command, report, None)? {
        Job::Transcode(job) => Ok(VideoEncode { command, job }),
        _ => Err(Refusal::not_native("a video that is not encoded alone")),
    }
}

/// The least movie timescale that holds the times of both, when `ffmpeg`
/// reads it.
#[cfg(feature = "transcode")]
fn common_timescale(a: u32, b: u32) -> Result<u32, crate::output::WriteFailure> {
    u64::from(a)
        .checked_div(crate::compat::gcd(a.into(), b.into()))
        .and_then(|part| part.checked_mul(b.into()))
        .and_then(|common| i32::try_from(common).ok())
        .and_then(|common| u32::try_from(common).ok())
        .ok_or_else(|| {
            crate::output::WriteFailure::Rejected(crate::error::Failure::Unsupported(
                "a movie timescale above 31 bits".into(),
            ))
        })
}

/// The language of a stream without other metadata than an MP4 track
/// carries, or `None`. The text tags of an MP4 track are left out.
fn language(stream: &Stream, mp4: bool) -> Option<[u8; 3]> {
    let mut language = *b"und";
    for (key, value) in &stream.tags {
        match key.as_str() {
            "language" => {
                language = <[u8; 3]>::try_from(value.as_bytes())
                    .ok()
                    .filter(|code| code.iter().all(u8::is_ascii_lowercase))?;
            }
            "handler_name" if value == "SoundHandler" => {}
            "vendor_id" | "encoder" => {}
            key if mp4 && is_track_text(key) => {}
            _ => return None,
        }
    }
    Some(language)
}

/// [`encode_and_copy`], refused where [`refuse_damage`] says so.
#[cfg(feature = "transcode")]
pub(super) fn write(
    command: &Command,
    reports: &[Report],
    job: &CopiedVideo,
    strict_safe: crate::strict_safe::StrictSafe,
) -> Result<serde_json::Value, super::Stop> {
    encode_and_copy(command, reports, job, strict_safe).map_err(refuse_damage)
}

/// Refuses where a source is found damaged or its audio makes the encoder
/// fail: `ffmpeg` may still convert it, and the output is not in place yet.
/// A timeout stays an error.
#[cfg(feature = "transcode")]
fn refuse_damage(stop: super::Stop) -> super::Stop {
    use crate::error::Failure;
    use crate::output::WriteFailure;
    let refused = |failure: &WriteFailure, name: &'static str| {
        let failure = failure.to_json();
        let why = failure
            .get("message")
            .and_then(serde_json::Value::as_str)
            .unwrap_or_default();
        Refusal::NotNative(super::NotNative::property(name, format!("{name}: {why}"))).into()
    };
    match stop {
        super::Stop::Failed(WriteFailure::Rejected(Failure::VideoDecode(ref error)))
            if error.kind == coreav_decode::ErrorKind::Timeout =>
        {
            stop
        }
        super::Stop::Failed(
            failure @ WriteFailure::Rejected(
                Failure::Library(_) | Failure::Decode(_) | Failure::VideoDecode(_),
            ),
        ) if !failure.is_io() => refused(&failure, "a source that cannot be read whole"),
        super::Stop::Failed(ref failure @ WriteFailure::Rejected(Failure::Encode(ref error)))
            if error.kind == coreav_decode::ErrorKind::Backend =>
        {
            refused(failure, "a stream the encoder fails on")
        }
        stop => stop,
    }
}

/// A file next to the output, removed with this.
#[cfg(feature = "transcode")]
struct Temporary {
    path: std::path::PathBuf,
    file: std::fs::File,
}

#[cfg(feature = "transcode")]
impl Temporary {
    fn create(output: &std::path::Path) -> std::io::Result<Self> {
        let path = crate::output::tagged_temporary_path(output, "-video");
        let file = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .create_new(true)
            .open(&path)?;
        Ok(Self { path, file })
    }
}

#[cfg(feature = "transcode")]
impl Drop for Temporary {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.path);
    }
}

/// Encodes the audio, and the video into a file of its own unless it is
/// copied, then copies both into the output as `ffmpeg -c copy` writes two streams of two inputs.
#[cfg(feature = "transcode")]
fn encode_and_copy(
    command: &Command,
    reports: &[Report],
    job: &CopiedVideo,
    strict_safe: crate::strict_safe::StrictSafe,
) -> Result<serde_json::Value, super::Stop> {
    use crate::output::{self, WriteFailure};
    use coreav_isobmff::{BufferedSource, FileSource, Limits, Rational, Source};
    use coreav_isobmff_write::RemuxInputsOptions;
    use coreav_transcode::audio::{self, AudioPlacement, Encode};
    use coreav_worker::{EXEC_ARG, ExecLauncher, WorkerCommand};
    use std::path::Path;

    super::encode::authorize_audio(AudioEncoder::Aac, strict_safe)?;
    let path = Path::new(&command.output);
    let placement = super::check_output(command, path)?;
    let input = |index: usize| match index.checked_sub(1) {
        None => Some(command.input.as_str()),
        Some(rest) => command.more_inputs.get(rest).map(String::as_str),
    };
    let open = |index: usize| -> Result<BufferedSource<FileSource>, WriteFailure> {
        let name = input(index).unwrap_or_default();
        Ok(BufferedSource::new(FileSource::open(Path::new(name))?))
    };
    let (allowlist, _) = crate::matroska::allowlists(None, false).map_err(|_| {
        Refusal::Usage("the default codec allowlists could not be built".to_owned())
    })?;
    let limits = Limits::default();
    let probe = |mut source: BufferedSource<FileSource>| {
        coreav_isobmff::probe(&mut source, &limits, &allowlist)
            .map_err(|e| WriteFailure::Rejected(crate::error::Failure::Library(e)))
    };
    let this = std::env::current_exe()
        .map_err(|_| Refusal::not_native("encoding without the path of the running program"))?;
    let movie = probe(open(0)?)?;
    let mut files = vec![open(0)?];
    let mut video = job.video;
    let mut origins = vec![reports.first().map_or(Rational::from_int(0), copy_origin)];
    if video.input != 0 || job.encode.is_some() {
        origins.push(
            reports
                .get(video.input)
                .map_or(Rational::from_int(0), copy_origin),
        );
    }
    let mut options = RemuxInputsOptions {
        interleave_packets: true,
        round_delays: false,
        rebuild_durations: job.encode.is_none(),
        enable_first_tracks: true,
        ffmpeg_brands: true,
        origins,
        timecodes: Vec::new(),
        chapters: job.chapters.clone(),
        movie_timescale: Some(movie.timescale),
    };
    let request = if let Some(VideoEncode { command, job }) = &job.encode {
        if movie.has_fragments() {
            return Err(Refusal::not_native("a fragmented first input").into());
        }
        let encoder = super::encode::encoder(job, strict_safe)?;
        let request = super::encode::request(command, job, encoder, strict_safe)?;
        let input = Path::new(&command.input);
        let report = reports
            .get(video.input)
            .ok_or_else(|| Refusal::not_native("an input that was not read"))?;
        let reordered = job.reordered;
        if super::encode::check_source(command, report, job.video, &[], reordered, input)?.is_some()
        {
            return Err(Refusal::not_native(
                "several inputs with encoded video whose frames do not start at time 0 \
                 or are not evenly spaced",
            )
            .into());
        }
        // The encode keeps the clock of its source, or a multiple of it.
        let other = probe(open(video.input)?)?;
        options.movie_timescale = Some(common_timescale(movie.timescale, other.timescale)?);
        Some(request)
    } else {
        if command.experimental
            && super::encode::strict_may_change_a_copy(&mut open(job.video.input)?)
        {
            return Err(Refusal::not_native(
                "-strict with a copied video that may have a stereo, spherical or Dolby Vision \
                 configuration (ffmpeg would then write it)",
            )
            .into());
        }
        if video.input != 0 {
            let other = probe(open(video.input)?)?;
            options.movie_timescale = Some(common_timescale(movie.timescale, other.timescale)?);
            files.push(open(video.input)?);
            video.input = 1;
        }
        let mut check = super::Begun {
            out: None,
            begun: false,
        };
        let checked = coreav_isobmff_write::remux_mp4_inputs_with_options(
            files.iter_mut().collect(),
            &[video],
            &job.left_out_covers,
            &limits,
            &allowlist,
            &options,
            &mut check,
        );
        if let Err(error) = checked
            && !check.begun
        {
            return Err(WriteFailure::from(error).into());
        }
        None
    };
    let settings = coreav_transcode::AacAudio {
        stream: Some(job.audio.stream),
        bitrate: super::audio::bitrate(command)?,
        #[cfg(feature = "input-capture")]
        input_capture: None,
    };
    let encode = Encode::Aac(&settings, super::audio::aac_program()?);
    let launcher = ExecLauncher {
        command: WorkerCommand {
            program: this.clone(),
            args: strict_safe.entry(EXEC_ARG),
        },
    };
    let start = reports.get(job.audio.input).and_then(|report| {
        let audio = report.streams.get(job.audio.stream)?;
        delay(report, audio)
    });
    let time = super::encode_limit()?;
    output::to_file(path, placement, |out| {
        let encoded = audio::encode(
            open(job.audio.input)?,
            &encode,
            start.map_or(AudioPlacement::Source { origin_ns: 0 }, AudioPlacement::At),
            audio::Timing {
                gaps: coreav_audio::Gaps::Report,
                ..Default::default()
            },
            &coreav_audio::Limits::default(),
            Some(&launcher),
            &time,
            path,
            coreav_transcode::pipeline::MAX_SPOOL_BYTES,
        )
        .map_err(crate::transcode::failure)?;
        // Holds the file until the output is written.
        let mut _temporary = None;
        if let (Some(request), Some(encode)) = (&request, &job.encode) {
            // Refused here, not after the video's encode.
            encoded
                .mp4_timescale(options.movie_timescale.unwrap_or(movie.timescale))
                .map_err(crate::transcode::failure)?;
            let request = crate::transcode::Request {
                time: time.clone(),
                ..request.clone()
            };
            let temporary =
                _temporary.insert(Temporary::create(path).map_err(|e| WriteFailure::output(&e))?);
            let mut out = std::io::BufWriter::new(&temporary.file);
            let source = FileSource::open(Path::new(&encode.command.input))?;
            let source = BufferedSource::new(source);
            crate::transcode::make(&request, Some(&this), source, path, &mut out)?;
            std::io::Write::flush(&mut out).map_err(|e| WriteFailure::output(&e))?;
            drop(out);
            let written = || -> Result<_, WriteFailure> {
                let file = temporary
                    .file
                    .try_clone()
                    .map_err(|e| WriteFailure::output(&e))?;
                Ok(BufferedSource::new(FileSource::from_file(file)?))
            };
            let other = probe(written()?)?;
            options.movie_timescale = Some(common_timescale(movie.timescale, other.timescale)?);
            files.push(written()?);
            video = InputStream {
                input: 1,
                stream: 0,
            };
        }
        let clock = options.movie_timescale.unwrap_or(movie.timescale);
        let mut encoded = encoded
            .into_mp4(clock, job.language, &limits, &time)
            .map_err(crate::transcode::failure)?;
        let audio = InputStream {
            input: files.len(),
            stream: 0,
        };
        options.origins.push(Rational::from_int(0));
        options.timecodes.clone_from(&job.timecodes);
        options.movie_timescale = Some(encoded.movie_timescale());
        let streams = if job.audio_first {
            [audio, video]
        } else {
            [video, audio]
        };
        let mut sources: Vec<&mut dyn Source> = files
            .iter_mut()
            .map(|file| -> &mut dyn Source { file })
            .collect();
        sources.push(&mut encoded);
        let written = time.while_writing(
            out,
            |out| {
                Ok(coreav_isobmff_write::remux_mp4_inputs_with_options(
                    sources,
                    &streams,
                    &job.left_out_covers,
                    &limits,
                    &allowlist,
                    &options,
                    out,
                )?)
            },
            |late| WriteFailure::Rejected(crate::error::Failure::Encode(late)),
        )?;
        Ok(super::with_uncopied(
            serde_json::Value::Null,
            &written.uncopied_metadata,
        ))
    })
    .map_err(|failure| super::encode::failed(failure, Some(AudioEncoder::Aac)))
}

#[cfg(all(test, feature = "transcode"))]
mod tests {
    use super::super::Stop;
    use super::{Temporary, refuse_damage};
    use crate::error::Failure;
    use crate::output::WriteFailure;
    use coreav_decode::{Error, ErrorKind};

    #[test]
    fn a_file_with_the_temporary_name_is_kept() {
        let name = format!("coreav-temporary-{}.mp4", std::process::id());
        let output = std::env::temp_dir().join(name);
        let first = Temporary::create(&output).unwrap();
        std::fs::write(&first.path, "kept").unwrap();
        let error = Temporary::create(&output).err().unwrap();
        assert_eq!(error.kind(), std::io::ErrorKind::AlreadyExists);
        assert_eq!(std::fs::read(&first.path).unwrap(), b"kept");
    }

    #[test]
    fn only_a_failure_of_the_encoder_itself_reaches_the_fallback() {
        for (kind, refused) in [
            (ErrorKind::Backend, true),
            (ErrorKind::Timeout, false),
            (ErrorKind::Limit, false),
            (ErrorKind::Io, false),
        ] {
            let failure = WriteFailure::Rejected(Failure::Encode(Error::new(kind, "stopped")));
            let stop = refuse_damage(Stop::Failed(failure));
            assert_eq!(matches!(stop, Stop::Refused(_)), refused, "{kind:?}");
        }
    }

    #[test]
    fn only_damaged_video_reaches_the_fallback() {
        for (kind, refused) in [
            (ErrorKind::InvalidData, true),
            (ErrorKind::Timeout, false),
            (ErrorKind::Io, false),
        ] {
            let failure = WriteFailure::Rejected(Failure::VideoDecode(Error::new(kind, "stopped")));
            let stop = refuse_damage(Stop::Failed(failure));
            assert_eq!(matches!(stop, Stop::Refused(_)), refused, "{kind:?}");
        }
    }
}
