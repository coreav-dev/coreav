//! `coreav ffmpeg`: `ffmpeg`'s command lines over CoreAV's
//! writers (`docs/design/compat-cli.md`, "The command").
//!
//! [`args::parse`] reads the command line and refuses what is outside the
//! vocabulary. [`plan`] reads the input's streams as `coreav ffprobe` lists
//! them, selects the streams as `ffmpeg` does (`-map`, or one video, one
//! audio and one subtitle stream chosen automatically, less `-vn`, `-an`,
//! `-sn`, `-dn`), and picks the writer: a remux, a clip (of audio alone
//! when no video is selected), a split or an audio extraction. [`run`]
//! writes the output. Whatever a writer does not implement is a
//! [`NotNative`] refusal, found before any output is written.

pub mod args;
mod audio;
mod avi;
#[cfg(feature = "input-capture")]
mod capture;
#[cfg(feature = "transcode")]
mod copied_video;
#[cfg(feature = "transcode")]
pub mod encode;
mod ffv1;
#[cfg(feature = "thumbnail")]
mod frames;
mod hls;
#[cfg(feature = "input-capture")]
mod image_capture;
#[cfg(feature = "thumbnail")]
mod in_order;
#[cfg(feature = "native-h264-encoder")]
pub mod native_h264;
mod null;
#[cfg(feature = "thumbnail")]
mod pacing;
mod pcm;
pub(crate) mod raw_audio;
#[cfg(feature = "transcode")]
mod raw_video;
mod several;
mod ts;
#[cfg(feature = "thumbnail")]
mod writer;

pub(crate) const MUXER_ENCODER: &str = "Lavf63.1.102";

/// The wall-clock limit of one native encode or frame-output command.
#[cfg(feature = "transcode")]
pub const ENCODE_LIMIT: std::time::Duration = std::time::Duration::from_secs(3600);

/// A clock for one output, which ends its work after [`ENCODE_LIMIT`] without
/// progress.
#[cfg(feature = "transcode")]
pub fn encode_limit() -> Result<coreav_transcode::TimeLimit, WriteFailure> {
    coreav_transcode::TimeLimit::progress(ENCODE_LIMIT)
        .map_err(|error| WriteFailure::Rejected(Failure::io(error)))
}

use crate::error::Failure;
use crate::fallback::{self, NotNative};
use crate::ffprobe::args::Kind2;
use crate::ffprobe::model::{Unit, Value};
use crate::ffprobe::{Report, Stream, StreamKind, element_too_large, large_tags};
use crate::output::{self, WriteFailure};
use crate::split::Pattern;
use crate::strict_safe::StrictSafe;
use args::{AviAudio, Codec, Command, Demuxer, MapMetadata, Muxer, Overwrite, Spec, Stage};
use coreav_isobmff::{FileSource, Limits, Rational};
use coreav_isobmff_write::mkv_output::{SourceChapter, SourceCover, SourceMetadata, SourceStream};
use coreav_isobmff_write::{
    AudioChoice, AudioClipOptions, Chapter, Chapters, ClipOptions, HeaderMetadata, InputStream,
    JoinAudio, JoinOptions, KeptCovers, MatroskaRemuxOptions, OnUnsupported, Placement,
    RemuxInputsOptions, RemuxOptions, SplitAt, SplitOptions, StreamTimecode, Timecode, TrackChoice,
    VideoChoice, chapters_within,
};
use std::borrow::Cow;
use std::collections::{BTreeMap, HashSet};
use std::io::Write;
use std::path::{Path, PathBuf};

/// A command that is not run.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Refusal {
    /// Not native: exit 4.
    NotNative(NotNative),
    /// Malformed, as `ffmpeg` would also fail it: exit 2.
    Usage(String),
    /// `-n` with an output that exists, where `ffmpeg` writes nothing and
    /// ends with exit 0.
    Exists(String),
    /// `-h`, `-?`, `-help` or `--help` with nothing after it: the usage
    /// text, exit 0. With a topic after it (`-h long`), the query is
    /// FFmpeg's, so it is [`Refusal::NotNative`].
    Help,
}

impl Refusal {
    /// A refusal for a property of the command or of its input.
    pub fn not_native(property: &'static str) -> Self {
        Self::NotNative(NotNative::property(
            property,
            format!("not supported by coreav ffmpeg: {property}"),
        ))
    }
}

/// The exit status of a command whose input a signal ended, FFmpeg's.
pub const EXIT_INTERRUPTED: u8 = 255;

/// Why a command stopped.
pub enum Stop {
    /// It was refused before the input was read, or once its streams were.
    Refused(Refusal),
    /// The input was rejected or could not be read, or the output could not
    /// be written: exit 1, or 3 when `WriteFailure::is_io`.
    Failed(WriteFailure),
    /// It was refused once these bytes, all there were, had been read from
    /// standard input.
    Consumed(NotNative, Vec<u8>),
    /// A signal ended the input, and the output holds what came before it:
    /// exit 255.
    Interrupted,
}

impl From<Refusal> for Stop {
    fn from(refusal: Refusal) -> Self {
        Self::Refused(refusal)
    }
}

impl From<WriteFailure> for Stop {
    fn from(failure: WriteFailure) -> Self {
        if let WriteFailure::Rejected(Failure::Unsupported(reason)) = &failure {
            return Self::Refused(Refusal::NotNative(NotNative::property(
                "what the input needs",
                reason,
            )));
        }
        match not_native_reason(&failure) {
            Some(reason) => Self::Refused(Refusal::not_native(reason)),
            None => Self::Failed(failure),
        }
    }
}

/// What [`plan`] chose: the writer and its options.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Job {
    /// One qualified ISO AVC video copied to MPEG-TS.
    Mpegts(
        coreav_isobmff_write::ts_output::Streams,
        coreav_isobmff_write::ts_output::Service,
    ),
    /// A fully registered raw audio conversion.
    RawAudio(raw_audio::Plan),
    /// Selected streams written to AVI, with explicit audio jobs.
    Avi {
        /// Source stream indexes, their codecs and, in an input that does
        /// not start at 0, how long after its start each one starts, in
        /// output order.
        streams: Vec<(usize, Codec, Option<std::time::Duration>)>,
    },
    /// Mapped streams copied from several MP4/MOV sources.
    RemuxInputs {
        /// Input-file and stream indexes in output order.
        streams: Vec<InputStream>,
        /// Unselected cover pictures from input zero.
        left_out_covers: Vec<u64>,
        /// Layout and duration admission for contributing video inputs.
        options: RemuxInputsOptions,
    },
    /// One lossless audio stream decoded to PCM for a native audio writer.
    Pcm {
        /// The input stream index.
        stream: usize,
        /// The duration limit in sample frames, or the whole presentation.
        samples: Option<u64>,
        /// The sample frames from the stream's start to the output's end,
        /// by which every kept source frame starts.
        frames_before: Option<u64>,
        /// The selected stream's reported speaker positions for the writer.
        mask: Option<u32>,
        /// The exact integer representation supplied to the writer.
        format: coreav_audio::SampleFormat,
    },
    /// Audio and video streams written as Matroska or WebM.
    MatroskaOutput {
        /// Selected source stream positions in output order.
        streams: Vec<usize>,
        /// Matroska source rather than ISO media.
        matroska: bool,
        /// What the source says beside its streams, read once the job is
        /// planned.
        metadata: SourceMetadata,
        /// Whether some of its tags are missing there, being too long.
        incomplete: bool,
        /// Source time that becomes 0 in the output.
        origin: Rational,
    },
    /// The whole input, these streams (`coreav_isobmff::Track::stream_index`), as MP4.
    Remux {
        /// The input's start when it is not 0, for the writer to subtract.
        origin: Option<Rational>,
        /// The tracks, in the output's order, a stream mapped twice twice.
        streams: Vec<usize>,
        /// The cover pictures that are not selected, as
        /// `RemuxOptions::left_out_covers` names them.
        left_out_covers: Vec<u64>,
        /// The timecode tracks to write, from an MP4 or MOV input.
        timecodes: Vec<StreamTimecode>,
        /// The chapters to write.
        chapters: Chapters,
        /// The input is Matroska or WebM.
        matroska: bool,
        /// Its tags, read once the job is planned.
        tags: Option<SourceTags>,
    },
    /// One AAC stream as M4A.
    ExtractAudio {
        /// The stream.
        stream: usize,
        /// The header metadata: none with `-map_metadata -1`.
        metadata: HeaderMetadata,
        /// Source time that becomes 0 in the output.
        origin: Rational,
        /// The chapters to write.
        chapters: Vec<Chapter>,
        /// The selected cover pictures, as `RemuxOptions::left_out_covers`
        /// names others.
        covers: Vec<u64>,
        /// Whether `ffmpeg` runs the command when the output would lack some of
        /// the source's metadata.
        all_metadata: bool,
    },
    /// A keyframe-aligned clip, and the range to take where its own holds
    /// nothing, with the source's chapters.
    Clip(ClipOptions, Option<Range>, Vec<Chapter>),
    /// A clip of one AAC stream alone, presenting the range exactly, and the
    /// range to take where its own holds nothing, with the source's chapters.
    AudioClip(AudioClipOptions, Option<Range>, Vec<Chapter>),
    /// Segments, written to the names of the output pattern.
    Split(SplitOptions),
    /// The video stream encoded with libx264 and these audio streams copied,
    /// or the one audio stream encoded, as MP4
    /// (`docs/design/transcode.md`, "Through `coreav ffmpeg`").
    Transcode(TranscodeJob),
    /// One video stream encoded losslessly as FFV1 in Matroska.
    Ffv1 {
        /// The selected source stream.
        video: usize,
    },
    /// One selected audio stream encoded without a video stream.
    AudioEncode {
        /// The source audio stream.
        stream: usize,
        /// The output audio encoder.
        encoder: args::AudioEncoder,
        /// The chapters, on the output's timeline.
        chapters: Vec<SourceChapter>,
    },
    /// One video stream written as images or raw frames.
    Frames {
        /// The input stream index.
        video: usize,
        /// The image or raw video encoder.
        encoder: args::VideoEncoder,
    },
    /// The files of a concat list, joined in order.
    Join {
        /// The files.
        paths: Vec<PathBuf>,
        /// The video stream.
        video: usize,
        /// The audio kept.
        audio: JoinAudio,
    },
}

/// What [`Job::Transcode`] encodes and copies.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TranscodeJob {
    /// The video stream.
    pub video: usize,
    /// The audio streams, in input order.
    pub audio: Vec<usize>,
    /// The encoder of the audio stream, then the only one; `None` when the
    /// audio is copied.
    pub audio_encoder: Option<args::AudioEncoder>,
    /// The decode of the audio stream, then the only one, when it is written
    /// as 16-bit PCM.
    pub pcm: Option<raw_audio::Plan>,
    /// The pixel shape of the source, if it states one.
    pub shape: Option<(u32, u32)>,
    /// The size of an `-s` that is taken only if the frames decode to it.
    pub frame_size: Option<(u32, u32)>,
    /// The size of an `-s` that repeats the source's.
    pub asked_size: Option<(u32, u32)>,
    /// Whether the decoder reorders the video's frames (B-frames).
    pub reordered: bool,
    /// The cover pictures that are not selected, as
    /// `RemuxOptions::left_out_covers` names them; a selected one is copied.
    pub left_out_covers: Vec<u64>,
    /// The chapters of MP4 output.
    pub chapters: Chapters,
    /// FLV output, with these tags of the source.
    pub flv_tags: Option<Vec<(String, String)>>,
    /// What Matroska output, or MP4 output of a Matroska source, keeps of the
    /// source.
    pub source_tags: Option<SourceTags>,
    /// With `-re`, how long `ffmpeg` takes to read the input.
    pub pace: Option<std::time::Duration>,
}

/// The source's tags, and what its streams are for.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SourceTags {
    /// The tags and uses.
    pub metadata: std::sync::Arc<SourceMetadata>,
    /// Whether the source has more tags than were read.
    pub incomplete: bool,
}

/// Printed when a Matroska output lacks tags or chapters of its source.
const LEFT_OUT: &str = "coreav ffmpeg: warning: some tags or chapters are not in the output: it holds up to 16 MiB of tags and 1 MiB of chapters";

/// Printed when an MP4 output lacks tags of its source for their size.
const NO_TAGS: &str = "coreav ffmpeg: warning: some tags are not in the output: it holds up to 16 MiB of them, and no track names that are too long to be read back";

/// Printed when an output has none of its source's chapters for their size.
const NO_CHAPTERS: &str = "coreav ffmpeg: warning: the chapters are not in the output: their track has more than 10,000 chapters or 4 MiB of titles";

/// Printed when it has not all of them, or some with a shortened title.
const SOME_CHAPTERS: &str = "coreav ffmpeg: warning: some chapters or the ends of their titles are not in the output: their track has more than 10,000 chapters or 4 MiB of titles";

/// Why a clip, a segment or a join of audio selected before its video is
/// refused: its writer writes the video first, where `ffmpeg` keeps the
/// selection's order.
const AUDIO_FIRST: &str = "audio selected before the video in a clip, a segment or a join (CoreAV writes the video first)";

/// The container families CoreAV reads.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Container {
    Isobmff,
    Matroska,
}

/// The usage text of `coreav ffmpeg -h`.
pub const USAGE: &str = "\
usage: coreav ffmpeg [OPTIONS] -i INPUT [OPTIONS] OUTPUT

Experimental until it meets its 0.1.0 bars, R1 to R4, on held-out files.

The common ffmpeg stream-copy command lines (-c copy), over CoreAV's own
writers, with ffmpeg's stream selection (-map, -vn, -an, -sn, -dn):
  a copy to .mp4 (or -f mp4) from MP4, MOV, Matroska or WebM: a remux
  a copy to .mkv, .mka or .webm (or -f matroska/webm): container output
  a copy to .ts (or -f mpegts): H.264 video and AAC audio from MP4 or MOV
  a copy to .m3u8 (or -f hls): the same as HLS segments, with -hls_time,
    -hls_list_size and -start_number
  a copy of one audio stream to .m4a (or -f ipod): an audio extraction
  -f null, also with -xerror: a check that H.264 and AAC in MP4 or MOV
    decode without a fault; anything else is left to ffmpeg
  .avi (or -f avi): bounded H.264, MP3 and integer PCM packet output
  -ss, -t or -to, before or after -i: a clip
  -f segment with MP4 segments: a split every -segment_time
  -f concat with an MP4 output: a join of the list's files, also with
    -bsf:a aac_adtstoasc
  one FLAC audio stream to .wav (or -f wav): pcm_s16le by default
  -f s16le or -f f32le after -i: headerless PCM to a file or stdout
  raw audio stdout names: -, pipe: or pipe:1
  encoded audio stdin names: -, pipe: or pipe:0 (bounded encoded spool)
  standalone WAVE PCM: full-width U8/S16/S24/S32 to raw S16/F32;
    finite F32 sources support unchanged-rate F32 output only
  bounded standalone FLAC: 16/24-bit mono/stereo to raw S16/F32,
    with known totals and unchanged rate/channels; no explicit masks
  standalone integer WAVE to .wav: S16 with unchanged rate and
    mono/stereo channels; other metadata requires -map_metadata -1
  -f s16le -ar RATE -ac CHANNELS before -i: mono/stereo raw S16 input,
    including streaming stdin without a whole-input spool; with -f mp3 -
    it is encoded with libmp3lame while it arrives
  -f rawvideo -pix_fmt rgb24 -s WxH [-r RATE] before -i: packed RGB frames
    from a file or stdin, encoded with libx264 and -pix_fmt yuv420p to .mp4
  -i NAME-%d.png or %0Nd, with [-framerate RATE] [-start_number N]: numbered
    8-bit RGB or RGBA files, encoded like raw RGB frames
  -threads 0..16 or auto before -i: audio decoder workers
  raw audio requires registered decoder eligibility; channel conversion,
    rate conversion and packing require exact registrations
  MPEG-1 MP3 in MP4 is conformance-only, not byte-exact; AAC/Opus stay refused
  changed-rate stages are restricted to verified Linux x86-64
  one 16-bit or 24-bit FLAC audio stream to .flac: native FLAC encoding
Builds with a decoder backend also encode the video with -c:v libx264
into MP4, Matroska or HLS. Matroska defaults to libx264 video; name the audio
codec explicitly because its Vorbis default is not implemented.
They also encode one progressive 8-bit planar YUV video stream with
-c:v ffv1 into .mkv, without an external encoder. Exclude other streams
with -an, -sn and -dn or a video-only -map. No pixel conversion is added.
They encode audio without video to AAC in MP4/M4A or MP3 with libmp3lame,
using an operator-installed ffmpeg; -c:a libopus writes Opus in MP4, or in
Ogg, WebM or Matroska to .ogg, .opus, .webm, .mka or .mkv, also to stdout.
.opus and .webm select it. Its options: -ar, -ac 1 or 2, -vbr, -application,
-frame_duration, -compression_level, -cutoff, -fec and -packet_loss.
For MP3, use a .mp3 output (or -f mp3), or an MP4 output with
-c:a libmp3lame, alone or beside encoded video; -b:a, or -q:a, -qscale:a or
-q 0 to 9.
For 16-bit PCM in MP4, use -c:a pcm_s16le, beside encoded video or, for
mono 48 kHz audio, alone.
From MP4 to MP4 without audio or with AAC or MP3 audio, an encode of the
video also takes -ss before or after -i, with -t before or after it or,
without MP3, -frames:v. From MP4 or MOV, -r after -i sets the frame rate of
the encode, to MP4, Matroska, HLS or FLV.
Use -vn or -map a to select audio only. Audio encoding needs no video decoder.
With -c:v copy they copy one MP4/MOV video stream to MP4 beside audio
encoded to AAC, which may come from another MP4/MOV input.

Builds with a decoder backend also write .png, .bmp, .yuv and .y4m video outputs:
  -f image2: one image, a %d or %0Nd sequence, or -update 1
  -frames:v / -vframes: limit the frames written
  -f rawvideo: packed frames to a file or standard output
    (-, pipe: or pipe:1)
  -pix_fmt: the decoded format for raw output, or rgb24 or bgr24
  -s: the size the picture already has, for raw output
  -r after -i: select frames without duplicating them
AVI audio encodes with -c:a pcm_s16le or pcm_u8. MP3 (-c:a libmp3lame)
needs the opt-in transcode feature and an external encoder; strict-safe
mode refuses it.
Prints no status text on success; raw audio, rawvideo and image2pipe pipes write binary stdout.

For untrusted input, set COREAV_STRICT_SAFE=1: anything else is then
refused (exit status 4). Without it, anything else runs the ffmpeg
program on PATH instead (or the one COREAV_FALLBACK names), which is
FFmpeg's C code, and says so on standard error. Help on a topic
(-h long, -h full, -h encoder=NAME, ...) is handled the same way.
Documentation: https://coreav.dev/docs/commands/ffmpeg
";

/// Parses, plans and runs a command line. Returns the summary its writer's
/// own command prints (`coreav remux`, `clip`, `split`, `extract-audio`,
/// `join`), which `coreav ffmpeg` does not print; the fixture tests check
/// outputs with it. `strict_safe` is `coreav --strict-safe`: an encode
/// then runs no `ffmpeg` program (`crate::strict_safe`), and its encoder
/// is checked before decoding. Explicit encoders are checked before the input is read.
#[cfg_attr(not(feature = "transcode"), allow(unused_variables))]
pub fn run(args: &[String], strict_safe: StrictSafe) -> Result<serde_json::Value, Stop> {
    let mut commands = args::parse_outputs(args)?;
    match commands.pop() {
        Some(command) if commands.is_empty() => {
            let filtered = command.aac_filter;
            run_command(
                command,
                strict_safe,
                None,
                None,
                None,
                #[cfg(feature = "native-h264-encoder")]
                None,
            )
            .map_err(|stop| filtered_join(filtered, stop))
        }
        Some(command) => {
            commands.push(command);
            several::run(commands, strict_safe)
        }
        None => Err(Refusal::Usage("At least one output file must be specified".to_owned()).into()),
    }
}

#[cfg(feature = "native-h264-encoder")]
/// Runs the existing path within an opt-in command's original deadline.
pub fn run_attempt(
    args: &[String],
    strict_safe: StrictSafe,
    attempt: native_h264::EncodeAttempt,
) -> Result<serde_json::Value, Stop> {
    let command = args::parse(args)?;
    let filtered = command.aac_filter;
    run_command(command, strict_safe, None, None, None, Some(attempt))
        .map_err(|stop| filtered_join(filtered, stop))
}

/// Runs `args` with CoreAV's own Opus encoder preferred to libopus
/// (`docs/design/opus-encoder.md`, "Selection"). `None` for a command that
/// [`run`] is to take as it is: in strict-safe mode, or without an encode of
/// a file.
#[cfg(feature = "native-opus-encoder")]
pub fn run_native_opus(
    args: &[String],
    strict_safe: StrictSafe,
) -> Option<Result<serde_json::Value, Stop>> {
    if strict_safe.on() || !matches!(args::summary(args), Ok(None)) {
        return None;
    }
    let mut command = args::parse(args).ok()?;
    if args::stdin(&command.input) {
        return None;
    }
    command.native_opus = true;
    Some(run_command(
        command,
        strict_safe,
        None,
        None,
        None,
        #[cfg(feature = "native-h264-encoder")]
        None,
    ))
}

/// Runs a parsed pipe command from its privately spooled encoded input.
pub fn run_spooled(
    args: &[String],
    strict_safe: StrictSafe,
    input: &std::fs::File,
) -> Result<serde_json::Value, Stop> {
    run_with_input(args, strict_safe, None, None, Some(input))
}

/// Runs a native AAC encode with an opt-in, call-bound actual-stdin receipt.
#[cfg(feature = "input-capture")]
pub fn run_captured(
    args: &[String],
    strict_safe: StrictSafe,
    directory: &Path,
) -> Result<serde_json::Value, Stop> {
    let command = args::parse(args)?;
    let session = capture::Session::begin(directory, Path::new(&command.input))?;
    let summary = run_inner(args, strict_safe, Some(&directory.join("stdin.f32")), None)?;
    session.seal(
        &summary,
        args,
        Path::new(&command.input),
        Path::new(&command.output),
    )?;
    Ok(summary)
}

/// Runs file-based PNG/BMP output with an opt-in pre-encode RGB receipt.
#[cfg(feature = "input-capture")]
pub fn run_images_captured(
    args: &[String],
    strict_safe: StrictSafe,
    directory: &Path,
) -> Result<serde_json::Value, Stop> {
    let command = args::parse(args)?;
    if !command.more_inputs.is_empty() || command.muxer != Muxer::Image2 || command.frames.update {
        return Err(
            Refusal::not_native("image capture requires non-overwritten image files").into(),
        );
    }
    let session = image_capture::Session::begin(directory, Path::new(&command.input))?;
    let mut summary = run_inner(args, strict_safe, None, Some(directory))?;
    session.seal(&summary, args, Path::new(&command.input), strict_safe)?;
    if let Some(object) = summary.as_object_mut() {
        object.remove("image_capture_stream");
    }
    Ok(summary)
}

#[cfg(any(test, feature = "input-capture"))]
fn run_inner(
    args: &[String],
    strict_safe: StrictSafe,
    capture: Option<&Path>,
    image_capture: Option<&Path>,
) -> Result<serde_json::Value, Stop> {
    run_with_input(args, strict_safe, capture, image_capture, None)
}

#[cfg_attr(not(feature = "transcode"), allow(unused_variables))]
fn run_with_input(
    args: &[String],
    strict_safe: StrictSafe,
    capture: Option<&Path>,
    image_capture: Option<&Path>,
    spooled: Option<&std::fs::File>,
) -> Result<serde_json::Value, Stop> {
    let command = args::parse(args)?;
    let filtered = command.aac_filter;
    run_command(
        command,
        strict_safe,
        capture,
        image_capture,
        spooled,
        #[cfg(feature = "native-h264-encoder")]
        None,
    )
    .map_err(|stop| filtered_join(filtered, stop))
}

/// A failed join with `aac_adtstoasc`, as a refusal: FFmpeg can still write a
/// file from a list of several containers, or one with files it cannot read.
fn filtered_join(filtered: bool, stop: Stop) -> Stop {
    let failure = match stop {
        Stop::Failed(failure) if filtered => failure,
        stop => return stop,
    };
    handed_over(
        "bitstream filters: aac_adtstoasc on a join that fails",
        "aac_adtstoasc on a join that fails",
        failure,
    )
}

/// Runs `command`. An encode with video that a damaged source stops is a
/// refusal: FFmpeg conceals what it cannot decode, reads a cut file as far as
/// it goes, and writes the output, even over the source, which is refused
/// here. So is any failure but a time limit reached of a `-re`, `-g`, `-profile:v` or `-level` encode, of
/// an H.264 encode of a Matroska source, of a command that [`moves_chapters`], or
/// of FLV or HLS output: FFmpeg reads more formats and larger pictures,
/// and writes over a file in a directory that takes no new ones.
fn run_command(
    command: Command,
    strict_safe: StrictSafe,
    capture: Option<&Path>,
    image_capture: Option<&Path>,
    spooled: Option<&std::fs::File>,
    #[cfg(feature = "native-h264-encoder")] attempt: Option<native_h264::EncodeAttempt>,
) -> Result<serde_json::Value, Stop> {
    let mut read = None;
    let failure = match plan_and_write(
        Cow::Borrowed(&command),
        &mut read,
        strict_safe,
        capture,
        image_capture,
        spooled,
        #[cfg(feature = "native-h264-encoder")]
        attempt,
    ) {
        Err(Stop::Failed(failure)) => failure,
        // Nothing is written yet, and FFmpeg ends such a command its own way.
        Err(Stop::Refused(Refusal::Usage(why))) if command.muxer == Muxer::Image2Pipe => {
            let reason = "images to a pipe with streams that cannot be selected";
            return Err(Refusal::NotNative(NotNative::property(
                reason,
                format!("not supported by coreav ffmpeg: {reason}: {why}"),
            ))
            .into());
        }
        Ok(summary) => {
            if command.stage == Stage::Alone {
                #[cfg(feature = "thumbnail")]
                if command.errors {
                    crate::strict_safe::Reported::warn([&command.reported]);
                }
                warn_of_what_lacks([&command]);
                warn_of_replaced_texts([&command]);
            }
            return Ok(summary);
        }
        result => return result,
    };
    let Some(reason) = left_to_ffmpeg(&command, read.as_deref(), &failure) else {
        return Err(Stop::Failed(failure));
    };
    // With `-n` FFmpeg writes over nothing, and can fail on the input first.
    if command.overwrite != Overwrite::No {
        also_an_input(&command, Path::new(&command.output), &[])?;
    }
    Err(handed_over(reason, reason, failure))
}

/// `failure` as a refusal for `reason`, so that FFmpeg runs the command, with
/// `what` in its message. A time limit reached stays an error: FFmpeg would
/// start again after all that time. Every failure that becomes a refusal does
/// so here.
fn handed_over(reason: &'static str, what: &str, failure: WriteFailure) -> Stop {
    if failure.is_timeout() {
        return Stop::Failed(failure);
    }
    let json = failure.to_json();
    let message = json.get("message").and_then(serde_json::Value::as_str);
    Refusal::NotNative(NotNative::property(
        reason,
        format!(
            "not supported by coreav ffmpeg: {what}: {}",
            message.unwrap_or_default()
        ),
    ))
    .into()
}

/// Why `failure` is a refusal of `command` ([`run_command`]), if it is one.
fn left_to_ffmpeg(
    command: &Command,
    read: Option<&[Report]>,
    failure: &WriteFailure,
) -> Option<&'static str> {
    if failure.is_timeout() {
        return None;
    }
    // The fallback would find the pipe already read.
    if args::stdin(&command.input) && matches!(command.demuxer, Some(Demuxer::RawVideo(_))) {
        return None;
    }
    if failure.is_damage() && encodes_video(command, read) {
        return Some("an encode of a damaged source");
    }
    if failure.is_strict_safe() {
        return None;
    }
    if read.is_some_and(|reports| moves_chapters(command, reports)) {
        return Some("an encode or a copy with chapters that fails");
    }
    if read.is_some_and(|reports| encodes_matroska(command, reports)) {
        return Some("an encode of a Matroska source that fails");
    }
    let handed = command.realtime
        || command.encoding.constrains()
        || command.muxer == Muxer::Flv
        || command.hls.is_some();
    if command.muxer == Muxer::Image2Pipe && read.is_none() {
        return Some("images to a pipe from an input that cannot be read");
    }
    if !handed {
        return unread_input(command, failure);
    }
    Some(if read.is_none() {
        "-re, -g, a profile, a level, or FLV or HLS output with an input that cannot be read"
    } else {
        "-re, -g, a profile, a level, or FLV or HLS output that fails"
    })
}

/// Why `failure` is a refusal of `command` for an input that CoreAV can't read
/// but FFmpeg may, if it is one.
fn unread_input(command: &Command, failure: &WriteFailure) -> Option<&'static str> {
    let WriteFailure::Rejected(failure) = failure else {
        return None;
    };
    let input = Path::new(&command.input);
    let listed = match command.demuxer {
        None => Vec::new(),
        // The fallback would find a list from a pipe already read.
        Some(Demuxer::Concat { .. }) if !input.is_file() => return None,
        Some(Demuxer::Concat { safe }) => crate::concat::read(input, safe).ok()?,
        Some(_) => return None,
    };
    // FFmpeg would write over a file that it joins.
    let output = Path::new(&command.output);
    if listed.iter().any(|path| output::same_file(path, output)) {
        return None;
    }
    if failure.is_unrecognized() {
        return Some(fallback::UNREAD_INPUT);
    }
    if !failure.is_not_found() {
        return None;
    }
    std::iter::once(input)
        .chain(command.more_inputs.iter().map(Path::new))
        .chain(listed.iter().map(PathBuf::as_path))
        .map(Path::to_string_lossy)
        .find(|input| fallback::is_missing(input))
        .filter(|input| fallback::numbered_images(input))
        .map(|_| "a sequence of images as an input")
}

/// Whether `command` writes a source's chapters into an encode, or into a copy
/// that selects their track, has several inputs, or moves a late file to 0.
/// FFmpeg writes what it can read of a damaged one.
fn moves_chapters(command: &Command, reports: &[Report]) -> bool {
    if !matches!(command.muxer, Muxer::Mp4 | Muxer::Ipod | Muxer::Mp3)
        || matches!(command.demuxer, Some(Demuxer::Concat { .. }))
        || reports.iter().all(|report| report.chapters.is_empty())
    {
        return false;
    }
    let [report] = reports else {
        return true;
    };
    let (streams, ranges) = input_streams(reports);
    let Ok(selected) = select_sources(command, &streams, &ranges) else {
        return false;
    };
    let output: Vec<(usize, &Stream)> = selected
        .iter()
        .filter_map(|i| streams.get(*i).map(|stream| (*i, *stream)))
        .collect();
    let cut = command.seek.is_some() || command.duration.is_some() || command.until.is_some();
    let encoded = |codec: &Option<Codec>| matches!(codec, Some(Codec::Audio(_) | Codec::Libx264));
    output.iter().any(|(_, stream)| is_chapter_track(stream))
        || codecs(command, &output).iter().any(encoded)
        || command.muxer == Muxer::Mp4 && !cut && !starts_at_zero(report)
}

/// Whether `command` encodes the video of one Matroska file to H.264 in MP4 or
/// Matroska.
fn encodes_matroska(command: &Command, reports: &[Report]) -> bool {
    let [report] = reports else {
        return false;
    };
    if format_name(report) != Some("matroska,webm")
        || !matches!(command.muxer, Muxer::Mp4 | Muxer::Matroska)
    {
        return false;
    }
    let (streams, ranges) = input_streams(reports);
    select_sources(command, &streams, &ranges).is_ok_and(|selected| {
        let output: Vec<(usize, &Stream)> = selected
            .iter()
            .filter_map(|i| streams.get(*i).map(|stream| (*i, *stream)))
            .collect();
        codecs(command, &output).contains(&Some(Codec::Libx264))
    })
}

/// [`encodes_with_video`] for the inputs `read`, or for inputs that could not
/// be.
fn encodes_video(command: &Command, read: Option<&[Report]>) -> bool {
    read.map_or_else(
        || would_encode_with_video(command),
        |reports| encodes_with_video(command, reports),
    )
}

/// Whether `command` writes video to MP4 or Matroska and encodes it with loss,
/// or the audio beside it, from inputs with these streams.
fn encodes_with_video(command: &Command, reports: &[Report]) -> bool {
    if !matches!(
        command.muxer,
        Muxer::Mp4 | Muxer::Matroska | Muxer::MatroskaAudio | Muxer::Flv
    ) || matches!(command.demuxer, Some(Demuxer::Concat { .. }))
    {
        return false;
    }
    let mut command = Command {
        experimental: false,
        ..command.clone()
    };
    // Matroska's own default, Vorbis, is an encode too, but not one CoreAV has.
    let default = Codec::Audio(args::AudioEncoder::Aac);
    command
        .codecs
        .insert(0, (Spec::Kind(Kind2::Audio, None), default));
    let (streams, ranges) = input_streams(reports);
    let Ok(selected) = select_sources(&command, &streams, &ranges) else {
        return false;
    };
    let output: Vec<(usize, &Stream)> = selected
        .iter()
        .filter_map(|i| streams.get(*i).map(|stream| (*i, *stream)))
        .collect();
    let decided = codecs(&command, &output);
    let video = |stream: &Stream| stream.kind == StreamKind::Video && !stream.attached_pic;
    output.iter().any(|(_, stream)| video(stream))
        && !decided.contains(&Some(Codec::Ffv1))
        && decided.iter().any(|codec| *codec != Some(Codec::Copy))
}

/// [`encodes_with_video`] for inputs that can't be read: whether it holds for
/// files of one video and one audio stream, whichever comes first.
fn would_encode_with_video(command: &Command) -> bool {
    let orders = [
        [StreamKind::Video, StreamKind::Audio],
        [StreamKind::Audio, StreamKind::Video],
    ];
    orders.into_iter().all(|kinds| {
        let input = || Report {
            streams: kinds.map(assumed).into(),
            ..Report::default()
        };
        let reports: Vec<_> = (0..=command.more_inputs.len()).map(|_| input()).collect();
        encodes_with_video(command, &reports)
    })
}

fn assumed(kind: StreamKind) -> Stream {
    Stream {
        kind,
        attached_pic: false,
        entries: Vec::new(),
        disposition: Vec::new(),
        tags: Vec::new(),
        side_data: Vec::new(),
    }
}

/// What a command wrote.
struct Written {
    document: serde_json::Value,
    /// The cover pictures that the command selects and the output lacks.
    covers: Vec<LeftOutCover>,
}

impl From<serde_json::Value> for Written {
    fn from(document: serde_json::Value) -> Self {
        let covers = Vec::new();
        Self { document, covers }
    }
}

/// `read` becomes what the inputs hold once all of them are read.
fn plan_and_write(
    command: Cow<'_, Command>,
    read: &mut Option<Vec<Report>>,
    strict_safe: StrictSafe,
    capture: Option<&Path>,
    image_capture: Option<&Path>,
    spooled: Option<&std::fs::File>,
    #[cfg(feature = "native-h264-encoder")] attempt: Option<native_h264::EncodeAttempt>,
) -> Result<serde_json::Value, Stop> {
    let planned = command.clone();
    let Written { document, covers } = write_planned(
        command,
        read,
        strict_safe,
        capture,
        image_capture,
        spooled,
        #[cfg(feature = "native-h264-encoder")]
        attempt,
    )?;
    if planned.warnings {
        warn_of_covers(&covers, &document);
    }
    let reports = read.as_deref().unwrap_or_default();
    let too_large = !planned.without_tags && document.get(TOO_LARGE).is_some();
    if too_large && reports.first().is_some_and(has_file_tags) {
        planned.lacks.add(NO_TAGS);
    }
    if let Some(warning) = missing_chapters(&planned, reports) {
        planned.lacks.add(warning);
    }
    Ok(document)
}

#[cfg_attr(not(feature = "transcode"), allow(unused_variables))]
fn write_planned(
    mut command: Cow<'_, Command>,
    read: &mut Option<Vec<Report>>,
    strict_safe: StrictSafe,
    capture: Option<&Path>,
    image_capture: Option<&Path>,
    spooled: Option<&std::fs::File>,
    #[cfg(feature = "native-h264-encoder")] attempt: Option<native_h264::EncodeAttempt>,
) -> Result<Written, Stop> {
    if let Some(Demuxer::RawVideo(_) | Demuxer::PngFiles(_)) = command.demuxer {
        if capture.is_some() || image_capture.is_some() || spooled.is_some() {
            return Err(Refusal::not_native("raw video input that is captured or stored").into());
        }
        #[cfg(feature = "transcode")]
        return Ok(raw_video::write(&command, strict_safe)?.into());
        #[cfg(not(feature = "transcode"))]
        {
            return Err(Refusal::not_native("raw video input in a build without encoding").into());
        }
    }
    if command.null {
        if capture.is_some() || image_capture.is_some() || spooled.is_some() {
            return Err(Refusal::not_native("-f null with a captured or stored input").into());
        }
        return Ok(null::run(&command)?.into());
    }
    if let Some(hls) = command.hls {
        if capture.is_some() || image_capture.is_some() || spooled.is_some() {
            return Err(Refusal::not_native("HLS output of a captured or stored input").into());
        }
        command.to_mut().hls = None;
        let written = hls::run(&command, hls, read, |command| {
            run_command(
                command,
                strict_safe,
                None,
                None,
                None,
                #[cfg(feature = "native-h264-encoder")]
                attempt,
            )
        })?;
        return Ok(written.into());
    }
    #[cfg(feature = "native-h264-encoder")]
    let native = attempt.as_ref().and_then(|attempt| attempt.native);
    let io = |e| WriteFailure::Rejected(Failure::io(e));
    if command.realtime || command.muxer == Muxer::Flv {
        one_encode(&command)?;
    }
    // Refused before the list is read: it may come from a pipe, which the
    // fallback has to read.
    if command.encoding.constrains() && matches!(command.demuxer, Some(Demuxer::Concat { .. })) {
        return Err(Refusal::not_native("-g, a profile or a level with a concat list").into());
    }
    if command.encoding.gop.is_some() {
        #[cfg(feature = "native-h264-encoder")]
        let external = native.is_none();
        #[cfg(not(feature = "native-h264-encoder"))]
        let external = true;
        if external && command.encoding.passthrough() {
            return Err(Refusal::not_native("-g with -fps_mode passthrough").into());
        }
    }
    if let Some(input) = spooled {
        command.to_mut().stored = Some(args::Stored::new(input).map_err(WriteFailure::from)?);
    }
    if args::stdin(&command.input)
        && (!command.more_inputs.is_empty()
            || !matches!(command.muxer, Muxer::S16le | Muxer::F32le)
                && !matches!(
                    (command.muxer, &command.demuxer),
                    (Muxer::Mp3, Some(Demuxer::S16le(_)))
                ))
    {
        return Err(Refusal::not_native("stdin without a single raw audio output").into());
    }
    if args::stdin(&command.input)
        && command.stored.is_none()
        && !matches!(command.demuxer, Some(Demuxer::S16le(_)))
    {
        return Err(Refusal::not_native("encoded stdin without an owned replay file").into());
    }
    if capture.is_some()
        && (!command.more_inputs.is_empty()
            || command.muxer.frames()
            || matches!(command.demuxer, Some(Demuxer::S16le(_))))
    {
        return Err(Refusal::not_native("input capture without a native AAC encode").into());
    }
    #[cfg(not(feature = "transcode"))]
    avi::strict(&command, strict_safe)?;
    #[cfg(feature = "transcode")]
    if !matches!(
        command.muxer,
        Muxer::Wav | Muxer::S16le | Muxer::F32le | Muxer::Flac
    ) && !command.muxer.frames()
        && command.muxer != Muxer::Mpegts
    {
        encode::preflight(&command, strict_safe)?;
    }
    let input = PathBuf::from(&command.input);
    let (list, force) = match command.demuxer {
        #[cfg(feature = "transcode")]
        Some(Demuxer::S16le(format))
            if command.muxer == Muxer::Mp3 && args::stdout(&command.output) =>
        {
            return Ok(raw_audio::write_mp3(&command, format, strict_safe)?.into());
        }
        Some(Demuxer::S16le(format)) => {
            let written = if matches!(command.muxer, Muxer::S16le | Muxer::F32le) {
                raw_audio::write_raw(&command, format)
            } else {
                pcm::write_raw(&command, format)
            };
            return Ok(written?.into());
        }
        Some(Demuxer::Concat { safe }) => (Some(list(&input, safe)?), None),
        // Taken above.
        Some(Demuxer::RawVideo(_) | Demuxer::PngFiles(_)) => {
            return Err(Refusal::not_native("raw video input here").into());
        }
        Some(Demuxer::Isobmff) => (None, Some(crate::ffprobe::args::Container::Isobmff)),
        Some(Demuxer::Matroska) => (None, Some(crate::ffprobe::args::Container::Matroska)),
        None => (None, None),
    };
    if command.stored.is_none() {
        std::fs::metadata(&input).map_err(io)?;
    }
    for path in &command.more_inputs {
        std::fs::metadata(path).map_err(io)?;
    }
    // A pipe can be read once, and the fallback has to read it. A concat list
    // is read by now, but not the files it names.
    let media = (list.is_none() && command.stored.is_none()).then_some(input.as_path());
    let listed = list.iter().flatten().map(PathBuf::as_path);
    if media
        .into_iter()
        .chain(listed)
        .chain(command.more_inputs.iter().map(Path::new))
        .any(|path| std::fs::metadata(path).is_ok_and(|found| !found.is_file()))
    {
        return Err(Refusal::not_native("an input that is not a regular file").into());
    }
    let probed = list.as_ref().and_then(|l| l.first()).unwrap_or(&input);
    let mut file = if list.is_some() {
        FileSource::open(probed).map(args::Input::File)
    } else {
        command.open_input()
    }
    .map_err(WriteFailure::from)?;
    let size = coreav_isobmff::Source::len(&mut file).map_err(WriteFailure::from)?;
    let name = probed.display().to_string();
    let mut probed = crate::ffprobe::probe(&mut file, size, &name, force).map(|p| p.report);
    // The tags of a Matroska output. A long tag can hide the one that a map
    // selects by.
    let mut long_tags = None;
    let first_alone = command.more_inputs.is_empty()
        || matches!(&probed, Ok(report) if encodes_audio_alone(&command, report));
    if first_alone && needs_large_tags(&command, &probed) {
        let copy = probed
            .as_mut()
            .ok()
            .filter(|report| copies_to_matroska(&command, report));
        let copies = copy.is_some();
        // The chapters can be most of a report, and a copy takes them from the
        // second one.
        if let Some(report) = copy {
            report.chapters = Vec::new();
        }
        let large = crate::ffprobe::probe_limited(&mut file, size, &name, force, &large_tags());
        match large.map(|large| large.report) {
            Ok(large) if copies => long_tags = Some(large),
            Ok(large) if encodes_audio_alone(&command, &large) => probed = Ok(large),
            Ok(large) if probed.is_ok() => long_tags = Some(large),
            Err(_) if copies => {
                probed = crate::ffprobe::probe(&mut file, size, &name, force).map(|p| p.report);
            }
            _ => {}
        }
    }
    let mut report = probed.map_err(probe_failure)?;
    let mut covers = Vec::new();
    if list.is_none() && command.more_inputs.is_empty() {
        covers = list_covers(&command, &mut report, long_tags.as_mut(), &mut file)
            .map_err(WriteFailure::from)?;
    }
    let mut reports = vec![report];
    for path in &command.more_inputs {
        let size = std::fs::metadata(path).map_err(io)?.len();
        let mut source = FileSource::open(path).map_err(WriteFailure::from)?;
        reports.push(
            crate::ffprobe::probe(&mut source, size, path, None)
                .map_err(probe_failure)?
                .report,
        );
    }
    let hidden = list_mp4_covers(&command, &mut reports, &mut file, list.is_some())
        .map_err(WriteFailure::from)?;
    let reports = read.insert(reports).as_slice();
    // Before a map or an input is taken out of the command.
    let selected = SelectedCovers::new(&command, hidden.as_deref().unwrap_or(reports));
    #[cfg(feature = "native-h264-encoder")]
    let copies_video = native.is_none();
    #[cfg(all(feature = "transcode", not(feature = "native-h264-encoder")))]
    let copies_video = true;
    #[cfg(feature = "transcode")]
    if copies_video
        && !command.realtime
        && list.is_none()
        && capture.is_none()
        && image_capture.is_none()
        && let Some(mut job) = copied_video::plan(&command, reports)?
    {
        let covers = selected.leave_out(&mut job.left_out_covers);
        let document = copied_video::write(&command, reports, &job, strict_safe)?;
        return Ok(Written { document, covers });
    }
    if !command.more_inputs.is_empty() {
        let Some(maps) = first_input_encode(&command, reports)? else {
            let (mut job, mut corrected) =
                plan_admitted(reports, |reports| plan_inputs(&command, reports))?;
            let covers = selected.keep(&command, &mut job, corrected.as_mut());
            let document = write(&command, &job, corrected.as_ref())?;
            return Ok(Written { document, covers });
        };
        command.to_mut().maps = maps;
    }
    let Some(report) = reports.first() else {
        return Err(Refusal::not_native("a command without an input").into());
    };
    let (mut job, mut corrected) = plan_admitted(std::slice::from_ref(report), |reports| {
        let report = reports.first().unwrap_or(report);
        plan(&command, report, list.clone())
    })?;
    covers.extend(selected.keep(&command, &mut job, corrected.as_mut()));
    if (command.realtime || command.muxer == Muxer::Flv) && !matches!(job, Job::Transcode(_)) {
        return Err(Refusal::not_native("-re or FLV output without a video encode").into());
    }
    let from_matroska = format_name(report) == Some("matroska,webm");
    if let Some(tags) = match &mut job {
        Job::Transcode(job) if command.muxer.matroska().is_some() => Some(&mut job.source_tags),
        Job::Transcode(job)
            if from_matroska && command.muxer == Muxer::Mp4 && !command.without_tags =>
        {
            Some(&mut job.source_tags)
        }
        Job::Remux {
            matroska: true,
            tags,
            ..
        } => Some(tags),
        _ => None,
    } {
        let tagged = long_tags.as_ref().unwrap_or(report);
        *tags = Some(SourceTags {
            metadata: std::sync::Arc::new(source_tags(tagged)),
            incomplete: tagged.tags_incomplete,
        });
    }
    if let Job::Transcode(job) = &mut job
        && command.realtime
    {
        let mut packets =
            crate::ffprobe::probe(&mut file, size, &name, force).map_err(probe_failure)?;
        let time = read_time(&mut packets, job).map_err(probe_failure)?;
        job.pace = Some(time.ok_or_else(|| {
            Refusal::not_native("-re with a stream whose packets state no decode time")
        })?);
    }
    #[cfg(feature = "native-h264-encoder")]
    if native.is_some() && !matches!(job, Job::Transcode(_)) {
        return Err(Refusal::not_native("native H.264 requires video encoding").into());
    }
    if image_capture.is_some()
        && !matches!(
            job,
            Job::Frames {
                encoder: args::VideoEncoder::Png | args::VideoEncoder::Bmp,
                ..
            }
        )
    {
        return Err(Refusal::not_native("image capture requires a PNG or BMP frame job").into());
    }
    #[cfg(feature = "transcode")]
    if let Job::Avi { streams } = &job
        && streams
            .iter()
            .any(|(_, c, _)| *c == Codec::AviAudio(args::AviAudio::Mp3))
    {
        encode::authorize_audio(args::AudioEncoder::Libmp3lame, strict_safe)?;
    }
    #[cfg(feature = "thumbnail")]
    if let Job::Frames { video, encoder } = job {
        let document = frames::write(&command, video, encoder, report, strict_safe, image_capture)?;
        return Ok(Written { document, covers });
    }
    #[cfg(feature = "transcode")]
    if let Job::Transcode(transcode) = &job {
        #[cfg(feature = "native-h264-encoder")]
        if native.is_some() && !native_h264::source(report, transcode.video) {
            return Err(Refusal::not_native("the source is outside native H.264 limits").into());
        }
        if capture.is_some() && transcode.audio_encoder != Some(args::AudioEncoder::Aac) {
            return Err(Refusal::not_native("input capture without a native AAC encode").into());
        }
        let encoder = encode::encoder(transcode, strict_safe)?;
        let document = encode::write_inner(
            &command,
            report,
            transcode,
            encoder,
            strict_safe,
            capture,
            #[cfg(feature = "native-h264-encoder")]
            attempt,
        )?;
        return Ok(Written { document, covers });
    }
    #[cfg(feature = "native-h264-encoder")]
    if native.is_some() {
        return Err(Refusal::not_native("native H.264 requires video encoding").into());
    }
    if capture.is_some() {
        return Err(Refusal::not_native("input capture without a native AAC encode").into());
    }
    #[cfg(feature = "transcode")]
    if let Job::Ffv1 { video } = job {
        let document = ffv1::write(&command, report, video, strict_safe)?;
        return Ok(Written { document, covers });
    }
    #[cfg(feature = "transcode")]
    if let Job::AudioEncode {
        stream,
        encoder,
        chapters,
    } = job
    {
        let document = audio::write(&command, report, stream, encoder, &chapters, strict_safe)?;
        return Ok(Written { document, covers });
    }
    drop(file);
    for (job, first) in [(Some(&mut job), true), (corrected.as_mut(), false)] {
        if let Some(Job::MatroskaOutput { streams, .. }) = job {
            let left_out = bound_covers(report, streams);
            if streams.is_empty() {
                return Err(Refusal::not_native(
                    "only cover pictures that cannot be read or are over 16 MiB",
                )
                .into());
            }
            if first {
                covers.extend(left_out);
            }
        }
    }
    let source = long_tags
        .as_mut()
        .or_else(|| read.as_mut().and_then(|reports| reports.first_mut()));
    if let Some(source) = source {
        // Either copy can be the one that is written.
        let mut chapters = match corrected {
            Some(Job::MatroskaOutput { .. }) => source.chapters.clone(),
            _ => Vec::new(),
        };
        for job in [&mut job].into_iter().chain(corrected.as_mut()) {
            if let Job::MatroskaOutput {
                metadata,
                incomplete,
                origin,
                ..
            } = job
            {
                *incomplete = source.tags_incomplete || source.chapters_incomplete;
                *metadata = source_metadata(source, *origin);
                source.chapters = std::mem::take(&mut chapters);
            }
        }
    }
    let document = write(&command, &job, corrected.as_ref())?;
    Ok(Written { document, covers })
}

/// The warning about the chapters of `reports` that the output of `command`
/// lacks for a limit, where FFmpeg writes them: not in a join, in segments or in
/// HLS output. A copy into Matroska says so with its tags.
fn missing_chapters(command: &Command, reports: &[Report]) -> Option<&'static str> {
    let holds = matches!(
        command.muxer,
        Muxer::Mp4
            | Muxer::Ipod
            | Muxer::Mp3
            | Muxer::Ogg
            | Muxer::Opus
            | Muxer::Matroska
            | Muxer::MatroskaAudio
            | Muxer::Webm
    );
    let hidden = matches!(command.demuxer, Some(Demuxer::Concat { .. }))
        || command.hls.is_some()
        || command.without_tags;
    let report = with_chapters(reports).filter(|_| holds && !hidden)?;
    if !report.chapters_incomplete || copies_to_matroska(command, report) {
        return None;
    }
    Some(if report.chapters.is_empty() {
        NO_CHAPTERS
    } else {
        SOME_CHAPTERS
    })
}

/// Refuses audio encoded into MP4 or M4A from an input that its chapter track
/// keeps late: `ffmpeg` counts the start of a chapter track with an edit list,
/// so the whole input starts where that track does and its later sound and
/// pictures are not moved to 0. A copy of such an input keeps the late start as
/// `ffmpeg`'s does, the only one that starts elsewhere than without chapters.
/// `ffmpeg` starts encoded audio earlier there, by the encoder's priming.
fn audio_kept_late(command: &Command, reports: &[Report]) -> Result<(), Refusal> {
    if command.muxer != Muxer::Mp3 && with_chapters(reports).is_some_and(kept_late) {
        return Err(Refusal::not_native(
            "encoded audio of an input that starts later than its chapter track",
        ));
    }
    Ok(())
}

/// Whether a chapter track keeps the later start of the other streams.
fn kept_late(report: &Report) -> bool {
    report.streams.iter().any(is_chapter_track) && input_start(report) != copy_origin(report)
}

/// Refuses a copy that a chapter track keeps late where its chapters would not
/// be those of `ffmpeg`'s: it writes titles that are not valid UTF-8 as they
/// are stored, adds a character to one in UTF-16, and moves a chapter that does
/// not start after the one before it.
fn chapters_kept_late(reports: &[Report]) -> Result<(), Refusal> {
    let Some(report) = with_chapters(reports).filter(|report| kept_late(report)) else {
        return Ok(());
    };
    let starts = source_chapters(report, copy_origin(report)).map(|chapter| chapter.start_ns);
    if report.chapters_converted || !starts.is_sorted_by(|a, b| a < b) {
        return Err(Refusal::not_native(
            "titles or an order of chapters in an input that starts later than its chapter track",
        ));
    }
    Ok(())
}

/// Refuses to write only some of the chapters of `reports`.
fn whole_chapters(reports: &[Report]) -> Result<(), Refusal> {
    let some = |report: &Report| report.chapters_incomplete && !report.chapters.is_empty();
    if with_chapters(reports).is_some_and(some) {
        return Err(Refusal::not_native(
            "chapters over the limits of coreav ffprobe",
        ));
    }
    Ok(())
}

/// Notes where an MP4 output lacks tags of its source for their size.
fn note_missing_tags(command: &Command, incomplete: bool, left_out: usize) {
    if left_out > 0 || incomplete {
        command.lacks.add(NO_TAGS);
    }
}

/// Warns of what the outputs of a finished command lack, each kind once.
fn warn_of_what_lacks<'a>(outputs: impl IntoIterator<Item = &'a Command>) {
    let shown = outputs.into_iter().filter(|command| command.warnings);
    let mut printed = Vec::new();
    for warning in shown.flat_map(|command| command.lacks.get()) {
        if !printed.contains(&warning) {
            printed.push(warning);
            let _ = writeln!(std::io::stderr(), "{warning}");
        }
    }
}

/// Warns once for the outputs of a finished command, which share their source, of
/// the texts whose bytes FFmpeg keeps and CoreAV replaces.
fn warn_of_replaced_texts<'a>(outputs: impl IntoIterator<Item = &'a Command>) {
    let shown = outputs.into_iter().filter(|command| command.warnings);
    let count = shown.map(|command| command.replaced_texts.get()).max();
    if let Some(count) = count.filter(|count| *count > 0) {
        let texts = if count == 1 { "text has" } else { "texts have" };
        let _ = writeln!(
            std::io::stderr(),
            "coreav ffmpeg: warning: {count} {texts} the character U+FFFD in the output, in place of bytes that are not UTF-8"
        );
    }
}

/// Whether an MP4 file has other tags than those that every one states, or some
/// that were not read for their size.
fn has_file_tags(report: &Report) -> bool {
    let stated = [
        "major_brand",
        "minor_version",
        "compatible_brands",
        "encoder",
    ];
    let mut tags = report.format_tags.iter();
    report.iso_boxed_tags_unread || tags.any(|(key, _)| !stated.contains(&key.as_str()))
}

/// Whether `probed` lacks a tag for its size, or failed on a title, and the
/// output is in a container whose writer takes tags of any size.
fn needs_large_tags(command: &Command, probed: &Result<Report, Failure>) -> bool {
    let muxer = command.muxer;
    if matches!(muxer, Muxer::Mp4 | Muxer::Ipod) {
        return probed.as_ref().is_ok_and(|report| {
            let copied = muxer == Muxer::Mp4
                && !command.without_tags
                && format_name(report) == Some("matroska,webm");
            let encoded = command.map_metadata == args::MapMetadata::Default;
            report.tags_incomplete && (copied || encoded && encodes_audio_alone(command, report))
        });
    }
    if !(muxer == Muxer::Mp3 || muxer.ogg() || muxer.matroska().is_some()) {
        return false;
    }
    match probed {
        Ok(report) => {
            report.tags_incomplete
                && command.map_metadata == args::MapMetadata::Default
                && (muxer.matroska().is_some() || encodes_audio_alone(command, report))
        }
        Err(failure) => element_too_large(failure),
    }
}

/// Whether the output is encoded audio and nothing else. Other encodes plan
/// without the large tags, as tags they cannot keep would refuse the command.
fn encodes_audio_alone(command: &Command, report: &Report) -> bool {
    let pcm = |codec: &_| matches!(codec, Some(Codec::AviAudio(AviAudio::PcmS16)));
    every_codec(command, report, |codec| {
        matches!(codec, Some(Codec::Audio(_)))
    }) || command.muxer == Muxer::Mp4 && every_codec(command, report, pcm)
}

/// Whether the output is a copy whose writer keeps every tag.
fn copies_to_matroska(command: &Command, report: &Report) -> bool {
    command.muxer.matroska().is_some()
        && every_codec(command, report, |codec| matches!(codec, Some(Codec::Copy)))
}

/// What a copy that starts at `origin` keeps of the source beside its streams. The chapters move out
/// of the report, which can hold 16 MiB of tags.
fn source_metadata(report: &mut Report, origin: Rational) -> SourceMetadata {
    SourceMetadata {
        chapters: std::mem::take(&mut report.chapters)
            .into_iter()
            .filter_map(|chapter| source_chapter(chapter, origin))
            .collect(),
        ..source_tags(report)
    }
}

/// The tags of the source, and what its streams are for.
fn source_tags(report: &Report) -> SourceMetadata {
    let streams = report.streams.iter().enumerate().map(|(index, stream)| {
        let set = |name: &str| {
            let mut flags = stream.disposition.iter();
            flags.any(|(key, value)| *key == name && matches!(value, Value::Int(1)))
        };
        SourceStream {
            tags: stream.tags.clone(),
            flags: coreav_mkv::write::Flags {
                default: set("default"),
                forced: set("forced"),
                hearing_impaired: set("hearing_impaired"),
                visual_impaired: set("visual_impaired"),
                original: match (set("original"), set("dub")) {
                    (true, false) => Some(true),
                    (false, true) => Some(false),
                    _ => None,
                },
                commentary: set("comment"),
            },
            size: picture(stream),
            shape: shape(stream),
            cover: source_cover(report, index),
        }
    });
    SourceMetadata {
        streams: streams.collect(),
        tags: report.format_tags.clone(),
        chapters: Vec::new(),
        replaced_texts: report.replaced_texts.clone(),
    }
}

/// Where the stream at `index` is a cover picture that a copy can take from the
/// file.
fn source_cover(report: &Report, index: usize) -> Option<SourceCover> {
    let place = report.cover(index);
    let place = place.filter(|place| place.in_file && place.readable)?;
    let png = codec_name(report.streams.get(index)?) == Some("png");
    Some(SourceCover {
        codec: if png {
            coreav_mkv::write::CodecId::Png
        } else {
            coreav_mkv::write::CodecId::Mjpeg
        },
        offset: place.offset,
        size: place.size,
        colour: coreav_isobmff::Color {
            primaries: place.srgb.then_some(1),
            transfer: place.srgb.then_some(13),
            matrix: Some(if png { 0 } else { 5 }),
            full_range: Some(true),
        },
    })
}

fn codec_name(stream: &Stream) -> Option<&str> {
    let mut entries = stream.entries.iter();
    entries.find_map(|(key, value)| match value {
        Value::Str(name) if *key == "codec_name" => Some(name.as_str()),
        _ => None,
    })
}

/// Why an output lacks a cover picture without a JPEG or PNG header.
const UNREADABLE: &str = "it could not be read";

/// Why an output lacks one of its cover pictures.
const PAST_LIMIT: &str = "the output holds up to 16 MiB of pictures";

/// The most bytes of cover pictures in one output.
const COVER_BYTES: u64 = 16 << 20;

/// Lists every cover picture in the reports where the output is a Matroska
/// copy, which holds them. Returns those that another Matroska or WebM output
/// leaves out though the command selects them.
fn list_covers(
    command: &Command,
    report: &mut Report,
    long_tags: Option<&mut Report>,
    source: &mut impl coreav_isobmff::Source,
) -> Result<Vec<LeftOutCover>, coreav_isobmff::Error> {
    if report.unlisted_covers.is_empty() || command.muxer.matroska().is_none() {
        return Ok(Vec::new());
    }
    let unlisted = report.unlisted_covers.iter().map(|cover| cover.offset);
    let unlisted: HashSet<u64> = unlisted.collect();
    let mut listed = report.clone();
    crate::ffprobe::list_all_covers(&mut listed, source)?;
    if command.muxer.matroska() == Some(coreav_mkv::DocType::Matroska)
        && copies_to_matroska(command, &listed)
    {
        *report = listed;
        if let Some(report) = long_tags {
            crate::ffprobe::list_all_covers(report, source)?;
        }
        return Ok(Vec::new());
    }
    // The command is refused where a picture that it selects has no codec.
    let selected = select(command, &listed.streams).ok();
    let covers = listed.covers.iter().filter(|(stream, place)| {
        let selected = selected.as_ref();
        selected.is_none_or(|selected| selected.contains(stream))
            && unlisted.contains(&place.offset)
    });
    let why = "only a copy of every stream into Matroska keeps it";
    Ok(covers
        .filter_map(|(stream, _)| LeftOutCover::of(&listed, *stream, why))
        .collect())
}

/// Takes the cover pictures that cannot be read and those past [`COVER_BYTES`]
/// out of `streams`.
fn bound_covers(report: &Report, streams: &mut Vec<usize>) -> Vec<LeftOutCover> {
    let mut left = COVER_BYTES;
    let mut left_out = Vec::new();
    streams.retain(|index| {
        let Some(place) = report.cover(*index) else {
            return true;
        };
        if !place.readable {
            left_out.extend(LeftOutCover::of(report, *index, UNREADABLE));
            return false;
        }
        let rest = left.checked_sub(place.size);
        left = rest.unwrap_or(left);
        if rest.is_none() {
            left_out.extend(LeftOutCover::of(report, *index, PAST_LIMIT));
        }
        rest.is_some()
    });
    left_out
}

/// Lists every cover picture in the reports of an MP4 or M4A output. Returns
/// the reports with all of them for a command that runs natively only as if
/// those that the reader leaves out were not there.
fn list_mp4_covers(
    command: &Command,
    reports: &mut Vec<Report>,
    source: &mut impl coreav_isobmff::Source,
    joined: bool,
) -> Result<Option<Vec<Report>>, coreav_isobmff::Error> {
    if !matches!(command.muxer, Muxer::Mp4 | Muxer::Ipod | Muxer::Segment)
        || reports
            .iter()
            .all(|report| report.unlisted_covers.is_empty())
    {
        return Ok(None);
    }
    let mut listed = reports.clone();
    if let Some((first, others)) = listed.split_first_mut() {
        crate::ffprobe::list_all_covers(first, source)?;
        for (report, path) in others.iter_mut().zip(&command.more_inputs) {
            crate::ffprobe::list_all_covers(report, &mut FileSource::open(path)?)?;
        }
    }
    // A map can name only a picture that the reader leaves out.
    let (streams, ranges) = input_streams(reports);
    let selected = mapped_streams(command, &streams, &ranges, usize::MAX);
    let pictures = |i: &usize| streams.get(*i).is_some_and(|s| s.attached_pic);
    if matches!(&selected, Ok(selected) if !selected.iter().any(pictures)) {
        // Without the pictures left out, the command selects none.
        for (_, place) in listed.iter_mut().flat_map(|report| &mut report.covers) {
            place.listed = false;
        }
    }
    let unmatched = matches!(selected, Err(Refusal::Usage(_)));
    if !joined && (unmatched || runs_natively(command, &listed)) {
        *reports = listed;
        return Ok(None);
    }
    Ok(Some(listed))
}

/// Whether a command with an MP4 or M4A output has a native job.
fn runs_natively(command: &Command, reports: &[Report]) -> bool {
    #[cfg(feature = "transcode")]
    match copied_video::plan(command, reports) {
        Ok(None) => {}
        job => return job.is_ok(),
    }
    let mut command = Cow::Borrowed(command);
    if !command.more_inputs.is_empty() {
        match first_input_encode(&command, reports) {
            Ok(Some(maps)) => command.to_mut().maps = maps,
            Ok(None) => {
                return plan_admitted(reports, |reports| plan_inputs(&command, reports)).is_ok();
            }
            Err(_) => return false,
        }
    }
    let Some(report) = reports.first() else {
        return false;
    };
    let job = plan_admitted(std::slice::from_ref(report), |reports| {
        plan(&command, reports.first().unwrap_or(report), None)
    });
    job.is_ok()
}

/// The cover pictures that a command selects for an MP4 or M4A output. What the
/// output keeps of them and what a warning names are both decided here.
struct SelectedCovers<'a> {
    /// The inputs, with all of their cover pictures.
    reports: &'a [Report],
    /// The inputs of the selected ones, and their places in the lists there.
    covers: Vec<(usize, usize)>,
}

impl<'a> SelectedCovers<'a> {
    /// Those that `ffmpeg` selects, also for a command that is native only
    /// without some of them.
    fn new(command: &Command, reports: &'a [Report]) -> Self {
        let mut covers = Vec::new();
        if reports.iter().any(|report| !report.covers.is_empty()) {
            let (streams, ranges) = input_streams(reports);
            let selected = mapped_streams(command, &streams, &ranges, usize::MAX);
            let selected: HashSet<usize> = selected.into_iter().flatten().collect();
            for (input, (report, range)) in reports.iter().zip(&ranges).enumerate() {
                let places = report.covers.iter().enumerate();
                let places = places
                    .filter(|(_, (stream, _))| selected.contains(&(range.start + stream)))
                    .map(|(index, _)| (input, index));
                covers.extend(places);
            }
        }
        Self { reports, covers }
    }

    /// Has `job`, and `corrected`, keep up to [`COVER_BYTES`] of those of the
    /// first input. Returns those that the output of `job` lacks.
    fn keep(
        &self,
        command: &Command,
        job: &mut Job,
        corrected: Option<&mut Job>,
    ) -> Vec<LeftOutCover> {
        if !matches!(command.muxer, Muxer::Mp4 | Muxer::Ipod | Muxer::Segment) {
            return Vec::new();
        }
        if let Some(corrected) = corrected {
            self.keep(command, corrected, None);
        }
        let why = match job {
            Job::Remux {
                left_out_covers, ..
            }
            | Job::RemuxInputs {
                left_out_covers, ..
            }
            | Job::Transcode(TranscodeJob {
                left_out_covers, ..
            }) => return self.leave_out(left_out_covers),
            Job::ExtractAudio {
                covers,
                metadata: HeaderMetadata::Copy,
                ..
            } => return self.keep_beside_audio(covers),
            Job::ExtractAudio { .. } => "the copy leaves the source's metadata out",
            Job::Clip(..) | Job::AudioClip(..) | Job::Split(_) => "a cut copy keeps none",
            Job::Join { .. } => "a join keeps none",
            Job::AudioEncode { .. } => "an audio encode keeps none",
            Job::Mpegts(..)
            | Job::RawAudio(_)
            | Job::Avi { .. }
            | Job::Pcm { .. }
            | Job::MatroskaOutput { .. }
            | Job::Ffv1 { .. }
            | Job::Frames { .. } => "the output keeps none",
        };
        let covers = self.covers.iter();
        covers
            .filter_map(|cover| LeftOutCover::at(self.reports, *cover, why))
            .collect()
    }

    /// Takes those past the limit out of the `covers` that an audio stream is
    /// extracted with.
    fn keep_beside_audio(&self, covers: &mut Vec<u64>) -> Vec<LeftOutCover> {
        let (over, mut gone) = self.over();
        covers.retain(|offset| !over.contains(offset));
        // The job is without those that the command would encode.
        let copied: HashSet<u64> = covers.iter().copied().collect();
        for cover in &mut gone {
            if cover.kept.is_some_and(|at| !copied.contains(&at)) {
                cover.kept = None;
                cover.why = "only a copy of every stream keeps it";
            }
        }
        gone
    }

    /// Makes `left_out` the cover pictures of the first input that are not
    /// selected, or that the output cannot hold.
    fn leave_out(&self, left_out: &mut Vec<u64>) -> Vec<LeftOutCover> {
        let (over, gone) = self.over();
        let first = self.reports.first().map(|report| report.covers.as_slice());
        let kept: HashSet<usize> = self
            .covers
            .iter()
            .filter(|(input, _)| *input == 0)
            .map(|(_, index)| *index)
            .collect();
        let places = first.unwrap_or_default().iter().enumerate();
        *left_out = places
            .filter(|(index, (_, place))| !kept.contains(index) || over.contains(&place.offset))
            .map(|(_, (_, place))| place.offset)
            .collect();
        gone
    }

    /// Where the pictures of the first input start that are past
    /// [`COVER_BYTES`], and every one that the output lacks: these, those of
    /// other inputs and those that the file does not hold as they are.
    fn over(&self) -> (HashSet<u64>, Vec<LeftOutCover>) {
        let mut left = COVER_BYTES;
        let mut over = HashSet::new();
        let mut gone = Vec::new();
        for cover in &self.covers {
            let (input, index) = *cover;
            let report = self.reports.get(input);
            let Some((_, place)) = report.and_then(|report| report.covers.get(index)) else {
                continue;
            };
            let rest = left.checked_sub(place.size);
            let mut kept = None;
            let why = if input > 0 {
                "the output has the metadata of the first input"
            } else if !place.in_file {
                "the source's movie box is compressed"
            } else if let Some(rest) = rest {
                left = rest;
                kept = Some(place.offset);
                "the metadata around it cannot be copied"
            } else {
                over.insert(place.offset);
                PAST_LIMIT
            };
            let cover = LeftOutCover::at(self.reports, *cover, why);
            gone.extend(cover.map(|cover| LeftOutCover { kept, ..cover }));
        }
        (over, gone)
    }
}

/// A cover picture that the command selects and the output lacks.
struct LeftOutCover {
    /// Where it starts in the source, when the output lacks it only if the
    /// writer leaves out the metadata box around it ([`with_uncopied`]).
    kept: Option<u64>,
    input: usize,
    stream: usize,
    /// Its codec and size, unless it cannot be read.
    shape: Option<String>,
    bytes: u64,
    why: &'static str,
}

impl LeftOutCover {
    fn of(report: &Report, stream: usize, why: &'static str) -> Option<Self> {
        let index = report
            .covers
            .binary_search_by_key(&stream, |(i, _)| *i)
            .ok()?;
        let (_, place) = report.covers.get(index)?;
        let why = if place.readable { why } else { UNREADABLE };
        Self::at(std::slice::from_ref(report), (0, index), why)
    }

    /// The one at `index` of the covers of the input `input`.
    fn at(reports: &[Report], (input, index): (usize, usize), why: &'static str) -> Option<Self> {
        let report = reports.get(input)?;
        let (stream, place) = report.covers.get(index)?;
        let picture = report.streams.get(*stream)?;
        let codec = codec_name(picture)?;
        let (width, height) = (int(picture, "width"), int(picture, "height"));
        Some(Self {
            kept: None,
            input,
            stream: *stream,
            shape: place
                .readable
                .then(|| format!("{codec}, {width}x{height}, ")),
            bytes: place.size,
            why,
        })
    }
}

/// The most cover pictures that warnings name.
const NAMED_COVERS: usize = 5;

/// `document` with the places of the metadata boxes that the writer left out.
fn with_uncopied(document: serde_json::Value, boxes: &[std::ops::Range<u64>]) -> serde_json::Value {
    let mut document = match document {
        serde_json::Value::Object(document) => document,
        other if boxes.is_empty() => return other,
        _ => serde_json::Map::new(),
    };
    if !boxes.is_empty() {
        let places = boxes
            .iter()
            .map(|place| serde_json::json!([place.start, place.end]));
        document.insert(UNCOPIED.to_owned(), places.collect());
    }
    document.into()
}

const UNCOPIED: &str = "uncopied_metadata";

/// `document` with a note that the output lacks a metadata box of the source for
/// its size, if it does.
fn with_too_large(document: serde_json::Value, too_large: bool) -> serde_json::Value {
    match document {
        serde_json::Value::Object(mut document) if too_large => {
            document.insert(TOO_LARGE.to_owned(), too_large.into());
            document.into()
        }
        document => document,
    }
}

const TOO_LARGE: &str = "metadata_too_large";

/// Names those of `covers` that the output lacks, of which `written` is what the
/// writer says.
fn warn_of_covers(covers: &[LeftOutCover], written: &serde_json::Value) {
    let boxes = written.get(UNCOPIED).and_then(serde_json::Value::as_array);
    let boxes = boxes.into_iter().flatten().filter_map(|place| {
        let end = |index| place.get(index).and_then(serde_json::Value::as_u64);
        Some((end(0)?, end(1)?))
    });
    // By their starts, each to the end of the last box around it.
    let mut boxes: BTreeMap<u64, u64> = boxes.collect();
    let mut last = 0;
    for end in boxes.values_mut() {
        last = last.max(*end);
        *end = last;
    }
    let uncopied = |at: u64| {
        let before = boxes.range(..=at).next_back();
        before.is_some_and(|(_, end)| at < *end)
    };
    let covers: Vec<_> = covers
        .iter()
        .filter(|cover| cover.kept.is_none_or(uncopied))
        .collect();
    let mut out = std::io::stderr();
    for cover in covers.iter().take(NAMED_COVERS) {
        let LeftOutCover {
            input,
            stream,
            shape,
            bytes,
            why,
            kept: _,
        } = cover;
        let shape = shape.as_deref().unwrap_or_default();
        let _ = writeln!(
            out,
            "coreav ffmpeg: warning: the cover picture in stream #{input}:{stream} ({shape}{bytes} bytes) is not in the output: {why}"
        );
    }
    let more = covers.len().saturating_sub(NAMED_COVERS);
    if more > 0 {
        let _ = writeln!(
            out,
            "coreav ffmpeg: warning: {more} more cover pictures are not in the output"
        );
    }
}

/// The chapters of an MP4 or M4A copy that starts at `origin`.
fn mp4_chapters(report: &Report, origin: Rational) -> Vec<Chapter> {
    source_chapters(report, origin)
        .map(|chapter| mp4_chapter(&chapter, &report.replaced_texts))
        .collect()
}

/// The chapters of `report` with their times from `origin` on.
fn source_chapters(report: &Report, origin: Rational) -> impl Iterator<Item = SourceChapter> {
    let chapters = report.chapters.iter().cloned();
    chapters.filter_map(move |chapter| source_chapter(chapter, origin))
}

/// A chapter for MP4 or M4A output of a source with these `replaced` texts.
fn mp4_chapter(chapter: &SourceChapter, replaced: &coreav_mkv::ReplacedTexts) -> Chapter {
    let shared = chapter.shared_tags.iter().flat_map(|tags| tags.iter());
    let mut tags = chapter.tags.iter().chain(shared);
    let title = tags.find(|(key, _)| key.eq_ignore_ascii_case("title"));
    Chapter {
        start_ns: chapter.start_ns,
        end_ns: chapter.end_ns,
        title: title.map(|(_, title)| title.clone()),
        replaced: title.is_some_and(|(_, title)| replaced.contains(title)),
    }
}

/// A chapter with its times in nanoseconds from `origin` on, unless it ends
/// before that. One that starts before it starts there, as `ffmpeg` has it.
fn source_chapter(chapter: crate::ffprobe::Chapter, origin: Rational) -> Option<SourceChapter> {
    let (start_ns, end_ns) = chapter_times(&chapter, origin)?;
    let mut entries = chapter.entries.iter();
    let id = entries.find_map(|(key, value)| match value {
        Value::Int(id) if *key == "id" => Some(*id),
        _ => None,
    });
    Some(SourceChapter {
        id: u64::from_ne_bytes(id.unwrap_or_default().to_ne_bytes()),
        start_ns,
        end_ns,
        tags: chapter.tags,
        shared_tags: chapter.shared_tags,
    })
}

/// The start and end of [`source_chapter`].
fn chapter_times(chapter: &crate::ffprobe::Chapter, origin: Rational) -> Option<(u64, u64)> {
    let entry = |name: &str| {
        let mut entries = chapter.entries.iter();
        entries.find_map(|(key, value)| (*key == name).then_some(value))
    };
    let int = |name: &str| match entry(name) {
        Some(Value::Int(value)) => Some(*value),
        _ => None,
    };
    let Some(Value::Str(base)) = entry("time_base") else {
        return None;
    };
    let ticks = base
        .strip_prefix("1/")?
        .parse::<i128>()
        .ok()
        .filter(|n| *n > 0)?;
    let origin = Rational::new(origin.num.checked_mul(ticks)?, origin.den)?.round();
    let ns = |time: i128| {
        let time = time.checked_mul(1_000_000_000)?.checked_add(ticks / 2)?;
        u64::try_from(time.div_euclid(ticks)).ok()
    };
    let (start, end) = (i128::from(int("start")?), i128::from(int("end")?));
    let start_ns = ns(start.checked_sub(origin)?.max(0))?;
    let end_ns = ns(end.checked_sub(origin)?)?;
    (start >= 0 && end >= start).then_some((start_ns, end_ns))
}

fn every_codec(command: &Command, report: &Report, is: fn(&Option<Codec>) -> bool) -> bool {
    let Ok(selected) = select(command, &report.streams) else {
        return false;
    };
    let output: Vec<_> = selected
        .iter()
        .filter_map(|&index| Some((index, report.streams.get(index)?)))
        .collect();
    codecs(command, &output).iter().all(is)
}

fn probe_failure(failure: Failure) -> Stop {
    match failure {
        Failure::Unsupported(reason) => Refusal::NotNative(NotNative::property(
            "an unsupported input container or presentation",
            format!("not supported by coreav ffmpeg: {reason}"),
        ))
        .into(),
        failure if element_too_large(&failure) => Refusal::not_native(
            "a Matroska source with an element over 1 MiB, such as a long title",
        )
        .into(),
        failure => Stop::Failed(WriteFailure::Rejected(failure)),
    }
}

/// The files a concat list names (`crate::concat::read`). A directive or a
/// path `ffmpeg` reads differently is not native; a list `ffmpeg` fails
/// too is rejected.
fn list(path: &Path, safe: bool) -> Result<Vec<PathBuf>, Stop> {
    use crate::concat::ListError;
    crate::concat::read(path, safe).map_err(|error| match error {
        ListError::Directive { known: true, .. }
        | ListError::Version { .. }
        | ListError::Protocol { .. }
        | ListError::TooLarge => Stop::Refused(Refusal::NotNative(NotNative::property(
            "a concat list other than local files",
            format!("not supported by coreav ffmpeg: {error}"),
        ))),
        ListError::Io(kind) => Stop::Failed(WriteFailure::Rejected(Failure::Io(kind))),
        ListError::Directive { known: false, .. }
        | ListError::Read(_)
        | ListError::NoPath { .. }
        | ListError::Unsafe { .. }
        | ListError::Empty => Stop::Failed(WriteFailure::Object {
            json: serde_json::json!({
                "schema": "coreav.error/1",
                "kind": "invalid_structure",
                "limit": null,
                "offset": null,
                "message": error.to_string(),
            }),
            io: false,
        }),
    })
}

/// The writer and options for `command` on the input `report` describes,
/// or on the first file of the concat list `list` when the input is one:
/// the streams of that file, as the concat demuxer exposes them, with
/// every disposition flag cleared (black box: `ffprobe` of the list).
pub fn plan(
    command: &Command,
    report: &Report,
    list: Option<Vec<PathBuf>>,
) -> Result<Job, Refusal> {
    if command.frames.limit.is_some()
        && !command.muxer.frames()
        && !matches!(
            format_name(report),
            Some("mov,mp4,m4a,3gp,3g2,mj2" | "matroska,webm")
        )
    {
        return Err(Refusal::not_native(
            "image and raw-video options on another output",
        ));
    }
    let container = match format_name(report) {
        Some("flac") if matches!(command.muxer, Muxer::S16le | Muxer::F32le) => {
            let selected = select(command, &report.streams)?;
            return raw_audio::plan(command, report, &selected, list.is_some()).map(Job::RawAudio);
        }
        Some("wav")
            if matches!(
                command.muxer,
                Muxer::Wav | Muxer::S16le | Muxer::F32le | Muxer::Mp4
            ) =>
        {
            let selected = select(command, &report.streams)?;
            return raw_audio::plan(command, report, &selected, list.is_some()).map(Job::RawAudio);
        }
        Some("mov,mp4,m4a,3gp,3g2,mj2") => Container::Isobmff,
        Some("matroska,webm") => Container::Matroska,
        Some("mpegts") => {
            return Err(Refusal::not_native(
                "copying from an MPEG-TS input (no writer of CoreAV reads one)",
            ));
        }
        _ => return Err(Refusal::not_native("an input of this container")),
    };
    let exposed: Vec<Stream>;
    let streams = if list.is_some() {
        exposed = report
            .streams
            .iter()
            .cloned()
            .map(|mut stream| {
                stream.attached_pic = false;
                for (_, value) in &mut stream.disposition {
                    *value = Value::Int(0);
                }
                stream
            })
            .collect();
        &exposed
    } else {
        &report.streams
    };
    let selected = select(command, streams)?;
    let selected = without_chapter_tracks(command, std::slice::from_ref(report), selected);
    if command.muxer == Muxer::Wav
        && selected.len() == 1
        && selected
            .first()
            .and_then(|index| report.streams.get(*index))
            .is_some_and(|stream| {
                stream.entries.iter().any(|(key, value)| {
                    *key == "codec_name" && matches!(value, Value::Str(name) if name == "aac")
                })
            })
    {
        return raw_audio::plan(command, report, &selected, list.is_some()).map(Job::RawAudio);
    }
    if matches!(command.muxer, Muxer::S16le | Muxer::F32le)
        && !raw_audio::legacy(command, report, &selected)
    {
        return raw_audio::plan(command, report, &selected, list.is_some()).map(Job::RawAudio);
    }
    if command.muxer == Muxer::Wav && args::stdout(&command.output) {
        return Err(Refusal::not_native(
            "WAV stdout requires qualified AAC decode tolerance",
        ));
    }
    if command.muxer == Muxer::Avi {
        return avi::job(command, report, &selected, list.is_some());
    }
    if matches!(command.muxer, Muxer::Wav | Muxer::S16le | Muxer::Flac) {
        return pcm::plan(command, report, &selected, list.is_some());
    }
    let opus_alone = opus_in_matroska(command, streams, &selected);
    if command.muxer.matroska().is_some() && args::stdout(&command.output) && !opus_alone {
        return Err(Refusal::not_native("an output to a pipe"));
    }
    if !matches!(command.muxer, Muxer::Ipod | Muxer::Mp3) && !command.muxer.ogg() && !opus_alone {
        match command.map_metadata {
            MapMetadata::Default => {}
            MapMetadata::Strip => {
                return Err(Refusal::not_native(
                    "-map_metadata -1 on another output than an M4A file",
                ));
            }
            MapMetadata::Stream(_) => {
                return Err(Refusal::not_native(
                    "-map_metadata from a stream on another output than an M4A file",
                ));
            }
        }
    }
    if command.muxer.frames() {
        let unscaled = |size: &String| {
            selected
                .iter()
                .flat_map(|i| sizes(report, *i))
                .any(|(w, h)| *size == format!("{w}x{h}") || *size == format!("{h}x{w}"))
        };
        let size = (command.encoding.size.clone())
            .filter(|size| command.muxer != Muxer::Rawvideo || !unscaled(size));
        if (args::Encoding {
            pixel_format: None,
            size,
            threads: None,
            ..command.encoding.clone()
        }) != args::Encoding::default()
        {
            return Err(Refusal::not_native(
                "encoder settings or filters on image and raw output",
            ));
        }
        if list.is_some() {
            return Err(Refusal::not_native(
                "image or raw output from a concat list",
            ));
        }
        let output: Vec<_> = selected
            .iter()
            .filter_map(|i| streams.get(*i).map(|s| (*i, s)))
            .collect();
        return match (output.as_slice(), codecs(command, &output).as_slice()) {
            ([(video, stream)], [Some(Codec::Video(encoder))])
                if stream.kind == StreamKind::Video =>
            {
                if command.muxer == Muxer::Yuv4mpeg && *encoder != args::VideoEncoder::Rawvideo {
                    return Err(Refusal::not_native(
                        "YUV4MPEG output with a compressed codec",
                    ));
                }
                if command.muxer == Muxer::Image2Pipe && *encoder == args::VideoEncoder::Rawvideo {
                    return Err(Refusal::not_native(
                        "image2pipe output with a codec other than png or bmp",
                    ));
                }
                Ok(Job::Frames {
                    video: *video,
                    encoder: *encoder,
                })
            }
            _ => Err(Refusal::not_native(
                "image or raw output other than one encoded video stream",
            )),
        };
    }
    if command
        .codecs
        .iter()
        .any(|(_, c)| matches!(c, Codec::Video(_)))
    {
        return Err(Refusal::not_native(
            "an image or raw codec in this container",
        ));
    }
    let cover = |i: usize| report.cover(i).is_some();
    let kind = |i: usize| streams.get(i).map(|s| s.kind);
    let of = |k: StreamKind| {
        selected
            .iter()
            .copied()
            .filter(move |i| kind(*i) == Some(k))
    };
    let one_video_one_audio = || {
        let videos: Vec<usize> = of(StreamKind::Video).filter(|i| !cover(*i)).collect();
        let audios: Vec<usize> = of(StreamKind::Audio).collect();
        match (videos.as_slice(), audios.as_slice()) {
            _ if videos.len() + audios.len() != selected.len() => Err(Refusal::not_native(
                "a clip or a segment of other streams than one video and one audio stream",
            )),
            ([_], [audio]) if selected.first() == Some(audio) => {
                Err(Refusal::not_native(AUDIO_FIRST))
            }
            ([video], [audio]) => Ok((*video, AudioChoice::Stream(*audio))),
            ([video], []) => Ok((*video, AudioChoice::None)),
            ([], _) => Err(Refusal::not_native("a segment without video")),
            _ => Err(Refusal::not_native(
                "a clip or a segment of more than one video or audio stream",
            )),
        }
    };
    let trims = command.input_seek.is_some()
        || command.input_duration.is_some()
        || command.input_until.is_some()
        || command.seek.is_some()
        || command.duration.is_some()
        || command.until.is_some();
    let output: Vec<(usize, &Stream)> = selected
        .iter()
        .filter_map(|i| streams.get(*i).map(|s| (*i, s)))
        .collect();
    let decided = codecs(command, &output);
    if (command.frames.limit.is_some() || command.frames.rate.is_some())
        && !command.muxer.frames()
        && (!decided.contains(&Some(Codec::Libx264)) || decided.contains(&Some(Codec::Ffv1)))
    {
        return Err(Refusal::not_native(
            "image and raw-video options on another output",
        ));
    }
    if command.muxer == Muxer::Mpegts {
        return ts::plan(
            command,
            report,
            &output,
            &decided,
            container,
            list.is_some(),
            trims,
        );
    }
    if decided.contains(&Some(Codec::AviAudio(AviAudio::PcmS16))) {
        if command.muxer == Muxer::Mp4
            && matches!(output.as_slice(), [(_, stream)] if stream.kind == StreamKind::Audio)
        {
            return raw_audio::plan(command, report, &selected, list.is_some()).map(Job::RawAudio);
        }
        if command.muxer != Muxer::Mp4 {
            return Err(Refusal::not_native(
                "pcm_s16le outside WAV or raw s16le output",
            ));
        }
        if !decided.contains(&Some(Codec::Libx264)) {
            return Err(Refusal::not_native(
                "pcm_s16le in MP4 beside a stream other than video encoded with libx264",
            ));
        }
    } else {
        non_pcm_audio_options(command, &output, &decided)?;
    }
    if decided.contains(&Some(Codec::Flac)) {
        return Err(Refusal::not_native("FLAC encoding outside FLAC output"));
    }
    let coded = |wanted: Codec| -> Vec<usize> {
        output
            .iter()
            .zip(&decided)
            .filter(|(_, codec)| **codec == Some(wanted))
            .map(|((index, _), _)| *index)
            .collect()
    };
    let encoded = coded(Codec::Libx264);
    if decided.contains(&Some(Codec::Ffv1)) {
        return ffv1::plan(command, report, &output, &decided, list.is_some(), trims);
    }
    let audio_encoded: Vec<(usize, args::AudioEncoder)> = output
        .iter()
        .zip(&decided)
        .filter_map(|((index, _), codec)| match codec {
            Some(Codec::Audio(encoder)) => Some((*index, *encoder)),
            _ => None,
        })
        .collect();
    let pcm = coded(Codec::AviAudio(AviAudio::PcmS16));
    if list.is_some() && (!encoded.is_empty() || !audio_encoded.is_empty()) {
        return Err(Refusal::not_native("encoding the files of a concat list"));
    }
    if !encoded.is_empty() {
        return transcode_job(
            command,
            report,
            container,
            &output,
            &encoded,
            &audio_encoded,
            &pcm,
            trims,
        );
    }
    if !audio_encoded.is_empty() {
        return audio::plan(command, report, &output, &audio_encoded, trims);
    }
    if command.muxer == Muxer::Mp3 {
        return Err(Refusal::not_native(
            "MP3 output without libmp3lame encoding",
        ));
    }
    if command.muxer.ogg() {
        return Err(Refusal::not_native("Ogg output without libopus encoding"));
    }
    if (args::Encoding {
        threads: None,
        ..command.encoding.clone()
    }) != args::Encoding::default()
    {
        return Err(Refusal::not_native(
            "encoder options while every selected stream is copied",
        ));
    }
    if let Some(paths) = list {
        if container != Container::Isobmff {
            return Err(Refusal::not_native("joining Matroska or WebM files"));
        }
        if trims || command.muxer != Muxer::Mp4 {
            return Err(Refusal::not_native(
                "a join that also seeks, trims, segments or writes M4A",
            ));
        }
        if !selected.iter().any(|i| kind(*i) == Some(StreamKind::Video)) {
            return Err(Refusal::not_native("a join without video"));
        }
        let (video, audio) = match selected.as_slice() {
            [v] if kind(*v) == Some(StreamKind::Video) => (*v, JoinAudio::None),
            [v, a]
                if kind(*v) == Some(StreamKind::Video) && kind(*a) == Some(StreamKind::Audio) =>
            {
                (*v, JoinAudio::Stream(*a))
            }
            [a, v]
                if kind(*v) == Some(StreamKind::Video) && kind(*a) == Some(StreamKind::Audio) =>
            {
                return Err(Refusal::not_native(AUDIO_FIRST));
            }
            _ => {
                return Err(Refusal::not_native(
                    "a join of other streams than one video and at most one audio stream",
                ));
            }
        };
        if command.aac_filter
            && let JoinAudio::Stream(index) = audio
            && !report.streams.get(index).is_some_and(|stream| {
                stream.entries.iter().any(|(key, value)| {
                    *key == "codec_name" && matches!(value, Value::Str(name) if name == "aac")
                })
            })
        {
            return Err(Refusal::not_native(
                "bitstream filters: aac_adtstoasc on audio other than AAC",
            ));
        }
        return Ok(Job::Join {
            paths,
            video,
            audio,
        });
    }
    if command.muxer == Muxer::Segment {
        if trims {
            return Err(Refusal::not_native(
                "a segmented output that also seeks or trims",
            ));
        }
        if container != Container::Isobmff {
            return Err(Refusal::not_native("segmenting a Matroska or WebM input"));
        }
        if Pattern::parse(&command.output).is_none() {
            return Err(Refusal::not_native("a segment name without one %d or %0Nd"));
        }
        let (video, audio) = one_video_one_audio()?;
        return Ok(Job::Split(SplitOptions {
            video: VideoChoice::Stream(video),
            audio,
            at: SplitAt::Every(command.segment_time),
            keep_tags: true,
        }));
    }
    if command.muxer.matroska().is_some() {
        if trims {
            return Err(Refusal::not_native(
                "seeking or trimming into Matroska output",
            ));
        }
        return Ok(Job::MatroskaOutput {
            metadata: SourceMetadata::default(),
            incomplete: false,
            origin: copy_origin(report),
            streams: selected,
            matroska: container == Container::Matroska,
        });
    }
    if trims {
        if container != Container::Isobmff {
            return Err(Refusal::not_native("clipping a Matroska or WebM input"));
        }
        if command.muxer != Muxer::Mp4 {
            return Err(Refusal::not_native("a clip written as M4A"));
        }
        if command.input_seek.is_some() {
            if [command.input_seek, command.duration, command.until]
                .into_iter()
                .flatten()
                .any(|time| 1_000_000 % time.den != 0)
            {
                return Err(Refusal::not_native(
                    "an input-seek copy with sub-microsecond time bounds",
                ));
            }
            if input_start(report).num < 0
                || command.seek.is_some()
                || command.input_duration.is_some()
                || command.input_until.is_some()
            {
                return Err(Refusal::not_native(
                    "an input-seek copy with negative or combined seek bounds",
                ));
            }
            if report.iso_names_supported != Some(true)
                || !report.chapters.is_empty()
                || report.format_tags.iter().any(|(key, _)| {
                    !matches!(
                        key.as_str(),
                        "major_brand" | "minor_version" | "compatible_brands" | "encoder"
                    )
                })
                || output.iter().any(|(_, stream)| {
                    stream.kind == StreamKind::Video
                        && (!stream.side_data.is_empty()
                            || has_disposition(report, stream)
                            || stream.tags.iter().any(|(key, value)| match key.as_str() {
                                "language" | "encoder" => false,
                                "handler_name" => value != "VideoHandler",
                                _ => true,
                            }))
                })
            {
                return Err(Refusal::not_native(
                    "an input-seek copy with source metadata the clip writer does not preserve",
                ));
            }
        }
        let range = |origin| {
            clip_range(command, origin).ok_or(Refusal::not_native("a time CoreAV cannot represent"))
        };
        let (start, end) = range(copy_origin(report))?;
        // `ffmpeg` writes a file without packets for a range that ends before
        // the audio and video start. The range is then counted from them.
        let otherwise = Some(range(input_start(report))?).filter(|other| *other != (start, end));
        let chapters = mp4_chapters(report, Rational::from_int(0));
        if of(StreamKind::Video).next().is_none() {
            if command.input_seek.is_some() {
                return Err(Refusal::not_native("an input-seek copy with audio"));
            }
            return match selected.as_slice() {
                [stream] if kind(*stream) == Some(StreamKind::Audio) => Ok(Job::AudioClip(
                    AudioClipOptions {
                        audio: TrackChoice::Stream(*stream),
                        start,
                        end,
                    },
                    otherwise,
                    chapters,
                )),
                _ => Err(Refusal::not_native(
                    "a clip without video of other than one audio stream",
                )),
            };
        }
        let (video, audio) = one_video_one_audio()?;
        let starts = report.streams.get(video).and_then(|stream| {
            Rational::new(entry_micros(&stream.entries, "start_time")?, 1_000_000)
        });
        let without_video = starts
            .zip(end)
            .is_some_and(|(starts, end)| starts.checked_lt(end) == Some(false));
        let ((start, end), otherwise) = match otherwise {
            Some(counted) if without_video => (counted, None),
            otherwise => ((start, end), otherwise),
        };
        return Ok(Job::Clip(
            ClipOptions {
                video: VideoChoice::Stream(video),
                audio,
                start,
                end,
            },
            otherwise,
            chapters,
        ));
    }
    if command.muxer == Muxer::Ipod {
        if container != Container::Isobmff {
            return Err(Refusal::not_native(
                "an M4A output from a Matroska or WebM input",
            ));
        }
        let mut tracks = selected.iter().filter(|i| !cover(**i));
        let (Some(stream), None) = (tracks.next(), tracks.next()) else {
            return Err(Refusal::not_native(
                "an M4A output of other than one audio stream",
            ));
        };
        let pictures: Vec<usize> = selected.iter().copied().filter(|i| cover(*i)).collect();
        if !pictures.is_sorted_by(|a, b| a < b) {
            return Err(Refusal::not_native(
                "cover pictures mapped twice or out of the input's order",
            ));
        }
        if !pictures.is_empty() && command.map_metadata != MapMetadata::Default {
            return Err(Refusal::not_native(
                "cover pictures in M4A output without the source's metadata",
            ));
        }
        if streams
            .get(*stream)
            .is_none_or(|s| s.kind != StreamKind::Audio)
        {
            return Err(Refusal::not_native(
                "an M4A output of other than one audio stream",
            ));
        }
        let origin = Some(copy_origin(report))
            .filter(|origin| origin.num > 0)
            .unwrap_or(Rational::from_int(0));
        return Ok(Job::ExtractAudio {
            stream: *stream,
            origin,
            covers: report
                .covers
                .iter()
                .filter(|(i, _)| pictures.binary_search(i).is_ok())
                .map(|(_, cover)| cover.offset)
                .collect(),
            all_metadata: !pictures.is_empty() && report.covers.iter().any(|(_, c)| c.listed),
            // Without metadata `ffmpeg` drops their titles.
            chapters: match command.map_metadata {
                MapMetadata::Strip => Vec::new(),
                _ => mp4_chapters(report, origin),
            },
            metadata: match command.map_metadata {
                MapMetadata::Default => HeaderMetadata::Copy,
                MapMetadata::Strip => HeaderMetadata::Clear,
                MapMetadata::Stream(index) if index == *stream => HeaderMetadata::MediaTime,
                MapMetadata::Stream(_) => {
                    return Err(Refusal::not_native(
                        "metadata from another stream than the one extracted",
                    ));
                }
            },
        });
    }
    let tracks: Vec<usize> = selected.iter().copied().filter(|i| !cover(*i)).collect();
    let pictures: Vec<usize> = selected
        .iter()
        .copied()
        .skip_while(|i| !cover(*i))
        .collect();
    if pictures.iter().any(|i| !cover(*i))
        || pictures.windows(2).any(|w| matches!(w, [a, b] if a >= b))
    {
        return Err(Refusal::not_native(
            "cover pictures mapped twice, out of the input's order or before a track (an MP4 file lists them after its tracks, in its own order)",
        ));
    }
    if tracks.is_empty() {
        return Err(Refusal::not_native(
            "cover pictures alone (ffmpeg writes an MP4 file without a track, which ISO/IEC 14496-12 8.3.1 does not allow)",
        ));
    }
    let origin = if starts_at_zero(report) {
        None
    } else {
        let origin = copy_origin(report);
        if input_start(report).num < 0
            || origin.num < 0
            || container != Container::Isobmff
            || !pictures.is_empty()
            || tracks.iter().any(|index| {
                report
                    .streams
                    .get(*index)
                    .is_none_or(|s| !matches!(s.kind, StreamKind::Video | StreamKind::Audio))
            })
        {
            return Err(Refusal::not_native(
                "normalizing this nonzero input origin while copying",
            ));
        }
        whole_chapters(std::slice::from_ref(report))?;
        chapters_kept_late(std::slice::from_ref(report))?;
        Some(origin).filter(|origin| origin.num != 0)
    };
    let timecodes = if container == Container::Isobmff {
        let mapped = tracks.iter().map(|stream| InputStream {
            input: 0,
            stream: *stream,
        });
        timecodes(std::slice::from_ref(report), mapped)
    } else {
        Vec::new()
    };
    let matroska = container == Container::Matroska;
    let chapters = mp4_chapters(report, origin.unwrap_or(Rational::from_int(0)));
    Ok(Job::Remux {
        origin,
        left_out_covers: left_out_covers(report, &selected),
        timecodes,
        chapters: Chapters {
            // The list of an MP4 source that starts at 0 is copied as it is.
            nero_list: matroska || origin.is_some(),
            ..chapters.into_iter().collect()
        },
        streams: tracks,
        matroska,
        tags: None,
    })
}

/// The cover pictures of `report` that `selected` leaves out, as
/// `RemuxOptions::left_out_covers` names them.
fn left_out_covers(report: &Report, selected: &[usize]) -> Vec<u64> {
    report
        .covers
        .iter()
        .filter(|(i, _)| !selected.contains(i))
        .map(|(_, cover)| cover.offset)
        .collect()
}

/// The timecode tracks of an MP4 copy of `streams`, in the output's order: one
/// for every video with a `timecode` tag, or with none beside one of the first
/// input's format, which `ffprobe` prints there when no stream refers to its
/// track.
fn timecodes(
    reports: &[Report],
    streams: impl Iterator<Item = InputStream>,
) -> Vec<StreamTimecode> {
    let common = reports.first().and_then(|first| {
        let mut tags = first.format_tags.iter();
        tags.find(|(key, _)| key == "timecode")
            .map(|(_, text)| text.as_str())
    });
    streams
        .enumerate()
        .filter_map(|(position, mapped)| {
            let report = reports.get(mapped.input)?;
            let video = report
                .streams
                .get(mapped.stream)
                .filter(|s| s.kind == StreamKind::Video)?;
            let text = tag(video, "timecode").or(common)?;
            let rate = video.entries.iter().find_map(|(key, value)| match value {
                Value::Str(rate) if *key == "avg_frame_rate" => rate.split_once('/'),
                _ => None,
            })?;
            let rate = Rational::new(rate.0.parse().ok()?, rate.1.parse().ok()?)?;
            Some(StreamTimecode {
                stream: position,
                timecode: Timecode::parse(text, rate)?,
            })
        })
        .collect()
}

/// Refuses `-re` and FLV output outside a command that encodes the video of
/// one file with libx264 into one file.
fn one_encode(command: &Command) -> Result<(), Refusal> {
    let encoded = command
        .codecs
        .iter()
        .any(|(_, codec)| *codec == Codec::Libx264);
    let container = command.muxer == Muxer::Flv
        || command.realtime && matches!(command.muxer, Muxer::Mp4 | Muxer::Matroska);
    if !encoded
        || !container
        || args::stdin(&command.input)
        || args::stdout(&command.output)
        || !command.more_inputs.is_empty()
        || command.demuxer.is_some()
        || command.stage != args::Stage::Alone
    {
        return Err(Refusal::not_native(
            "-re or FLV output other than one file encoded with libx264 into one file",
        ));
    }
    Ok(())
}

/// The tags FLV output of `output` keeps, in the order the pinned `ffmpeg`
/// writes them. Refuses what the FLV writer or `ffmpeg`'s selection would
/// treat otherwise.
fn flv_tags(
    command: &Command,
    report: &Report,
    container: Container,
    audio: &[(usize, &Stream)],
    audio_encoder: Option<args::AudioEncoder>,
) -> Result<Vec<(String, String)>, Refusal> {
    use coreav_isobmff_write::flv_output::{MAX_TEXT_BYTES, OWN_NAMES};
    let refuse = |why: &'static str| Err(Refusal::not_native(why));
    if container != Container::Isobmff {
        return refuse("FLV output from another source than MP4 or MOV");
    }
    if report
        .streams
        .iter()
        .any(|s| s.attached_pic || !matches!(s.kind, StreamKind::Video | StreamKind::Audio))
    {
        return refuse("FLV output from a source with other streams than video and audio");
    }
    if command.encoding.passthrough() || command.noautorotate {
        return refuse("FLV output with -fps_mode passthrough or -noautorotate");
    }
    match (audio, audio_encoder) {
        ([], None) => {}
        ([(_, stream)], Some(args::AudioEncoder::Aac)) => {
            if int(stream, "start_pts") < 0 {
                return refuse("FLV output with audio that starts before time 0");
            }
            if !(1..=2).contains(&int(stream, "channels")) {
                return refuse("FLV output with more than two audio channels");
            }
        }
        _ => return refuse("FLV output with audio other than one stream encoded with aac"),
    }
    if report.tags_incomplete {
        return refuse("FLV output from a source whose tags were not all read");
    }
    let mut tags = report.format_tags.clone();
    // ffmpeg removes these one by one, and each time puts the last tag in
    // the place of the one removed.
    for dropped in [
        "creation_time",
        "company_name",
        "product_name",
        "product_version",
        "encoder",
    ] {
        let mut named = tags
            .iter()
            .enumerate()
            .filter(|(_, (name, _))| name.eq_ignore_ascii_case(dropped))
            .map(|(at, _)| at);
        let first = named.next();
        if named.next().is_some() {
            return refuse("FLV output from a source with one tag in two spellings");
        }
        if let Some(at) = first {
            tags.swap_remove(at);
        }
    }
    if tags.iter().any(|(name, value)| {
        OWN_NAMES.iter().any(|own| name.eq_ignore_ascii_case(own))
            || name.len().max(value.len()) > MAX_TEXT_BYTES
    }) {
        return refuse("FLV output from a source with a tag that FLV cannot keep");
    }
    Ok(tags)
}

/// How long `ffmpeg -re` takes to read the streams of `job`: until the last
/// packet of the one that ends first is due, less the half second it reads at
/// once. `None` when a time is not known.
fn read_time(
    probed: &mut crate::ffprobe::Probed<'_>,
    job: &TranscodeJob,
) -> Result<Option<std::time::Duration>, Failure> {
    let streams: Vec<usize> = job.audio.iter().copied().chain([job.video]).collect();
    let mut last = vec![None; streams.len()];
    probed.packets.visit(&[], &mut |packet| {
        if let Some(at) = streams.iter().position(|stream| *stream == packet.stream)
            && let Some(slot) = last.get_mut(at)
        {
            *slot = packet.dts.max(*slot);
        }
        Ok(true)
    })?;
    let read = || {
        let mut ends = Vec::with_capacity(streams.len());
        for (stream, dts) in streams.iter().zip(last) {
            let (num, den) = *probed.report.time_bases.get(*stream)?;
            let ticks = i128::from(dts?).checked_mul(i128::from(num))?;
            ends.push(ticks.checked_mul(1_000_000)?.checked_div(i128::from(den))?);
        }
        let start = micros(&probed.report, "start_time")?;
        let read = ends.into_iter().min()?.checked_sub(start)?;
        u64::try_from(read.saturating_sub(500_000).max(0)).ok()
    };
    Ok(read().map(std::time::Duration::from_micros))
}

/// The job of a command that encodes: one video stream with libx264, the
/// other selected streams audio, copied, or one audio stream encoded
/// (`audio`, the selected streams it names and their encoders) or decoded to
/// PCM (`pcm`), into one MP4 file.
#[allow(clippy::too_many_arguments)]
fn transcode_job(
    command: &Command,
    report: &Report,
    container: Container,
    output: &[(usize, &Stream)],
    encoded: &[usize],
    audio: &[(usize, args::AudioEncoder)],
    pcm: &[usize],
    trims: bool,
) -> Result<Job, Refusal> {
    if output
        .windows(2)
        .any(|w| matches!(w, [(a, _), (b, _)] if a >= b))
    {
        return Err(Refusal::not_native(
            "a selection that maps a stream twice or out of the input's order",
        ));
    }
    let cover = |i: usize| report.cover(i).is_some();
    if encoded
        .iter()
        .chain(audio.iter().map(|(i, _)| i))
        .chain(pcm)
        .any(|i| cover(*i))
    {
        return Err(Refusal::not_native("encoding a cover picture"));
    }
    let [video] = encoded else {
        return Err(Refusal::not_native("encoding more than one stream"));
    };
    if !output
        .iter()
        .any(|(i, s)| i == video && s.kind == StreamKind::Video && !s.attached_pic)
    {
        return Err(Refusal::not_native(
            "encoding a stream other than video with libx264",
        ));
    }
    let mut frame_size = None;
    let mut asked_size = None;
    if command.muxer == Muxer::Mp4
        && !command
            .codecs
            .iter()
            .any(|(_, codec)| *codec == Codec::Libx264)
        && let Some(size) = command.encoding.size.as_deref()
    {
        let asked = size
            .split_once('x')
            .and_then(|(width, height)| width.parse().ok().zip(height.parse().ok()));
        match sizes(report, *video).position(|stated| Some(stated) == asked) {
            Some(0) => {
                asked_size = asked;
                let mut stated = report.other_sizes.iter();
                let coded = stated.any(|(i, _, coded)| i == video && *coded);
                let shown = report.streams.get(*video).and_then(picture);
                // HLS encodes keep the size of the frames.
                frame_size =
                    asked.filter(|_| !command.encoding.exact_rate && coded && shown != asked);
            }
            Some(_) => frame_size = asked,
            None => {
                return Err(Refusal::NotNative(NotNative::option(
                    "-s",
                    Some(size),
                    "'-s' with the default MP4 video encoder requires unchanged source dimensions"
                        .to_owned(),
                )));
            }
        }
    }
    if !matches!(command.muxer, Muxer::Mp4 | Muxer::Flv) && command.muxer.matroska().is_none() {
        return Err(Refusal::not_native(
            "an encoded output other than one MP4 file",
        ));
    }
    if command.muxer == Muxer::Webm {
        return Err(Refusal::not_native(
            "H.264 video in WebM (WebM permits VP8, VP9 or AV1)",
        ));
    }
    let matroska = container == Container::Matroska;
    if (command.input_until.is_some() || command.until.is_some()) && !matroska {
        return Err(Refusal::not_native("-to while encoding"));
    }
    if command.frames.rate.is_some() && command.encoding.passthrough() {
        return Err(Refusal::not_native("-r with -fps_mode passthrough"));
    }
    if command.frames.rate.is_some() && command.encoding.mode == args::FrameMode::Variable {
        return Err(Refusal::not_native(
            "-r with -fps_mode vfr (an error in ffmpeg)",
        ));
    }
    if command.encoding.exact_rate && command.encoding.mode == args::FrameMode::Variable {
        return Err(Refusal::not_native("-fps_mode vfr with HLS"));
    }
    if command.frames.rate.is_some() && command.encoding.exact_rate && matroska {
        return Err(Refusal::not_native("-r from Matroska to HLS"));
    }
    if command.input_seek.is_some() && command.seek.is_some() {
        return Err(Refusal::not_native(
            "an input -ss beside an output -ss while encoding",
        ));
    }
    if report.streams.iter().any(|s| tag(s, "timecode").is_some()) {
        return Err(Refusal::not_native(
            "an input with a timecode (ffmpeg writes it as a track of its own)",
        ));
    }
    if command.muxer != Muxer::Mp4 && !report.chapters.is_empty() {
        return Err(Refusal::not_native(
            "chapters beside encoded video in another output than MP4",
        ));
    }
    whole_chapters(std::slice::from_ref(report))?;
    if command.encoding.passthrough() && !report.chapters.is_empty() && !starts_at_zero(report) {
        return Err(Refusal::not_native(
            "-fps_mode passthrough with chapters in an input that does not start at time 0",
        ));
    }
    if command.experimental
        && (report.iso_clean_aperture
            || output
                .iter()
                .any(|(i, s)| i == video && !s.side_data.is_empty()))
    {
        return Err(Refusal::not_native(
            "-strict on a video with side data (ffmpeg would then write a stereo or spherical layout)",
        ));
    }
    let others: Vec<(usize, &Stream)> = output
        .iter()
        .filter(|(i, _)| i != video && !cover(*i))
        .copied()
        .collect();
    if others.iter().any(|(i, _)| i < video) {
        return Err(Refusal::not_native(
            "audio before the video in the input (ffmpeg writes the video first; the transcode keeps the input's order)",
        ));
    }
    if others.iter().any(|(_, s)| s.kind != StreamKind::Audio) {
        return Err(Refusal::not_native(
            "copying a stream other than audio beside the encoded video",
        ));
    }
    if command.muxer != Muxer::Mp4
        && audio
            .iter()
            .any(|(_, encoder)| *encoder == args::AudioEncoder::Libmp3lame)
    {
        return Err(Refusal::not_native(
            "MP3 encoding beside video in Matroska output",
        ));
    }
    let audio_encoder = match (audio, others.as_slice()) {
        ([], _) => None,
        ([(index, encoder)], [(other, stream)]) if index == other => {
            audio_source(
                *encoder,
                stream,
                speaker_mask(report, *index),
                command.channels,
            )?;
            if *encoder == args::AudioEncoder::Libmp3lame {
                mp3_in_mp4(stream)?;
                if int(stream, "start_pts") < 0 {
                    return Err(Refusal::not_native(
                        "MP3 encoding of an audio stream that starts before time 0",
                    ));
                }
            }
            Some(*encoder)
        }
        ([(_, encoder)], _) => {
            return Err(Refusal::not_native(match encoder {
                args::AudioEncoder::Libopus => {
                    "copying audio beside the audio stream libopus encodes"
                }
                args::AudioEncoder::Aac => "copying audio beside the audio stream aac encodes",
                args::AudioEncoder::Libmp3lame => {
                    "copying audio beside the audio stream libmp3lame encodes"
                }
            }));
        }
        ([(_, encoder), ..], _) => {
            return Err(Refusal::not_native(match encoder {
                args::AudioEncoder::Libopus => "encoding more than one audio stream with libopus",
                args::AudioEncoder::Aac => "encoding more than one audio stream with aac",
                args::AudioEncoder::Libmp3lame => {
                    "encoding more than one audio stream with libmp3lame"
                }
            }));
        }
    };
    let pcm = match (pcm, others.as_slice()) {
        ([], _) => None,
        ([index], [(other, stream)]) if index == other => Some(raw_audio::plan_beside_video(
            command, report, *index, stream,
        )?),
        _ => {
            return Err(Refusal::not_native(
                "pcm_s16le beside video of other than one audio stream",
            ));
        }
    };
    if (command.input_seek.is_some() || command.seek.is_some())
        && !matroska
        && !starts_at_zero(report)
    {
        return Err(Refusal::not_native(
            "seeking while encoding in an input that does not start at time 0",
        ));
    }
    if trims || command.frames.limit.is_some() {
        limit_admission(command, container, &others, audio_encoder)?;
    }
    let flv_tags = (command.muxer == Muxer::Flv)
        .then(|| {
            if pcm.is_some() {
                return Err(Refusal::not_native("FLV output with PCM audio"));
            }
            flv_tags(command, report, container, &others, audio_encoder)
        })
        .transpose()?;
    if command.realtime && container != Container::Isobmff {
        return Err(Refusal::not_native(
            "-re with another source than MP4 or MOV",
        ));
    }
    if command.realtime && (trims || command.frames.limit.is_some()) {
        return Err(Refusal::not_native(
            "-re with a seek, frame limit or time limit",
        ));
    }
    let selected: Vec<usize> = output.iter().map(|(i, _)| *i).collect();
    let mut chapters = mp4_chapters(report, copy_origin(report));
    if trims {
        let (start, end) = clip_range(command, Rational::from_int(0))
            .ok_or(Refusal::not_native("a time CoreAV cannot represent"))?;
        chapters = chapters_within(&chapters, start, end);
    }
    let chapters = Chapters {
        // Even when none of them is in the range.
        nero_list: !report.chapters.is_empty(),
        ..encoded_chapters(command, chapters, output)
    };
    Ok(Job::Transcode(TranscodeJob {
        video: *video,
        audio: others.iter().map(|(i, _)| *i).collect(),
        audio_encoder,
        pcm,
        shape: output
            .iter()
            .find(|(i, _)| i == video)
            .and_then(|(_, stream)| shape(stream)),
        frame_size,
        asked_size,
        reordered: output
            .iter()
            .any(|(i, s)| i == video && int(s, "has_b_frames") > 0),
        left_out_covers: left_out_covers(report, &selected),
        chapters,
        flv_tags,
        source_tags: None,
        pace: None,
    }))
}

/// `list` beside encoded video, with the clock that `ffmpeg` gives it: that of
/// the encoders. A copied audio stream keeps the clock of its source.
fn encoded_chapters(
    command: &Command,
    list: Vec<Chapter>,
    output: &[(usize, &Stream)],
) -> Chapters {
    let decided = codecs(command, output);
    let streams = output.iter().zip(&decided);
    let clocks = streams.filter_map(|((_, stream), codec)| encoder_clock(command, stream, *codec));
    Chapters::beside(list, clocks)
}

/// The ticks per second of `stream` in an output of `ffmpeg`: the numerator of
/// an encoded video's frame rate, an encoded audio's sample rate, or the
/// source's.
fn encoder_clock(command: &Command, stream: &Stream, codec: Option<Codec>) -> Option<u32> {
    let clock = match (stream.kind, codec) {
        (_, Some(Codec::Copy)) => {
            let mut entries = stream.entries.iter();
            let base = entries.find_map(|(key, value)| match value {
                Value::Str(base) if *key == "time_base" => base.split_once('/'),
                _ => None,
            });
            base?.1.parse().ok()?
        }
        (StreamKind::Video, _) => match command.frames.rate {
            Some(rate) => u64::try_from(rate.num).ok()?,
            None => stream.r_frame_rate()?.0,
        },
        (_, Some(Codec::Audio(args::AudioEncoder::Libopus))) => {
            command.sample_rate.map_or(48_000, u64::from)
        }
        _ => stream.entries.iter().find_map(|(key, value)| match value {
            Value::Unit(rate, Unit::Hertz) if *key == "sample_rate" => u64::try_from(*rate).ok(),
            _ => None,
        })?,
    };
    u32::try_from(clock).ok()
}

/// The picture size as `ffprobe` gives it, from the stream or the container.
fn picture(video: &Stream) -> Option<(u32, u32)> {
    let side = |name| u32::try_from(int(video, name)).ok().filter(|n| *n > 0);
    side("width").zip(side("height"))
}

/// The sizes that the file states for a stream's picture, the reported one
/// last. The decoded picture can have another size than the reported one, so
/// an `-s` that repeats only that one is checked against the frames.
fn sizes(report: &Report, index: usize) -> impl Iterator<Item = (u32, u32)> + '_ {
    let other = report.other_sizes.iter().filter(move |(i, ..)| *i == index);
    let shown = report.streams.get(index).and_then(picture);
    other.map(|(_, size, _)| *size).chain(shown)
}

/// The pixel shape as `ffprobe` gives it, from the container or the stream.
fn shape<T: std::str::FromStr>(video: &Stream) -> Option<(T, T)> {
    let mut entries = video.entries.iter();
    let (_, value) = entries.find(|(name, _)| *name == "sample_aspect_ratio")?;
    let Value::Str(ratio) = value else {
        return None;
    };
    let (h, v) = ratio.split_once(':')?;
    h.parse().ok().zip(v.parse().ok())
}

/// The refusals of an encode that `-ss` starts late, or `-frames:v` or `-t`
/// ends early, where it would not start or end as `ffmpeg` does: from an ISO
/// source to other than MP4, beside audio other than one aac encode or,
/// without a frame limit, one libmp3lame encode, with more than one limit,
/// with an input `-t` beside an output `-ss`, with `-fps_mode passthrough`,
/// with a seek before the start, or with a limit that keeps nothing.
fn limit_admission(
    command: &Command,
    container: Container,
    others: &[(usize, &Stream)],
    audio_encoder: Option<args::AudioEncoder>,
) -> Result<(), Refusal> {
    let refuse = |why: &'static str| Err(Refusal::not_native(why));
    let limits = [
        command.frames.limit.is_some(),
        command.duration.is_some() || command.until.is_some(),
        command.input_duration.is_some() || command.input_until.is_some(),
    ];
    if limits.iter().filter(|given| **given).count() > 1 {
        return refuse("more than one of -frames:v, -t and an input -t while encoding");
    }
    if limits[2] && command.seek.is_some() {
        return refuse("an input -t beside an output -ss while encoding");
    }
    if command.muxer != Muxer::Mp4 && container != Container::Matroska {
        return refuse("a seek, frame limit or time limit on an encode from MP4 to Matroska");
    }
    if command.encoding.passthrough() {
        return refuse("a seek, frame limit or time limit with -fps_mode passthrough");
    }
    if command.frames.limit == Some(0)
        || [command.duration, command.input_duration]
            .iter()
            .flatten()
            .any(|d| d.num <= 0)
    {
        return refuse("a frame or time limit that keeps nothing");
    }
    let seek = command.input_seek.or(command.seek);
    if seek.is_some_and(|seconds| seconds.num < 0) {
        return refuse("a seek to before the start while encoding");
    }
    match (audio_encoder, others) {
        (None, []) | (Some(args::AudioEncoder::Aac), [_]) => Ok(()),
        (Some(args::AudioEncoder::Libmp3lame), [_]) if command.frames.limit.is_none() => Ok(()),
        (Some(args::AudioEncoder::Libmp3lame), [_]) => {
            refuse("a frame limit beside audio encoded with libmp3lame")
        }
        _ => refuse(
            "a seek, frame limit or time limit beside audio other than one aac or libmp3lame encode",
        ),
    }
}

/// The speakers of the stream at `index` of `report` where its layout entry
/// does not decide them. A FLAC stream's are the ones it states. Those of one
/// in Matroska that states none are the back ones CoreAV decodes five and
/// six channels to, which its report names as side ones, as `ffprobe` does.
/// Opus in MP4 whose mapping family names no speakers (RFC 7845 5.1.1.3) has
/// the default ones of its channel count.
fn speaker_mask(report: &Report, index: usize) -> Option<u32> {
    let stream = report.streams.get(index)?;
    let entry = |name: &str| {
        stream.entries.iter().find_map(|(key, value)| match value {
            Value::Str(value) if *key == name => Some(value.as_str()),
            _ => None,
        })
    };
    let codec = entry("codec_name");
    if codec == Some("opus")
        && entry("channel_layout").is_none()
        && format_name(report) == Some("mov,mp4,m4a,3gp,3g2,mj2")
    {
        return match int(stream, "channels") {
            5 => Some(0x607),
            6 => Some(0x60F),
            8 => Some(0x63F),
            _ => None,
        };
    }
    let config = report.setups.get(index)?.config.as_deref()?;
    if codec != Some("flac") {
        return None;
    }
    coreav_audio::flac::channel_mask(config).or_else(|| {
        format_name(report)
            .filter(|name| *name == "matroska,webm")
            .and_then(|_| u16::try_from(int(stream, "channels")).ok())
            .and_then(coreav_audio::flac::encode::channel_mask)
    })
}

/// The refusals of an audio stream to encode with `encoder` where the
/// pipeline would not encode it as `ffmpeg` does: audio CoreAV does not
/// decode in this build, more than two channels (for libopus, once `mixed`
/// to `-ac`, a layout Opus does not define; `mask` is from
/// [`speaker_mask`]), a build without libopus, or for
/// aac a sample rate outside 8 to 64 kHz (the pipeline encodes AAC at the source's rate
/// and does not resample; `ffmpeg` encodes 88.2 and 96 kHz as they are).
fn audio_source(
    encoder: args::AudioEncoder,
    stream: &Stream,
    mask: Option<u32>,
    mixed: Option<u16>,
) -> Result<(), Refusal> {
    let opus = encoder == args::AudioEncoder::Libopus;
    if opus && !cfg!(feature = "libopus") {
        return Err(Refusal::not_native(
            "encoding with libopus, in a build without the libopus feature",
        ));
    }
    let codec = stream.entries.iter().find_map(|(k, v)| match v {
        Value::Str(name) if *k == "codec_name" => Some(name.as_str()),
        _ => None,
    });
    if codec.and_then(coreav_audio::Codec::from_name).is_none() {
        return Err(Refusal::not_native(if opus {
            "encoding audio with libopus from a codec this build does not decode"
        } else if encoder == args::AudioEncoder::Libmp3lame {
            "encoding audio with libmp3lame from a codec this build does not decode"
        } else {
            "encoding audio with aac from a codec this build does not decode"
        }));
    }
    let channels = int(stream, "channels");
    let layout = match mask {
        None => stream.entries.iter().find_map(|(k, v)| match v {
            Value::Str(name) if *k == "channel_layout" => Some(name.as_str()),
            _ => None,
        }),
        Some(0x7) => Some("3.0"),
        Some(0x33) => Some("quad"),
        Some(0x37) => Some("5.0"),
        Some(0x607) => Some("5.0(side)"),
        Some(0x3F) => Some("5.1"),
        Some(0x60F) => Some("5.1(side)"),
        Some(0x70F) => Some("6.1"),
        Some(0x63F) => Some("7.1"),
        Some(_) => None,
    }
    .filter(|_| mask.is_none_or(|mask| i64::from(mask.count_ones()) == channels));
    if opus && channels > 2 {
        let mixes = mixed.is_some_and(|n| i64::from(n) != channels);
        let known = match layout {
            Some("3.0" | "quad" | "5.0" | "5.1" | "7.1") => true,
            // ffmpeg mixes the back centre into mono at another level.
            Some("6.1") => mixed != Some(1),
            Some("5.0(side)" | "5.1(side)") => mixes,
            _ => false,
        };
        if !known {
            return Err(Refusal::not_native(
                "encoding a channel layout with libopus that Opus does not define",
            ));
        }
    } else if !(1..=2).contains(&channels) {
        return Err(Refusal::not_native(if opus {
            "encoding audio without a known channel count with libopus"
        } else if encoder == args::AudioEncoder::Libmp3lame {
            "encoding other than mono or stereo with libmp3lame (CoreAV does not downmix)"
        } else {
            "encoding other than mono or stereo with aac (ffmpeg writes a surround AAC stream)"
        }));
    }
    let rate = stream.entries.iter().find_map(|(k, v)| match v {
        Value::Unit(hz, _) if *k == "sample_rate" => Some(*hz),
        _ => None,
    });
    if encoder == args::AudioEncoder::Aac && rate.is_none_or(|hz| !(8_000..=64_000).contains(&hz)) {
        return Err(Refusal::not_native(
            "encoding audio sampled outside 8 to 64 kHz with aac (CoreAV does not resample it)",
        ));
    }
    Ok(())
}

/// The refusal of an audio stream whose sample rate MP4 has no MPEG audio
/// object type for (ISO/IEC 14496-1 Table 5): `ffmpeg` resamples the rates
/// above 48 kHz and refuses the ones below 16 kHz.
fn mp3_in_mp4(stream: &Stream) -> Result<(), Refusal> {
    let carried = stream.entries.iter().any(|(key, value)| {
        *key == "sample_rate"
            && matches!(
                value,
                Value::Unit(16_000 | 22_050 | 24_000 | 32_000 | 44_100 | 48_000, _)
            )
    });
    if carried {
        Ok(())
    } else {
        Err(Refusal::not_native(
            "MP3 in MP4 at a sample rate other than 16, 22.05, 24, 32, 44.1 or 48 kHz",
        ))
    }
}

/// The codec option that decides each output stream of `output`, by
/// position: the last one that names it, or the muxer's default, as in `ffmpeg` (`-c:v libx264 -c
/// copy` copies the video). Options name output streams, so a stream
/// mapped twice is decided once for each place it has.
fn codecs(command: &Command, output: &[(usize, &Stream)]) -> Vec<Option<Codec>> {
    let frame_default = match command.muxer {
        Muxer::Rawvideo | Muxer::Yuv4mpeg => Some(args::VideoEncoder::Rawvideo),
        Muxer::Image2 => match Path::new(&command.output)
            .extension()
            .and_then(|s| s.to_str())
        {
            Some(s) if s.eq_ignore_ascii_case("png") => Some(args::VideoEncoder::Png),
            Some(s) if s.eq_ignore_ascii_case("bmp") => Some(args::VideoEncoder::Bmp),
            _ => None,
        },
        _ => None,
    };
    let mut decided: Vec<Option<Codec>> = output
        .iter()
        .map(|(_, stream)| match (command.muxer, stream.kind) {
            (Muxer::Mp4 | Muxer::Ipod, StreamKind::Video) => Some(Codec::Libx264),
            // `ffmpeg` copies a data stream that no option names.
            (Muxer::Mp4, _) if is_chapter_track(stream) => Some(Codec::Copy),
            (Muxer::Mp4 | Muxer::Ipod, StreamKind::Audio) => {
                Some(Codec::Audio(args::AudioEncoder::Aac))
            }
            (Muxer::Mp3, StreamKind::Audio) => Some(Codec::Audio(args::AudioEncoder::Libmp3lame)),
            (Muxer::Opus | Muxer::Webm, StreamKind::Audio) => {
                Some(Codec::Audio(args::AudioEncoder::Libopus))
            }
            (Muxer::Flac, StreamKind::Audio) => Some(Codec::Flac),
            (Muxer::F32le, StreamKind::Audio) => Some(Codec::PcmF32),
            (Muxer::Wav | Muxer::S16le, StreamKind::Audio) => {
                Some(Codec::AviAudio(AviAudio::PcmS16))
            }
            (_, StreamKind::Video) => frame_default.map(Codec::Video),
            _ => None,
        })
        .collect();
    for (spec, codec) in &command.codecs {
        for position in matching(spec, output) {
            if let Some(slot) = decided.get_mut(position) {
                *slot = Some(*codec);
            }
        }
    }
    if command.muxer == Muxer::Matroska {
        for (slot, (_, stream)) in decided.iter_mut().zip(output) {
            if slot.is_none() && stream.kind == StreamKind::Video && !stream.attached_pic {
                *slot = Some(Codec::Libx264);
            }
        }
    }
    decided
}

/// Whether the output is WebM or Matroska with one audio stream, encoded
/// with libopus.
fn opus_in_matroska(command: &Command, streams: &[Stream], selected: &[usize]) -> bool {
    let output: Vec<(usize, &Stream)> = selected
        .iter()
        .filter_map(|i| streams.get(*i).map(|s| (*i, s)))
        .collect();
    command.muxer.matroska().is_some()
        && matches!(output.as_slice(), [(_, s)] if s.kind == StreamKind::Audio)
        && codecs(command, &output) == [Some(Codec::Audio(args::AudioEncoder::Libopus))]
}

/// Where a clip starts and ends on the input's presentation timeline, in
/// `ffmpeg`'s meaning of the options: every time counts from `origin`,
/// the input's start time; an input `-ss` shifts the output's time 0 to
/// it, so an output `-to` counts from there; an input `-t` or `-to` stops
/// reading the input; an output `-t` counts from the output `-ss`; `-t`
/// wins over `-to` given with it. A start before the timeline's 0 (a
/// negative start time) is 0.
fn clip_range(command: &Command, origin: Rational) -> Option<(Rational, Option<Rational>)> {
    let zero = Rational::from_int(0);
    let shift = origin.checked_add(command.input_seek.unwrap_or(zero))?;
    let start = shift.checked_add(command.seek.unwrap_or(zero))?;
    let input_end = match (command.input_duration, command.input_until) {
        (Some(duration), _) => Some(shift.checked_add(duration)?),
        (None, Some(until)) => Some(origin.checked_add(until)?),
        (None, None) => None,
    };
    let output_end = match (command.duration, command.until) {
        (Some(duration), _) => Some(start.checked_add(duration)?),
        (None, Some(until)) => Some(shift.checked_add(until)?),
        (None, None) => None,
    };
    let end = match (input_end, output_end) {
        (Some(a), Some(b)) => Some(if a.checked_lt(b)? { a } else { b }),
        (a, b) => a.or(b),
    };
    let start = if start.checked_lt(zero)? { zero } else { start };
    Some((start, end))
}

/// The input's start time as `ffprobe` prints it (whole microseconds),
/// from which `ffmpeg` counts `-ss`, `-t` and `-to`; 0 when not known.
fn input_start(report: &Report) -> Rational {
    micros(report, "start_time")
        .and_then(|us| Rational::new(us, 1_000_000))
        .unwrap_or(Rational::from_int(0))
}

/// Whether the input starts at time 0, or is a Matroska file whose earliest
/// stream does. A subtitle a second or more before the audio and video does not
/// set the start of such a file, and the times of its streams are then kept.
/// Neither does one before 0, but `ffmpeg` can start that file at a time that
/// its packets do not state.
fn starts_at_zero(report: &Report) -> bool {
    let file = input_start(report).num;
    if format_name(report) != Some("matroska,webm") || file < 0 {
        return file == 0;
    }
    let streams = report.streams.iter();
    let starts = streams.filter_map(|stream| entry_micros(&stream.entries, "start_time"));
    match starts.min() {
        Some(first) => first == 0 || file == 0 && first > 0,
        None => file == 0,
    }
}

/// How long after the file's start a stream starts, both as `ffprobe`
/// prints them: where `ffmpeg` places it in an output of its own. `None`
/// for a stream that does not start after time 0.
fn delay(report: &Report, stream: &Stream) -> Option<std::time::Duration> {
    let start = entry_micros(&stream.entries, "start_time").filter(|us| *us > 0)?;
    let origin = copy_origin(report);
    let origin = origin
        .num
        .checked_mul(1_000_000)?
        .checked_div(i128::from(origin.den))?;
    let delay = u64::try_from(start.saturating_sub(origin)).unwrap_or(0);
    Some(std::time::Duration::from_micros(delay))
}

/// Whether `ffprobe` states the start of every audio and video stream, and so
/// the file's.
fn start_known(report: &Report) -> bool {
    report
        .streams
        .iter()
        .filter(|s| matches!(s.kind, StreamKind::Video | StreamKind::Audio))
        .all(|s| entry_micros(&s.entries, "start_time").is_some())
}

/// [`delay`] in samples of `rate`, each time rounded on its own as `ffmpeg`
/// rounds it, the file's start half away from zero.
fn delay_samples(report: &Report, stream: &Stream, rate: u64) -> u64 {
    let samples = |time: Rational| {
        let scaled = time.num.saturating_mul(i128::from(rate));
        Rational::new(scaled, time.den).map_or(0, Rational::round)
    };
    entry_micros(&stream.entries, "start_time")
        .and_then(|us| Rational::new(us, 1_000_000))
        .map(|start| samples(start).saturating_sub(samples(copy_origin(report))))
        .and_then(|delay| u64::try_from(delay).ok())
        .unwrap_or(0)
}

/// The time `ffmpeg` subtracts from every stream of a file it copies or
/// encodes whole: the start time `ffprobe` prints, which a subtitle or data
/// track less than a second ahead of the audio and video sets. 0 for a file
/// whose audio and video start at 0.
fn copy_origin(report: &Report) -> Rational {
    let start = input_start(report);
    if start.num == 0 {
        return start;
    }
    report
        .iso_format_output
        .as_ref()
        .and_then(|timing| whole_micros(&timing.start))
        .and_then(|us| Rational::new(us, 1_000_000))
        .unwrap_or(start)
}

/// [`copy_origin`] in whole microseconds, for an input whose earliest stream
/// starts after time 0; else 0.
#[cfg(feature = "transcode")]
fn late_start(report: &Report) -> i64 {
    let origin = copy_origin(report);
    Rational::new(origin.num.saturating_mul(1_000_000), origin.den)
        .filter(|_| input_start(report).num > 0)
        .and_then(|us| i64::try_from(us.round()).ok())
        .map_or(0, |us| us.max(0))
}

/// A time of the format as `ffprobe` prints it, in whole microseconds.
fn micros(report: &Report, key: &str) -> Option<i128> {
    entry_micros(&report.format, key)
}

/// A time among the entries of a stream or the format, in whole microseconds.
fn entry_micros(entries: &[(&'static str, Value)], key: &str) -> Option<i128> {
    entries
        .iter()
        .find(|(name, _)| *name == key)
        .and_then(|(_, value)| whole_micros(value))
}

fn whole_micros(value: &Value) -> Option<i128> {
    match value {
        Value::Time(seconds) => Some(i128::from((seconds * 1e6).round() as i64)),
        _ => None,
    }
}

/// Where the concat demuxer of `ffmpeg` places each listed file: the output
/// time of its time 0, in seconds from the first file's, which follows the
/// files before it, each as long as its `duration`, less its own
/// `start_time`, in whole microseconds as `ffprobe` prints them (the
/// demuxer's documentation: each file starts where the previous one ends;
/// ISO/IEC 14496-12 8.2.2.3: a movie lasts as long as its longest track).
fn concat_offsets(paths: &[PathBuf]) -> Result<Vec<Rational>, Stop> {
    let mut offsets = Vec::new();
    let mut end: i128 = 0;
    for path in paths {
        let size = std::fs::metadata(path)
            .map_err(|e| WriteFailure::Rejected(Failure::io(e)))?
            .len();
        let mut file = FileSource::open(path).map_err(WriteFailure::from)?;
        let report = crate::ffprobe::probe(&mut file, size, &path.display().to_string(), None)
            .map_err(WriteFailure::Rejected)?
            .report
            .for_copy();
        let (Some(start), Some(duration)) =
            (micros(&report, "start_time"), micros(&report, "duration"))
        else {
            return Err(Refusal::not_native("a concat list of a file of unknown duration").into());
        };
        if offsets.is_empty() && start != 0 {
            return Err(Refusal::not_native(
                "a concat list whose first input starts at a nonzero time",
            )
            .into());
        }
        let offset = end.saturating_sub(start);
        offsets.push(
            Rational::new(offset, 1_000_000)
                .ok_or(Refusal::not_native("a time CoreAV cannot represent"))?,
        );
        end = end.saturating_add(duration);
    }
    Ok(offsets)
}

fn format_name(report: &Report) -> Option<&str> {
    report
        .format
        .iter()
        .find_map(|(key, value)| match (key, value) {
            (&"format_name", Value::Str(name)) => Some(name.as_str()),
            _ => None,
        })
}

fn int(stream: &Stream, key: &str) -> i64 {
    stream
        .entries
        .iter()
        .find_map(|(k, v)| match v {
            Value::Int(n) if *k == key => Some(*n),
            _ => None,
        })
        .unwrap_or(0)
}

/// Whether a stream has a disposition other than `default`, which most writers
/// here do not keep. `dub` from Matroska is no reason to refuse a command.
fn has_disposition(report: &Report, stream: &Stream) -> bool {
    let matroska = format_name(report) == Some("matroska,webm");
    stream.disposition.iter().any(|(key, value)| {
        *key != "default" && !(matroska && *key == "dub") && !matches!(value, Value::Int(0))
    })
}

fn is_default(stream: &Stream) -> bool {
    stream
        .disposition
        .iter()
        .any(|(k, v)| *k == "default" && matches!(v, Value::Int(1)))
}

fn tag<'a>(stream: &'a Stream, key: &str) -> Option<&'a str> {
    stream
        .tags
        .iter()
        .find(|(k, _)| k == key)
        .map(|(_, v)| v.as_str())
}

fn is_kind(kind: Kind2, stream: &Stream) -> bool {
    match kind {
        Kind2::Video => stream.kind == StreamKind::Video,
        Kind2::VideoNotPicture => stream.kind == StreamKind::Video && !stream.attached_pic,
        Kind2::Audio => stream.kind == StreamKind::Audio,
        Kind2::Subtitle => stream.kind == StreamKind::Subtitle,
        Kind2::Data => stream.kind == StreamKind::Data,
        Kind2::Attachment => stream.kind == StreamKind::Attachment,
    }
}

/// The positions in `streams` of the streams that `spec` names, in order.
fn matching(spec: &Spec, streams: &[(usize, &Stream)]) -> Vec<usize> {
    let mut kind_seen = 0;
    let mut out = Vec::new();
    for (position, (_, stream)) in streams.iter().enumerate() {
        let hit = match spec {
            Spec::All => true,
            Spec::Index(n) => *n == position,
            Spec::Kind(kind, n) => {
                if !is_kind(*kind, stream) {
                    false
                } else {
                    let ordinal = kind_seen;
                    kind_seen += 1;
                    n.is_none_or(|n| n == ordinal)
                }
            }
            Spec::Language(value) => match (tag(stream, "language"), value) {
                (Some(language), Some(value)) => language == value,
                (Some(_), None) => true,
                (None, _) => false,
            },
        };
        if hit {
            out.push(position);
        }
    }
    out
}

/// Subtitle codecs that are text, of which `ffmpeg` selects the first
/// automatically for an MP4 output when a codec option names the subtitle
/// type alone (`-c:s`, `-scodec`; neither `-c` nor `-c:s:0` does).
const TEXT_SUBTITLES: [&str; 7] = ["mov_text", "subrip", "srt", "ass", "ssa", "webvtt", "text"];

/// The streams `ffmpeg` would write, in its order: `-map`, a stream as
/// often as the maps name it, or the automatic selection (the video, then
/// the audio stream, each with the default disposition first, then the
/// largest picture or the most channels, the first of equals; of several
/// inputs' choices, the largest picture or the most channels alone, the
/// first of equals), less the disabled types. Each needs an explicit codec or a supported muxer default.
fn select(command: &Command, streams: &[Stream]) -> Result<Vec<usize>, Refusal> {
    let explicit_subtitle_codec = command
        .codecs
        .iter()
        .any(|(spec, _)| *spec == Spec::Kind(Kind2::Subtitle, None));
    if command.maps.is_empty()
        && command.muxer.matroska().is_some()
        && !command.no_subtitle
        && streams.iter().any(|stream| {
            stream.kind == StreamKind::Subtitle
                && (explicit_subtitle_codec
                    || stream
                        .entries
                        .iter()
                        .find_map(|(key, value)| match value {
                            Value::Str(codec) if *key == "codec_name" => Some(codec.as_str()),
                            _ => None,
                        })
                        .is_none_or(|codec| TEXT_SUBTITLES.contains(&codec)))
        })
    {
        return Err(Refusal::not_native(
            "automatically selecting a subtitle stream for Matroska or WebM output (use -sn or an explicit audio/video map)",
        ));
    }
    select_sources(
        command,
        &streams.iter().collect::<Vec<_>>(),
        std::slice::from_ref(&(0..streams.len())),
    )
}

fn select_sources(
    command: &Command,
    streams: &[&Stream],
    ranges: &[std::ops::Range<usize>],
) -> Result<Vec<usize>, Refusal> {
    if command.maps.first().is_some_and(|map| map.remove) {
        return Err(Refusal::not_native(
            "a negative -map before any positive -map",
        ));
    }
    if command.maps.is_empty()
        && ranges.len() > 1
        && streams
            .iter()
            .any(|s| s.attached_pic || s.kind == StreamKind::Subtitle)
    {
        return Err(Refusal::not_native(
            "automatic stream selection across several inputs with a cover picture or subtitles",
        ));
    }
    let most = usize::try_from(Limits::default().max_tracks).unwrap_or(usize::MAX);
    let selected = mapped_streams(command, streams, ranges, most)?;
    if selected.is_empty() {
        return Err(Refusal::Usage(
            "Output file does not contain any stream".to_owned(),
        ));
    }
    let output: Vec<(usize, &Stream)> = selected
        .iter()
        .filter_map(|i| streams.get(*i).map(|s| (*i, *s)))
        .collect();
    if command.muxer != Muxer::Avi && codecs(command, &output).contains(&None) {
        return Err(Refusal::not_native(
            "a selected stream that no -c copy option covers (it would be encoded)",
        ));
    }
    if output.iter().any(|(_, s)| s.kind == StreamKind::Subtitle) {
        return Err(Refusal::not_native("copying a subtitle stream"));
    }
    if command.experimental
        && codecs(command, &output)
            .iter()
            .any(|codec| !matches!(codec, Some(Codec::Libx264 | Codec::Audio(_))))
    {
        return Err(Refusal::not_native(
            "-strict with a copied stream or another encoder than libx264, aac, libmp3lame and libopus",
        ));
    }
    Ok(selected)
}

/// The streams that the maps of a command select, or the ones that `ffmpeg`
/// takes without any. Fails when there are more than `most`.
fn mapped_streams(
    command: &Command,
    streams: &[&Stream],
    ranges: &[std::ops::Range<usize>],
    most: usize,
) -> Result<Vec<usize>, Refusal> {
    let all: Vec<(usize, &Stream)> = streams.iter().copied().enumerate().collect();
    let disabled = |s: &Stream| match s.kind {
        StreamKind::Video => {
            command.no_video || command.maps.is_empty() && command.muxer == Muxer::MatroskaAudio
        }
        StreamKind::Audio => command.no_audio,
        StreamKind::Subtitle => command.no_subtitle,
        StreamKind::Data => command.no_data,
        StreamKind::Attachment => false,
    };
    let mut selected: Vec<usize> = Vec::new();
    if command.maps.is_empty() {
        let best = |kind: StreamKind, score: &dyn Fn(&Stream) -> i64| {
            ranges
                .iter()
                .filter_map(|range| {
                    all.get(range.clone())?
                        .iter()
                        .filter(|(_, s)| s.kind == kind && !disabled(s))
                        .fold(None::<(usize, (bool, bool, i64))>, |best, (i, s)| {
                            // Of several cover pictures, `ffmpeg` takes the first.
                            let score = if s.attached_pic { 0 } else { score(s) };
                            let value = (!s.attached_pic, is_default(s), score);
                            match best {
                                Some((_, top)) if top >= value => best,
                                _ => Some((*i, value)),
                            }
                        })
                })
                .reduce(|best, next| if next.1.2 > best.1.2 { next } else { best })
                .map(|(i, _)| i)
        };
        if !matches!(
            command.muxer,
            Muxer::Mp3 | Muxer::Opus | Muxer::Wav | Muxer::S16le | Muxer::F32le
        ) {
            selected.extend(best(StreamKind::Video, &|s| {
                int(s, "width").saturating_mul(int(s, "height"))
            }));
        }
        if !command.muxer.frames() {
            selected.extend(best(StreamKind::Audio, &|s| int(s, "channels")));
        }
        let subtitle = all
            .iter()
            .filter(|_| {
                command
                    .codecs
                    .iter()
                    .any(|(spec, _)| *spec == Spec::Kind(Kind2::Subtitle, None))
            })
            .find(|(_, s)| s.kind == StreamKind::Subtitle && !disabled(s));
        if let Some((i, s)) = subtitle {
            let codec = s.entries.iter().find_map(|(k, v)| match v {
                Value::Str(name) if *k == "codec_name" => Some(name.as_str()),
                _ => None,
            });
            if matches!(
                command.muxer,
                Muxer::Wav | Muxer::S16le | Muxer::F32le | Muxer::Flac
            ) || codec.is_none_or(|c| TEXT_SUBTITLES.contains(&c))
            {
                selected.push(*i);
            }
        }
    } else {
        // A negative map removes what the maps before it added, so the maps
        // are read last to first: a stream a map adds stays unless a later
        // map removes it or its type is disabled. Only the first outputs
        // past the writer's track limit are kept, so the work is one pass
        // over the maps whatever they add.
        let mut removed = vec![false; streams.len()];
        let mut outputs = 0usize;
        for map in command.maps.iter().rev() {
            let range = ranges.get(map.file).ok_or_else(|| {
                Refusal::Usage(format!("Invalid input file index: {}.", map.file))
            })?;
            let source = all
                .get(range.clone())
                .ok_or_else(|| Refusal::Usage("Invalid input stream range".to_owned()))?;
            let hits: Vec<usize> = matching(&map.spec, source)
                .into_iter()
                .map(|i| range.start.saturating_add(i))
                .collect();
            if map.remove {
                for i in hits {
                    if let Some(gone) = removed.get_mut(i) {
                        *gone = true;
                    }
                }
            } else if hits.is_empty() {
                return Err(Refusal::Usage(
                    "A -map matches no streams; to ignore it, add a trailing '?' to the map."
                        .to_owned(),
                ));
            } else {
                for i in hits.into_iter().rev() {
                    if removed.get(i) == Some(&false)
                        && streams.get(i).is_some_and(|s| !disabled(s))
                    {
                        outputs = outputs.saturating_add(1);
                        if outputs <= most {
                            selected.push(i);
                        }
                    }
                }
            }
        }
        if outputs > most {
            return Err(Refusal::not_native(
                "more output streams than CoreAV writes to one file",
            ));
        }
        selected.reverse();
    }
    Ok(selected)
}

fn non_pcm_audio_options(
    command: &Command,
    output: &[(usize, &Stream)],
    decided: &[Option<Codec>],
) -> Result<(), Refusal> {
    if command.encoding.audio_bitrate.is_some()
        && matches!(command.muxer, Muxer::Mp4 | Muxer::Ipod)
        && !command
            .codecs
            .iter()
            .any(|(_, codec)| matches!(codec, Codec::Audio(_) | Codec::AviAudio(_)))
        && !output.iter().zip(decided).any(|((_, stream), codec)| {
            stream.kind == StreamKind::Audio
                && *codec == Some(Codec::Audio(args::AudioEncoder::Aac))
        })
    {
        return Err(Refusal::NotNative(NotNative::option(
            "-b:a",
            None,
            "'-b:a' without an explicit audio encoder requires selected default AAC encoding"
                .to_owned(),
        )));
    }
    for (option, asked) in [
        ("-ar", command.sample_rate.map(i64::from)),
        ("-ac", command.channels.map(i64::from)),
    ] {
        let Some(asked) = asked else { continue };
        let mut audio = output
            .iter()
            .zip(decided)
            .filter(|((_, stream), _)| stream.kind == StreamKind::Audio)
            .peekable();
        if audio.peek().is_none()
            || !audio.all(|((_, stream), codec)| {
                if !matches!(codec, Some(Codec::Audio(_))) {
                    return false;
                }
                let opus = matches!(codec, Some(Codec::Audio(args::AudioEncoder::Libopus)));
                if option == "-ac" {
                    return int(stream, "channels") == asked || opus && matches!(asked, 1 | 2);
                }
                if opus {
                    return matches!(asked, 8_000 | 12_000 | 16_000 | 24_000 | 48_000);
                }
                stream.entries.iter().any(|(key, value)| {
                    *key == "sample_rate"
                        && matches!(value, Value::Unit(rate, Unit::Hertz) if *rate == asked)
                })
            })
        {
            return Err(Refusal::NotNative(NotNative::option(
                option,
                None,
                format!(
                    "'{option}' is not supported: native audio encoding requires unchanged sample rate and channels, or with libopus 8000, 12000, 16000, 24000 or 48000 Hz and 1 or 2 channels"
                ),
            )));
        }
    }
    Ok(())
}

/// The first of `reports` with chapters, whose chapters `ffmpeg` writes even
/// when no stream of it is selected. Those of a track over a limit are not in
/// the report, nor are ones that all have no length at 0 s.
fn with_chapters(reports: &[Report]) -> Option<&Report> {
    reports.iter().find(|report| {
        !report.chapters.is_empty()
            || report.chapters_incomplete
            || report.streams.iter().any(is_chapter_track)
    })
}

/// The chapters of an MP4 copy from `reports`.
fn inputs_chapters(reports: &[Report]) -> Chapters {
    let Some(report) = with_chapters(reports) else {
        return Chapters::default();
    };
    let origin = copy_origin(report);
    let first = reports.first().is_some_and(|r| std::ptr::eq(r, report));
    Chapters {
        // The first input's list is copied as it is stored, from its time 0.
        nero_list: origin.num != 0 || !first,
        ..mp4_chapters(report, origin).into_iter().collect()
    }
}

/// Whether `ffprobe` lists a track of an MP4 or MOV file as data because
/// another one names it as its chapters.
fn is_chapter_track(stream: &Stream) -> bool {
    let entry = |name: &str, values: &[&str]| {
        let mut entries = stream.entries.iter();
        entries.any(|(key, value)| {
            *key == name && matches!(value, Value::Str(value) if values.contains(&value.as_str()))
        })
    };
    stream.kind == StreamKind::Data
        && entry("codec_name", &["bin_data"])
        && entry("codec_tag_string", &["text", "tx3g"])
}

/// `selected` without the chapter tracks that an MP4 copy selects: the
/// output's own track has their chapters. They stay where that track would lack
/// some, as those of a second track or input, where the track is mapped twice,
/// where nothing else is selected, or
/// where a codec option names another stream by its place after them.
fn without_chapter_tracks(
    command: &Command,
    reports: &[Report],
    selected: Vec<usize>,
) -> Vec<usize> {
    let written = |report: &&Report| {
        let tracks = report.streams.iter().filter(|s| is_chapter_track(s));
        !report.chapters.is_empty() && !report.chapters_incomplete && tracks.count() <= 1
    };
    let source = with_chapters(reports).filter(written);
    let Some(source) = source.filter(|_| command.muxer == Muxer::Mp4) else {
        return selected;
    };
    let (streams, _) = input_streams(reports);
    let output: Vec<(usize, &Stream)> = selected
        .iter()
        .filter_map(|i| streams.get(*i).map(|stream| (*i, *stream)))
        .collect();
    let (tracks, others): (Vec<_>, Vec<_>) = output
        .iter()
        .zip(codecs(command, &output))
        .partition(|((_, stream), _)| is_chapter_track(stream));
    let copied = tracks.iter().all(|((_, stream), codec)| {
        *codec == Some(Codec::Copy) && source.streams.iter().any(|s| std::ptr::eq(s, *stream))
    });
    let (kept, wanted): (Vec<_>, Vec<_>) = others.into_iter().unzip();
    if copied && tracks.len() <= 1 && !kept.is_empty() && codecs(command, &kept) == wanted {
        kept.iter().map(|(i, _)| *i).collect()
    } else {
        selected
    }
}

/// The streams of all `reports`, and which of them each input has.
fn input_streams(reports: &[Report]) -> (Vec<&Stream>, Vec<std::ops::Range<usize>>) {
    let mut streams = Vec::new();
    let mut ranges = Vec::new();
    for report in reports {
        let start = streams.len();
        streams.extend(&report.streams);
        ranges.push(start..streams.len());
    }
    (streams, ranges)
}

/// The maps of a command that encodes streams of the first of several MP4
/// inputs, which writes what the command with that input alone writes, or
/// `None` for one that [`plan_inputs`] plans or refuses. `ffmpeg` takes the
/// output's metadata from the first input, and its chapters from any.
fn first_input_encode(
    command: &Command,
    reports: &[Report],
) -> Result<Option<Vec<args::Map>>, Refusal> {
    let (streams, ranges) = input_streams(reports);
    let Ok(selected) = select_sources(command, &streams, &ranges) else {
        return Ok(None);
    };
    let output: Vec<(usize, &Stream)> = selected
        .iter()
        .filter_map(|i| streams.get(*i).map(|stream| (*i, *stream)))
        .collect();
    if command.muxer != Muxer::Mp4
        || codecs(command, &output)
            .iter()
            .all(|codec| *codec == Some(Codec::Copy))
    {
        return Ok(None);
    }
    if reports
        .iter()
        .any(|report| format_name(report) != Some("mov,mp4,m4a,3gp,3g2,mj2"))
    {
        return Err(Refusal::not_native(
            "multiple inputs of other containers than MP4/MOV",
        ));
    }
    // The encode reads the first input's.
    if with_chapters(reports)
        .is_some_and(|with| reports.first().is_some_and(|r| !std::ptr::eq(r, with)))
    {
        return Err(Refusal::not_native("chapters with several inputs"));
    }
    if !ranges
        .first()
        .is_some_and(|first| selected.iter().all(|i| first.contains(i)))
    {
        return Err(Refusal::not_native(
            "encoding with a selected stream of another input than the first",
        ));
    }
    Ok(Some(
        selected
            .into_iter()
            .map(|index| args::Map {
                file: 0,
                remove: false,
                spec: Spec::Index(index),
            })
            .collect(),
    ))
}

fn plan_inputs(command: &Command, reports: &[Report]) -> Result<Job, Refusal> {
    if command.muxer != Muxer::Mp4 || command.map_metadata != MapMetadata::Default {
        return Err(Refusal::not_native(
            "multiple-input output other than MP4 with default metadata",
        ));
    }
    non_pcm_audio_options(command, &[], &[])?;
    if command.seek.is_some()
        || command.duration.is_some()
        || command.until.is_some()
        || command.frames.limit.is_some()
    {
        return Err(Refusal::not_native("seeking or trimming several inputs"));
    }
    if (args::Encoding {
        threads: None,
        ..command.encoding.clone()
    }) != args::Encoding::default()
    {
        return Err(Refusal::not_native("encoding options with several inputs"));
    }
    let first = reports
        .first()
        .ok_or_else(|| Refusal::Usage("No input file".to_owned()))?;
    for report in reports {
        if format_name(report) != Some("mov,mp4,m4a,3gp,3g2,mj2") {
            return Err(Refusal::not_native(
                "multiple inputs of other containers than MP4/MOV",
            ));
        }
        if input_start(report).num < 0 || copy_origin(report).num < 0 {
            return Err(Refusal::not_native(
                "multiple inputs whose presentation starts before time zero",
            ));
        }
    }
    whole_chapters(reports)?;
    chapters_kept_late(reports)?;
    let chapters = inputs_chapters(reports);
    let (streams, ranges) = input_streams(reports);
    let selected = select_sources(command, &streams, &ranges)?;
    let selected = without_chapter_tracks(command, reports, selected);
    let output: Vec<(usize, &Stream)> = selected
        .iter()
        .filter_map(|i| streams.get(*i).map(|stream| (*i, *stream)))
        .collect();
    if codecs(command, &output)
        .iter()
        .any(|codec| *codec != Some(Codec::Copy))
    {
        return Err(Refusal::not_native("encoding with several inputs"));
    }
    let mut mapped = Vec::new();
    for index in selected {
        let (input, range) = ranges
            .iter()
            .enumerate()
            .find(|(_, range)| range.contains(&index))
            .ok_or_else(|| Refusal::Usage("Invalid selected input stream".to_owned()))?;
        let stream = index.saturating_sub(range.start);
        let selected = streams
            .get(index)
            .ok_or_else(|| Refusal::Usage("Invalid selected input stream".to_owned()))?;
        if !matches!(selected.kind, StreamKind::Video | StreamKind::Audio) {
            return Err(Refusal::not_native(
                "copying non-audio/video streams from several inputs",
            ));
        }
        if selected.attached_pic {
            return Err(Refusal::not_native(
                "selected cover pictures with several inputs",
            ));
        }
        mapped.push(InputStream { input, stream });
    }
    let first_streams: Vec<usize> = mapped
        .iter()
        .filter(|s| s.input == 0)
        .map(|s| s.stream)
        .collect();
    if mapped.iter().all(|stream| stream.input == 0) {
        return Ok(Job::Remux {
            left_out_covers: left_out_covers(first, &first_streams),
            timecodes: timecodes(reports, mapped.into_iter()),
            chapters,
            streams: first_streams,
            matroska: false,
            tags: None,
            origin: Some(copy_origin(first)).filter(|start| start.num != 0),
        });
    }
    let compatibility = command.maps.is_empty()
        || output
            .iter()
            .any(|(_, stream)| stream.kind == StreamKind::Video)
            && mapped
                .first()
                .is_some_and(|first| mapped.iter().any(|stream| stream.input != first.input));
    let timecodes = timecodes(reports, mapped.iter().copied());
    Ok(Job::RemuxInputs {
        streams: mapped,
        left_out_covers: left_out_covers(first, &first_streams),
        options: RemuxInputsOptions {
            movie_timescale: None,
            interleave_packets: true,
            round_delays: false,
            rebuild_durations: compatibility,
            enable_first_tracks: true,
            ffmpeg_brands: true,
            origins: reports.iter().map(copy_origin).collect(),
            timecodes,
            chapters,
            encoded_sound: false,
        },
    })
}

/// A start and an end on the timeline of the input, without an end up to its
/// own.
type Range = (Rational, Option<Rational>);

impl Job {
    /// Whether the output holds the packets of the input, not a decode of it.
    fn copies(&self) -> bool {
        matches!(
            self,
            Job::Remux { .. }
                | Job::RemuxInputs { .. }
                | Job::Clip(..)
                | Job::AudioClip(..)
                | Job::ExtractAudio { .. }
                | Job::MatroskaOutput { .. }
                | Job::Join { .. }
                | Job::Split(_)
                | Job::Mpegts(..)
        )
    }
}

/// The job for these inputs. A stream copy is planned, and so admitted, with
/// [`Report::for_copy`]; beside it comes the copy that subtracts the start
/// `ffprobe` states, when that is another one.
fn plan_admitted(
    reports: &[Report],
    plan: impl Fn(&[Report]) -> Result<Job, Refusal>,
) -> Result<(Job, Option<Job>), Refusal> {
    let stated = plan(reports);
    if reports.iter().all(|r| r.copy_timing.is_none())
        || stated.as_ref().is_ok_and(|job| !job.copies())
    {
        return stated.map(|job| (job, None));
    }
    let admitted: Vec<Report> = reports.iter().map(Report::for_copy).collect();
    match plan(&admitted) {
        // A clip names both itself, so that its source is read twice at most.
        Ok(Job::Clip(main, counted, chapters)) => {
            let counted = counted.unwrap_or((main.start, main.end));
            let clip = match stated {
                Ok(Job::Clip(clip, ..)) => clip,
                _ => main,
            };
            Ok((Job::Clip(clip, Some(counted), chapters), None))
        }
        Ok(Job::AudioClip(main, counted, chapters)) => {
            let counted = counted.unwrap_or((main.start, main.end));
            let clip = match stated {
                Ok(Job::AudioClip(clip, ..)) => clip,
                _ => main,
            };
            Ok((Job::AudioClip(clip, Some(counted), chapters), None))
        }
        Ok(job) if job.copies() => {
            // A late copy refused for its chapters is not made from another start.
            let moves = matches!(
                &job,
                Job::Remux {
                    origin: Some(_),
                    ..
                }
            );
            if stated.is_err() && (moves || reports.len() > 1) {
                chapters_kept_late(reports)?;
            }
            let corrected = stated.ok().filter(|other| *other != job);
            Ok((job, corrected))
        }
        Ok(_) => stated.map(|job| (job, None)),
        Err(refusal) => Err(stated.err().unwrap_or(refusal)),
    }
}

/// An output that knows whether a writer has begun to write, which it does
/// once it has checked its whole source. Without a destination it stops the
/// writer there.
struct Begun<'a> {
    out: Option<&'a mut dyn Write>,
    begun: bool,
}

impl Write for Begun<'_> {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        self.begun = true;
        match &mut self.out {
            Some(out) => out.write(bytes),
            None => Err(std::io::Error::other("the copy is only checked")),
        }
    }

    fn flush(&mut self) -> std::io::Result<()> {
        self.out.as_mut().map_or(Ok(()), |out| out.flush())
    }
}

/// Clips `range`, or `otherwise` where the writer refuses `range` before it
/// writes.
fn clip_or<T>(
    range: Range,
    otherwise: Option<Range>,
    out: &mut dyn Write,
    clip: impl Fn(Range, &mut dyn Write) -> Result<T, WriteFailure>,
) -> Result<T, WriteFailure> {
    let mut begun = Begun {
        out: Some(&mut *out),
        begun: false,
    };
    match (clip(range, &mut begun), otherwise) {
        (
            Err(WriteFailure::Rejected(Failure::Library(coreav_isobmff::Error::Unsupported {
                ..
            }))),
            Some(otherwise),
        ) if !begun.begun && otherwise != range => clip(otherwise, out),
        (clipped, _) => clipped,
    }
}

/// Writes `job`, or `corrected` where the writer takes both. `write` is told
/// whether to round delays between two ticks, which only `corrected` does.
fn write_admitted<T>(
    job: &Job,
    corrected: Option<&Job>,
    out: &mut dyn Write,
    mut write: impl FnMut(&Job, bool, &mut dyn Write) -> Result<T, WriteFailure>,
) -> Result<T, WriteFailure> {
    let Some(corrected) = corrected else {
        return write(job, false, out);
    };
    let mut check = Begun {
        out: None,
        begun: false,
    };
    if let Err(failure) = write(job, false, &mut check)
        && !check.begun
    {
        return Err(failure);
    }
    let mut output = Begun {
        out: Some(&mut *out),
        begun: false,
    };
    match write(corrected, true, &mut output) {
        Err(_) if !output.begun => write(job, false, out),
        written => written,
    }
}

/// The reason a writer gives for a source it does not implement, as
/// opposed to one it rejects.
fn not_native_reason(failure: &WriteFailure) -> Option<&'static str> {
    match failure {
        WriteFailure::Rejected(Failure::Library(coreav_isobmff::Error::Unsupported { reason }))
        | WriteFailure::Rejected(Failure::Matroska(coreav_mkv::Error::Unsupported { reason })) => {
            Some(reason)
        }
        WriteFailure::Rejected(Failure::Library(coreav_isobmff::Error::CodecNotAllowed {
            ..
        }))
        | WriteFailure::Rejected(Failure::Matroska(coreav_mkv::Error::CodecNotAllowed {
            ..
        })) => Some("a codec that CoreAV does not copy"),
        // A writer's arithmetic, which has no place in the file.
        WriteFailure::Rejected(Failure::Library(coreav_isobmff::Error::Overflow { offset: 0 })) => {
            Some("times that do not fit CoreAV's arithmetic")
        }
        _ => None,
    }
}

/// What `-n` ends with when `path` exists. FFmpeg looks for a file of the
/// output's own name, never for the images or segments a pattern names, and
/// replaces those: keeping them is an error of its own.
fn kept(command: &Command, path: &Path) -> Refusal {
    let message = format!("File '{}' already exists. Exiting.", path.display());
    if path == Path::new(&command.output) {
        Refusal::Exists(message)
    } else {
        Refusal::Usage(message)
    }
}

/// Whether an existing output may be replaced, as `-y` and `-n` say.
fn may_replace(command: &Command, path: &Path) -> Result<bool, Refusal> {
    let exists = std::fs::symlink_metadata(path).is_ok();
    match command.overwrite {
        Overwrite::Yes => Ok(true),
        Overwrite::No if exists => Err(kept(command, path)),
        Overwrite::Ask if exists => Err(Refusal::not_native(
            "asking whether to overwrite an existing output (pass -y or -n)",
        )),
        Overwrite::No | Overwrite::Ask => Ok(false),
    }
}

/// How the output of `command` at `path` is to be put there. No writer can
/// open its file without this answer, so planning ends here.
pub(crate) fn check_output(command: &Command, path: &Path) -> Result<output::Placement, Refusal> {
    let force = may_write(command, path)?;
    match command.stage {
        Stage::Alone => Ok(output::Placement::Now { force }),
        Stage::Planning => Err(several::planned()),
        Stage::Held(index) => Ok(output::Placement::Held(index)),
    }
}

/// [`check_output`] for a writer that puts its files in place itself, and so
/// can't be one of several outputs.
fn check_placed_output(command: &Command, path: &Path) -> Result<bool, Refusal> {
    if command.stage != Stage::Alone {
        return Err(Refusal::not_native(
            "several outputs that are not one file each",
        ));
    }
    may_write(command, path)
}

/// Whether the output of `command` at `path` replaces a file, if it may be
/// written.
fn may_write(command: &Command, path: &Path) -> Result<bool, Refusal> {
    let input = command.input_file();
    also_an_input(command, path, &[])?;
    if output::check_regular_file(path).is_err() {
        return Err(Refusal::not_native(
            "output to a non-regular destination, linked file or unwritable file",
        ));
    }
    let force = may_replace(command, path)?;
    if let Some(message) = output::refuse_output(input, path, force) {
        return Err(Refusal::Usage(message));
    }
    Ok(force)
}

/// Refuses an output that is an input of `command`, or a file that its
/// concat list names (`listed`). With `-n` it is an output that exists.
fn also_an_input(command: &Command, path: &Path, listed: &[PathBuf]) -> Result<(), Refusal> {
    let refused = |message| match command.overwrite {
        Overwrite::No => kept(command, path),
        Overwrite::Yes | Overwrite::Ask => Refusal::Usage(message),
    };
    if let Some(message) = command
        .input_file()
        .and_then(|input| output::input_alias(input, path))
    {
        return Err(refused(message));
    }
    if command
        .more_inputs
        .iter()
        .any(|input| output::same_file(Path::new(input), path))
    {
        return Err(refused(
            "The output is also an input file; write to another path".to_owned(),
        ));
    }
    if listed.iter().any(|input| output::same_file(input, path)) {
        return Err(refused(format!(
            "{} is an input file; write the output to another path",
            path.display()
        )));
    }
    Ok(())
}

/// Writes the output of `job`: to a temporary file next to each output,
/// moved into place only once the whole job succeeded. A transcode is
/// [`encode::write`]'s, in a build that has it.
fn write(command: &Command, job: &Job, corrected: Option<&Job>) -> Result<serde_json::Value, Stop> {
    if let Job::Mpegts(streams, service) = job {
        return ts::write(command, *streams, service);
    }
    if let Job::RawAudio(plan) = job {
        return raw_audio::write(command, plan);
    }
    if let Job::Avi { streams } = job {
        return avi::write(command, streams);
    }
    if let Job::Pcm {
        stream,
        samples,
        frames_before,
        mask,
        format,
    } = job
    {
        return pcm::write(command, *stream, *samples, *frames_before, *mask, *format);
    }
    let input = Path::new(&command.input);
    let (allowlist, mkv_allowlist) = crate::matroska::allowlists(None, false).map_err(|_| {
        Refusal::Usage("the default codec allowlists could not be built".to_owned())
    })?;
    if let Job::Split(options) = job {
        return split(command, options, &allowlist);
    }
    if matches!(
        job,
        Job::Transcode(_) | Job::Ffv1 { .. } | Job::AudioEncode { .. } | Job::Frames { .. }
    ) {
        return Err(Refusal::not_native("encoding, in a build without a decoder backend").into());
    }
    let path = PathBuf::from(&command.output);
    let placement = check_output(command, &path)?;
    if let Job::Join { paths, .. } = job {
        also_an_input(command, &path, paths)?;
    }
    let offsets = match job {
        Job::Join { paths, .. } => concat_offsets(paths)?,
        _ => Vec::new(),
    };
    let mut refused = None;
    if let Job::Remux {
        streams,
        matroska: true,
        ..
    } = job
    {
        let source =
            coreav_mkv::BufferedSource::new(FileSource::open(input).map_err(WriteFailure::from)?);
        coreav_isobmff_write::check_matroska_aac_copy(
            source,
            &coreav_mkv::Limits::default(),
            &Limits::default(),
            &mkv_allowlist,
            streams,
        )
        .map_err(WriteFailure::from)?;
    }
    let copy = |job: &Job, round_delays: bool, out: &mut dyn Write| match job {
        Job::RemuxInputs {
            streams,
            left_out_covers,
            options,
        } => {
            let paths: Vec<&Path> = std::iter::once(input)
                .chain(command.more_inputs.iter().map(Path::new))
                .collect();
            let options = RemuxInputsOptions {
                round_delays,
                ..options.clone()
            };
            let run = |options: &RemuxInputsOptions, out: &mut dyn Write| {
                crate::remux::run_inputs(&paths, streams, left_out_covers, options, &allowlist, out)
                    .map(|summary| {
                        let document = crate::remux::document(&summary, &RemuxOptions::default());
                        let document = with_uncopied(document, &summary.uncopied_metadata);
                        with_too_large(document, summary.metadata_too_large)
                    })
            };
            if options.rebuild_durations {
                return run(&options, out);
            }
            // The order is no reason to refuse a copy that has its own maps
            // and one input: it needs more tables than the copy without it.
            let ordered = RemuxInputsOptions {
                round_delays: true,
                ..options.clone()
            };
            let mut begun = Begun {
                out: Some(&mut *out),
                begun: false,
            };
            match run(&ordered, &mut begun) {
                Err(_) if !begun.begun => {
                    let unordered = RemuxInputsOptions {
                        interleave_packets: false,
                        ..options
                    };
                    run(&unordered, out)
                }
                written => written,
            }
        }
        Job::MatroskaOutput {
            streams,
            matroska,
            metadata,
            incomplete,
            origin,
        } => {
            let source = coreav_isobmff::BufferedSource::new(
                FileSource::open(input).map_err(WriteFailure::from)?,
            );
            coreav_isobmff_write::mkv_output::write_output(
                source,
                &coreav_isobmff_write::mkv_output::OutputOptions {
                    matroska_source: *matroska,
                    doc_type: command
                        .muxer
                        .matroska()
                        .unwrap_or(coreav_mkv::DocType::Matroska),
                    streams: Some(streams.clone()),
                    metadata: Some(metadata),
                    encoders: &[],
                    origin: *origin,
                    unknown_shape: false,
                    frame_rate: None,
                },
                &Limits::default(),
                &coreav_mkv::Limits::default(),
                coreav_isobmff_write::Replacements::<coreav_isobmff::SliceSource<'_>> {
                    video: None,
                    audio: None,
                },
                out,
            )
            .map(|summary| {
                command.replaced_texts.set(summary.replaced_texts);
                if *incomplete || summary.left_out > 0 {
                    command.lacks.add(LEFT_OUT);
                }
                serde_json::Value::Null
            })
            .map_err(|e| WriteFailure::Rejected(Failure::Matroska(e)))
        }
        Job::Remux {
            streams,
            left_out_covers,
            timecodes,
            chapters,
            matroska: false,
            origin,
            tags: _,
        } => {
            let options = RemuxOptions {
                interleave_packets: true,
                round_delays,
                rebuild_durations: true,
                enable_first_tracks: true,
                ffmpeg_brands: true,
                origin: *origin,
                streams: Some(streams.clone()),
                on_unsupported: OnUnsupported::Fail,
                left_out_covers: left_out_covers.clone(),
                timecodes: timecodes.clone(),
                chapters: chapters.clone(),
                ..RemuxOptions::default()
            };
            crate::remux::run(input, &options, &allowlist, out).map(|summary| {
                let document = crate::remux::document(&summary, &options);
                let document = with_uncopied(document, &summary.uncopied_metadata);
                with_too_large(document, summary.metadata_too_large)
            })
        }
        Job::Remux {
            streams,
            chapters,
            matroska: true,
            tags,
            ..
        } => {
            let options = MatroskaRemuxOptions {
                streams: Some(streams.clone()),
                on_unsupported: OnUnsupported::Fail,
                drop_video: false,
                chapters: chapters.clone(),
                ffmpeg_brands: true,
                enable_default_tracks: true,
                metadata: tags.as_ref().map(|tags| tags.metadata.clone().into()),
            };
            coreav_isobmff_write::remux_matroska_compatible(
                coreav_mkv::BufferedSource::new(
                    FileSource::open(input).map_err(WriteFailure::from)?,
                ),
                &coreav_mkv::Limits::default(),
                &Limits::default(),
                &mkv_allowlist,
                &options,
                out,
            )
            .map_err(WriteFailure::from)
            .map(|summary| {
                let incomplete = tags.as_ref().is_some_and(|tags| tags.incomplete);
                note_missing_tags(command, incomplete, summary.left_out_tags);
                command.replaced_texts.set(summary.replaced_texts);
                crate::remux::matroska_document(&summary)
            })
        }
        Job::ExtractAudio {
            stream,
            metadata,
            origin,
            chapters,
            covers,
            all_metadata,
        } => crate::extract::run_from(
            input,
            TrackChoice::Stream(*stream),
            &allowlist,
            *metadata,
            *origin,
            chapters,
            KeptCovers {
                offsets: covers,
                all_metadata: *all_metadata,
            },
            out,
        )
        .map(|summary| {
            let document = crate::extract::document(&summary);
            let document = with_uncopied(document, &summary.uncopied_metadata);
            with_too_large(document, summary.metadata_too_large)
        }),
        Job::Clip(options, otherwise, chapters) => {
            let of = |(start, end)| ClipOptions {
                start,
                end,
                ..*options
            };
            let range = (options.start, options.end);
            if command.input_seek.is_some() {
                clip_or(range, *otherwise, out, |range, out| {
                    crate::clip::run_input_seek(input, &of(range), &allowlist, out)
                })
            } else {
                let otherwise = of(otherwise.unwrap_or(range));
                crate::clip::run_range(input, options, &otherwise, chapters, &allowlist, out)
            }
            .map(|summary| {
                with_too_large(crate::clip::document(&summary), summary.metadata_too_large)
            })
        }
        Job::AudioClip(options, otherwise, chapters) => {
            let clip = |(start, end), out: &mut dyn Write| {
                let options = AudioClipOptions {
                    start,
                    end,
                    ..*options
                };
                crate::clip::run_audio(input, &options, chapters, &allowlist, out)
            };
            clip_or((options.start, options.end), *otherwise, out, clip).map(|summary| {
                let document = crate::clip::audio_document(&summary);
                with_too_large(document, summary.metadata_too_large)
            })
        }
        Job::Join {
            paths,
            video,
            audio,
        } => {
            let options = JoinOptions {
                video: VideoChoice::Stream(*video),
                audio: *audio,
                placement: Placement::At(offsets.clone()),
                compatibility: Some(coreav_isobmff_write::JoinCompatibility {
                    muxer_encoder: MUXER_ENCODER.to_owned(),
                    aac_adtstoasc: command.aac_filter,
                }),
            };
            let summary =
                crate::join::run(paths, &options, &allowlist, out).map_err(|failure| {
                    refused = failure.not_native;
                    WriteFailure::from(failure)
                })?;
            Ok(crate::join::document(&summary, paths))
        }
        Job::Mpegts(..)
        | Job::Avi { .. }
        | Job::Split(_)
        | Job::Transcode(_)
        | Job::Ffv1 { .. }
        | Job::AudioEncode { .. }
        | Job::Pcm { .. }
        | Job::RawAudio(_)
        | Job::Frames { .. } => Ok(serde_json::Value::Null),
    };
    let written = output::to_file(&path, placement, |out| {
        write_admitted(job, corrected, out, copy)
    });
    match (written, refused) {
        (Err(_), Some(words)) => Err(Refusal::not_native(words).into()),
        (Err(failure), None)
            if command.maps.is_empty()
                && !command.more_inputs.is_empty()
                && over_limit(job, &failure) =>
        {
            Err(Refusal::not_native("an automatic copy across inputs above a limit").into())
        }
        (
            Err(WriteFailure::Rejected(Failure::Matroska(coreav_mkv::Error::LimitExceeded {
                ..
            }))),
            None,
        ) if matches!(job, Job::MatroskaOutput { .. }) => {
            Err(Refusal::not_native("a copy into Matroska above a limit").into())
        }
        (written, _) => Ok(written?),
    }
}

/// Whether a copy stopped at a limit, which it checks before it writes a byte.
fn over_limit(job: &Job, failure: &WriteFailure) -> bool {
    matches!(job, Job::Remux { .. } | Job::RemuxInputs { .. })
        && matches!(
            failure,
            WriteFailure::Rejected(Failure::Library(
                coreav_isobmff::Error::LimitExceeded { .. }
            ))
        )
}

/// Writes the segments of a split, each to a temporary file, and moves them
/// to their names once all are written (as `coreav split` does).
fn split(
    command: &Command,
    options: &SplitOptions,
    allowlist: &coreav_isobmff::Allowlist,
) -> Result<serde_json::Value, Stop> {
    let Some(pattern) = Pattern::parse(&command.output) else {
        return Err(Refusal::not_native("a segment name without one %d or %0Nd").into());
    };
    let mut written: Vec<(PathBuf, PathBuf, bool)> = Vec::new();
    let mut refused = None;
    let open = |index: usize| {
        let name = PathBuf::from(pattern.name(index));
        let force = match check_placed_output(command, &name) {
            Ok(force) => force,
            Err(refusal) => {
                refused = Some(refusal);
                return Err(std::io::Error::from(std::io::ErrorKind::AlreadyExists));
            }
        };
        let temporary = output::tagged_temporary_path(&name, &format!("-{index}"));
        let file = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&temporary)?;
        written.push((temporary, name, force));
        Ok(std::io::BufWriter::new(file))
    };
    let summary = match crate::split::run(Path::new(&command.input), options, allowlist, open) {
        Ok(summary) => summary,
        Err(failure) => {
            for (temporary, _, _) in &written {
                let _ = std::fs::remove_file(temporary);
            }
            return Err(match refused {
                Some(refusal) => refusal.into(),
                None => failure.into(),
            });
        }
    };
    for (n, (temporary, name, force)) in written.iter().enumerate() {
        if let Err(error) = output::place(temporary, name, *force) {
            for (rest, _, _) in written.iter().skip(n) {
                let _ = std::fs::remove_file(rest);
            }
            return Err(Stop::Failed(WriteFailure::output(&error)));
        }
    }
    let names: Vec<String> = written
        .iter()
        .map(|(_, name, _)| name.display().to_string())
        .collect();
    let document = crate::split::document(&summary, &names);
    Ok(with_too_large(document, summary.metadata_too_large))
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]

    use super::*;

    #[test]
    fn a_stream_that_is_both_original_and_dub_states_neither() {
        for (names, original) in [
            (&["original"][..], Some(true)),
            (&["dub"], Some(false)),
            (&["original", "dub"], None),
            (&[], None),
        ] {
            let set = names.iter().map(|name| (*name, Value::Int(1)));
            let mut report = Report {
                streams: vec![Stream {
                    disposition: set.collect(),
                    ..assumed(StreamKind::Audio)
                }],
                ..Report::default()
            };
            let source = source_metadata(&mut report, Rational::from_int(0));
            assert_eq!(source.streams[0].flags.original, original, "{names:?}");
        }
    }

    /// The times are those that the pinned FFmpeg writes into Matroska.
    #[test]
    fn chapter_times_are_rounded_to_the_nearest_nanosecond() {
        let times = |base: &str, start: i64, end: i64| {
            let chapter = crate::ffprobe::Chapter {
                entries: vec![
                    ("id", Value::Int(-1)),
                    ("time_base", Value::Str(base.to_owned())),
                    ("start", Value::Int(start)),
                    ("end", Value::Int(end)),
                ],
                tags: Vec::new(),
                shared_tags: Default::default(),
            };
            source_chapter(chapter, Rational::from_int(0)).map(|c| (c.id, c.start_ns, c.end_ns))
        };
        let read = times("1/48000", 500, 2_000);
        assert_eq!(read, Some((u64::MAX, 10_416_667, 41_666_667)));
        let read = times("1/7000", 500, 2_000);
        assert_eq!(read, Some((u64::MAX, 71_428_571, 285_714_286)));
        assert_eq!(times("1/1000", -1, 5), None);
        assert_eq!(times("1/1000", 5, 4), None);
    }

    /// A second chapter track can have other titles, which the output's one
    /// would lack.
    #[test]
    fn only_a_single_mapped_chapter_track_is_replaced() {
        let text = Stream {
            entries: vec![
                ("codec_name", Value::Str("bin_data".into())),
                ("codec_tag_string", Value::Str("text".into())),
            ],
            ..assumed(StreamKind::Data)
        };
        let report = |tracks: usize, incomplete: bool| Report {
            streams: std::iter::once(assumed(StreamKind::Video))
                .chain(std::iter::repeat_with(|| text.clone()).take(tracks))
                .collect(),
            chapters: vec![crate::ffprobe::Chapter {
                entries: Vec::new(),
                tags: Vec::new(),
                shared_tags: None,
            }],
            chapters_incomplete: incomplete,
            ..Report::default()
        };
        for (maps, reports, expected) in [
            ("-map 0", vec![report(1, false)], vec![0]),
            ("-map 0", vec![report(1, true)], vec![0, 1]),
            (
                "-map 0:v -map 0:1 -map 0:1",
                vec![report(1, false)],
                vec![0, 1, 1],
            ),
            ("-map 0", vec![report(2, false)], vec![0, 1, 2]),
            ("-map 0:v -map 0:2", vec![report(2, false)], vec![0, 2]),
            ("-map 0", vec![report(1, false), report(1, false)], vec![0]),
            (
                "-map 0 -map 1",
                vec![report(1, false), report(1, false)],
                vec![0, 1, 2, 3],
            ),
        ] {
            let inputs = "-i in.mp4 ".repeat(reports.len());
            let words = format!("{inputs}{maps} -c copy out.mp4");
            let words: Vec<_> = words.split(' ').map(str::to_owned).collect();
            let command = args::parse(&words).ok().unwrap();
            let (streams, ranges) = input_streams(&reports);
            let selected = select_sources(&command, &streams, &ranges).ok().unwrap();
            assert_eq!(
                without_chapter_tracks(&command, &reports, selected),
                expected,
                "{words:?}"
            );
        }
    }

    /// A Matroska tag of a chapter can name its title in capitals.
    #[test]
    fn a_chapter_s_title_is_found_in_any_case() {
        for name in ["title", "TITLE"] {
            let chapter = SourceChapter {
                id: 0,
                start_ns: 0,
                end_ns: 1,
                tags: vec![(name.to_owned(), "a".to_owned())],
                shared_tags: Default::default(),
            };
            assert_eq!(
                mp4_chapter(&chapter, &Default::default()).title.as_deref(),
                Some("a")
            );
        }
    }

    /// The start of a stream and of its file can round to different
    /// microseconds where the Matroska clock is finer than that.
    #[test]
    fn a_matroska_file_starts_at_zero_unless_a_stream_starts_before() {
        let starts = |name: &str, file: f64, streams: &[f64]| {
            let stream = |start: &f64| Stream {
                entries: vec![("start_time", Value::Time(*start))],
                ..assumed(StreamKind::Video)
            };
            starts_at_zero(&Report {
                format: vec![
                    ("format_name", Value::Str(name.to_owned())),
                    ("start_time", Value::Time(file)),
                ],
                streams: streams.iter().map(stream).collect(),
                ..Report::default()
            })
        };
        let matroska = "matroska,webm";
        for (file, streams, expected) in [
            (0.0, &[0.0, 0.021][..], true),
            (0.0, &[0.000_001], true),
            (0.0, &[], true),
            (1.5, &[0.0, 1.5], true),
            (1.5, &[1.5, 1.521], false),
            (0.0, &[-0.5, 0.0], false),
            (1.5, &[-0.5, 1.5], false),
            (-0.021, &[-0.021, 0.0], false),
            (-0.000_001, &[0.0], false),
        ] {
            assert_eq!(starts(matroska, file, streams), expected, "{streams:?}");
        }
        assert!(!starts("mov,mp4,m4a,3gp,3g2,mj2", 1.5, &[0.0, 1.5]));
    }

    /// As the pinned FFmpeg has them in the copy of a file that starts late.
    #[test]
    fn chapters_of_a_late_file_count_from_its_start() {
        let origin = Rational::new(1_500_400, 1_000_000).unwrap();
        let moved = |start: i64, end: i64| {
            let chapter = crate::ffprobe::Chapter {
                entries: vec![
                    ("id", Value::Int(1)),
                    ("time_base", Value::Str("1/1000".to_owned())),
                    ("start", Value::Int(start)),
                    ("end", Value::Int(end)),
                ],
                tags: Vec::new(),
                shared_tags: Default::default(),
            };
            let chapter = source_chapter(chapter, origin)?;
            Some((chapter.start_ns / 1_000_000, chapter.end_ns / 1_000_000))
        };
        assert_eq!(moved(0, 1_499), None);
        assert_eq!(moved(0, 1_500), Some((0, 0)));
        assert_eq!(moved(1_000, 2_000), Some((0, 500)));
        assert_eq!(moved(2_000, 9_000), Some((500, 7_500)));
    }

    #[test]
    fn only_a_lossy_encode_beside_video_goes_to_ffmpeg_when_the_source_is_damaged() {
        for (line, expected) in [
            ("-i in.mp4 out.mp4", true),
            ("-i in.mp4 out.mkv", true),
            ("-i in.mkv -c:v copy -c:a aac out.mkv", true),
            ("-i in.mp4 -an out.mkv", true),
            ("-i in.mp4 -vn out.mp4", false),
            ("-i in.mp4 -vn out.mkv", false),
            ("-i in.mp4 -map 0:v -c:v libx264 out.mka", true),
            ("-i in.mp4 out.mka", false),
            ("-i in.mp4 -c copy out.mkv", false),
            ("-i in.mp4 -an -c:v copy out.mp4", false),
            ("-i in.mp4 -c:v ffv1 out.mkv", false),
            ("-i in.mp4 out.avi", false),
            ("-i in.mp4 out.wav", false),
            ("-f concat -i list.txt out.mp4", false),
            ("-f concat -i list.txt -c:v libx264 out.mkv", false),
        ] {
            let words: Vec<_> = line.split(' ').map(str::to_owned).collect();
            let command = args::parse(&words);
            assert!(command.is_ok(), "{line}");
            assert_eq!(
                would_encode_with_video(&command.unwrap()),
                expected,
                "{line}"
            );
        }
    }

    #[test]
    fn only_commands_with_these_options_go_to_ffmpeg_when_they_fail() {
        use coreav_decode::{Error, ErrorKind};
        for (line, expected) in [
            ("-i in.mp4 -c:v libx264 out.flv", true),
            ("-re -i in.mp4 -c:v libx264 out.mp4", true),
            ("-re -i in.mp4 -c:v libx264 out.mkv", true),
            ("-i in.mp4 -c:v libx264 -g 10 out.mp4", true),
            ("-i in.mp4 out.m3u8", true),
            ("-i in.mp4 -c copy -f hls out", true),
            ("-i in.mp4 -c:v libx264 -level 3 out.mp4", true),
            ("-i in.mp4 -c:v libx264 -profile:v main out.mkv", true),
            ("-i in.mp4 -c:v libx264 out.mp4", false),
        ] {
            let words: Vec<_> = line.split(' ').map(str::to_owned).collect();
            let command = args::parse(&words).ok().unwrap();
            for wrap in [Failure::VideoDecode, Failure::Encode] {
                for kind in [ErrorKind::Timeout, ErrorKind::Io, ErrorKind::Limit] {
                    let failure = WriteFailure::Rejected(wrap(Error::new(kind, "")));
                    let reason = left_to_ffmpeg(&command, Some(&[]), &failure);
                    let expected = expected && kind != ErrorKind::Timeout;
                    assert_eq!(reason.is_some(), expected, "{line} {kind:?}");
                }
            }
        }
    }

    /// Whatever else would hand the command over.
    #[test]
    fn a_time_limit_reached_is_never_left_to_ffmpeg() {
        use coreav_decode::{Error, ErrorKind};
        for wrap in [Failure::VideoDecode, Failure::Encode] {
            let failed = |kind| Stop::Failed(WriteFailure::Rejected(wrap(Error::new(kind, ""))));
            let ways: &[fn(Stop) -> Stop] = &[
                |stop| filtered_join(true, stop),
                several::refused,
                null::handed,
                #[cfg(feature = "thumbnail")]
                |stop| match frames::pipe_result::<()>(false, Err(stop)) {
                    Err(stop) => stop,
                    Ok(()) => Stop::Interrupted,
                },
            ];
            for (at, way) in ways.iter().enumerate() {
                let stop = way(failed(ErrorKind::Limit));
                assert!(matches!(stop, Stop::Refused(_)), "{at}");
                let stop = way(failed(ErrorKind::Timeout));
                assert!(matches!(stop, Stop::Failed(_)), "{at}");
            }
        }
    }

    #[test]
    fn a_failed_h264_encode_of_a_matroska_source_goes_to_ffmpeg() {
        use coreav_decode::{Error, ErrorKind};
        let report = |format: &str| Report {
            streams: [StreamKind::Video, StreamKind::Audio].map(assumed).into(),
            format: vec![("format_name", Value::Str(format.to_owned()))],
            ..Report::default()
        };
        for (line, format, expected) in [
            ("-i in -c:v libx264 out.mp4", "matroska,webm", true),
            (
                "-i in -c:v libx264 -c:a copy out.mkv",
                "matroska,webm",
                true,
            ),
            ("-i in out.mp4", "matroska,webm", true),
            ("-i in -c:v copy -c:a aac out.mp4", "matroska,webm", false),
            (
                "-i in -c:v libx264 out.mp4",
                "mov,mp4,m4a,3gp,3g2,mj2",
                false,
            ),
        ] {
            let words: Vec<_> = line.split(' ').map(str::to_owned).collect();
            let command = args::parse(&words).ok().unwrap();
            for kind in [ErrorKind::Timeout, ErrorKind::Limit] {
                let failure = WriteFailure::Rejected(Failure::Encode(Error::new(kind, "")));
                let reason = left_to_ffmpeg(&command, Some(&[report(format)]), &failure);
                let expected = expected && kind != ErrorKind::Timeout;
                assert_eq!(reason.is_some(), expected, "{line} {format} {kind:?}");
            }
        }
    }

    #[test]
    fn a_failed_command_that_moves_chapters_goes_to_ffmpeg() {
        use coreav_decode::{Error, ErrorKind};
        let report = |chapters: usize| Report {
            streams: [StreamKind::Video, StreamKind::Audio].map(assumed).into(),
            chapters: std::iter::repeat_with(|| crate::ffprobe::Chapter {
                entries: Vec::new(),
                tags: Vec::new(),
                shared_tags: None,
            })
            .take(chapters)
            .collect(),
            ..Report::default()
        };
        for (line, chapters, expected) in [
            ("-i in.mp4 -c:v libx264 -c:a copy out.mp4", 1, true),
            ("-i in.mp4 -c:v copy -c:a aac out.mp4", 1, true),
            ("-i in.mp4 -vn -c:a aac out.m4a", 1, true),
            ("-i in.mp4 -vn out.mp3", 1, true),
            ("-i in.mp4 -c:v libx264 -c:a copy out.mp4", 0, false),
            ("-i in.mp4 -c copy out.mp4", 1, false),
            ("-i in.mp4 -t 1 -c copy out.mp4", 1, false),
            ("-i in.mp4 -vn out.wav", 1, false),
        ] {
            let words: Vec<_> = line.split(' ').map(str::to_owned).collect();
            let command = args::parse(&words).ok().unwrap();
            let failures = [
                WriteFailure::Object {
                    json: serde_json::Value::Null,
                    io: false,
                },
                WriteFailure::Rejected(Failure::Encode(Error::new(ErrorKind::Timeout, ""))),
            ];
            for failure in failures {
                let reason = left_to_ffmpeg(&command, Some(&[report(chapters)]), &failure);
                let expected = expected && !failure.is_timeout();
                assert_eq!(reason.is_some(), expected, "{line} {chapters}");
            }
        }
    }

    #[test]
    fn input_seek_preflight_refuses_unpreserved_context() {
        let report = Report {
            guessed_rates: Vec::new(),
            unstarted: Vec::new(),
            decoded_start: None,
            streams: vec![Stream {
                kind: StreamKind::Video,
                attached_pic: false,
                entries: Vec::new(),
                disposition: Vec::new(),
                tags: Vec::new(),
                side_data: Vec::new(),
            }],
            format: vec![
                (
                    "format_name",
                    Value::Str("mov,mp4,m4a,3gp,3g2,mj2".to_owned()),
                ),
                ("start_time", Value::Time(0.0)),
            ],
            iso_names_supported: Some(true),
            iso_track_names: Vec::new(),
            iso_tags_unread: false,
            iso_boxed_tags_unread: false,
            iso_track_tags_unread: Vec::new(),
            replaced_texts: Default::default(),
            ..Report::default()
        };
        let command = args::parse(
            &[
                "-ss", "0.2", "-i", "in.mp4", "-an", "-c", "copy", "-t", "1", "out.mp4",
            ]
            .map(str::to_owned),
        )
        .unwrap();
        assert!(matches!(plan(&command, &report, None), Ok(Job::Clip(..))));
        for (seek, bound, end) in [
            ("0.200000001", "-t", "1"),
            ("0.2", "-t", "1.000000001"),
            ("0.2", "-to", "1.000000001"),
        ] {
            let command = args::parse(
                &[
                    "-ss", seek, "-i", "in.mp4", "-an", "-c", "copy", bound, end, "out.mp4",
                ]
                .map(str::to_owned),
            )
            .unwrap();
            assert!(matches!(
                plan(&command, &report, None),
                Err(Refusal::NotNative(_))
            ));
        }
        let mut negative = report.clone();
        negative.format.retain(|(key, _)| *key != "start_time");
        negative.format.push(("start_time", Value::Time(-0.08)));
        let mut titled = report.clone();
        titled
            .format_tags
            .push(("title".to_owned(), "Source title".to_owned()));
        let mut chapters = report.clone();
        chapters.chapters.push(crate::ffprobe::Chapter {
            entries: Vec::new(),
            tags: Vec::new(),
            shared_tags: Default::default(),
        });
        for rejected in [negative, titled, chapters] {
            assert!(matches!(
                plan(&command, &rejected, None),
                Err(Refusal::NotNative(_))
            ));
        }
        for completeness in [None, Some(false)] {
            let mut rejected = report.clone();
            rejected.iso_names_supported = completeness;
            assert!(matches!(
                plan(&command, &rejected, None),
                Err(Refusal::NotNative(_))
            ));
        }
        let mut side_data = report.clone();
        side_data
            .streams
            .first_mut()
            .unwrap()
            .side_data
            .push(crate::ffprobe::SideData {
                typ: "display_matrix",
                entries: Vec::new(),
            });
        let mut disposition = report.clone();
        disposition
            .streams
            .first_mut()
            .unwrap()
            .disposition
            .push(("forced", Value::Int(1)));
        for rejected in [side_data, disposition] {
            assert!(matches!(
                plan(&command, &rejected, None),
                Err(Refusal::NotNative(_))
            ));
        }
        for (key, value) in [("title", "Source stream"), ("handler_name", "Custom video")] {
            let mut rejected = report.clone();
            rejected
                .streams
                .first_mut()
                .unwrap()
                .tags
                .push((key.to_owned(), value.to_owned()));
            assert!(matches!(
                plan(&command, &rejected, None),
                Err(Refusal::NotNative(_))
            ));
        }
    }

    #[test]
    fn ordinary_copy_origin_plans_iso_audio_and_video() {
        let mut report = Report {
            guessed_rates: Vec::new(),
            unstarted: Vec::new(),
            decoded_start: None,
            streams: vec![Stream {
                kind: StreamKind::Video,
                attached_pic: false,
                entries: vec![],
                disposition: vec![],
                tags: vec![],
                side_data: vec![],
            }],
            format: vec![
                (
                    "format_name",
                    Value::Str("mov,mp4,m4a,3gp,3g2,mj2".to_owned()),
                ),
                ("start_time", Value::Time(0.08)),
            ],
            ..Report::default()
        };
        let command =
            args::parse(&["-i", "in.mp4", "-map", "0", "-c", "copy", "out.mp4"].map(str::to_owned))
                .unwrap();
        let origin = Rational::new(2, 25).unwrap();
        assert!(matches!(plan(&command, &report, None),
            Ok(Job::Remux { origin: Some(value), .. }) if value == origin));
        let set_start = |report: &mut Report, seconds| {
            report.format.retain(|(key, _)| *key != "start_time");
            report.format.push(("start_time", Value::Time(seconds)));
        };
        set_start(&mut report, 0.0);
        assert!(matches!(
            plan(&command, &report, None),
            Ok(Job::Remux { origin: None, .. })
        ));
        set_start(&mut report, -0.08);
        assert!(matches!(
            plan(&command, &report, None),
            Err(Refusal::NotNative(_))
        ));
        set_start(&mut report, 0.08);
        report.streams.extend(report.streams.clone());
        assert!(matches!(plan(&command, &report, None),
            Ok(Job::Remux { origin: Some(value), .. }) if value == origin));
        for (kind, native) in [(StreamKind::Audio, true), (StreamKind::Subtitle, false)] {
            report.streams.last_mut().unwrap().kind = kind;
            assert_eq!(plan(&command, &report, None).is_ok(), native, "{kind:?}");
        }
        report.streams.truncate(1);
        report.streams.iter_mut().for_each(|stream| {
            stream
                .tags
                .push(("timecode".to_owned(), "01:00:00:00".to_owned()));
            let rate = Value::Str("25/1".to_owned());
            stream.entries.push(("avg_frame_rate", rate));
        });
        assert!(matches!(plan(&command, &report, None),
            Ok(Job::Remux { origin: Some(value), timecodes, .. })
                if value == origin && timecodes.len() == 1));
        report
            .streams
            .iter_mut()
            .for_each(|stream| stream.tags.clear());
        report.format.retain(|(key, _)| *key != "format_name");
        report
            .format
            .push(("format_name", Value::Str("matroska,webm".to_owned())));
        assert!(matches!(
            plan(&command, &report, None),
            Err(Refusal::NotNative(_))
        ));
    }

    #[test]
    fn unsupported_capture_is_refused_before_input_or_output_io() {
        for line in [
            "-i missing-a.mp4 -i missing-b.mp4 -c copy out.mp4",
            "-i missing-a.mp4 -frames:v 1 out.png",
            "-f s16le -ar 8000 -ac 1 -i missing-a.pcm -f s16le out.pcm",
        ] {
            let args = line
                .split_whitespace()
                .map(String::from)
                .collect::<Vec<_>>();
            assert!(matches!(
                run_inner(
                    &args,
                    StrictSafe::new(false),
                    Some(Path::new("unused.f32")),
                    None
                ),
                Err(Stop::Refused(Refusal::NotNative(_)))
            ));
        }
    }

    #[test]
    fn pcm_mp4_rate_and_channel_exception_uses_effective_output_codecs() {
        use crate::ffprobe::model::Unit;
        let report = Report {
            guessed_rates: Vec::new(),
            unstarted: Vec::new(),
            decoded_start: None,
            streams: vec![Stream {
                kind: StreamKind::Audio,
                attached_pic: false,
                entries: vec![
                    ("codec_name", Value::Str("flac".to_owned())),
                    ("sample_rate", Value::Unit(48_000, Unit::Hertz)),
                    ("channels", Value::Int(1)),
                    ("channel_layout", Value::Str("mono".to_owned())),
                    ("bits_per_raw_sample", Value::Str("16".to_owned())),
                ],
                disposition: Vec::new(),
                tags: Vec::new(),
                side_data: Vec::new(),
            }],
            format: vec![(
                "format_name",
                Value::Str("mov,mp4,m4a,3gp,3g2,mj2".to_owned()),
            )],
            ..Report::default()
        };
        for (option, value) in [("-ar", "8000"), ("-ac", "2")] {
            for codecs in [
                "-c:a pcm_s16le -c:a aac",
                "-c:a pcm_s16le -c:a copy",
                "-c:a:1 pcm_s16le -c:a aac",
                "-c:a:1 pcm_s16le -c:a copy",
                "-c:1 pcm_s16le -c:a aac",
                "-c:v pcm_s16le -c:a aac",
            ] {
                let line = format!("-i in.mp4 {codecs} -vn {option} {value} out.mp4");
                let command = args::parse(
                    &line
                        .split_whitespace()
                        .map(str::to_owned)
                        .collect::<Vec<_>>(),
                )
                .unwrap();
                let Err(Refusal::NotNative(refusal)) = plan(&command, &report, None) else {
                    panic!("non-PCM options were accepted: {line}");
                };
                assert_eq!(
                    refusal.reason,
                    crate::fallback::Reason::Option(option.to_owned(), None)
                );
            }
            for map in ["0:a", "1:a"] {
                let line = format!(
                    "-i first.mp4 -i second.mp4 -map {map} -c:a pcm_s16le -c:a copy -vn {option} {value} out.mp4"
                );
                let command = args::parse(
                    &line
                        .split_whitespace()
                        .map(str::to_owned)
                        .collect::<Vec<_>>(),
                )
                .unwrap();
                let Err(Refusal::NotNative(refusal)) =
                    plan_inputs(&command, &[report.clone(), report.clone()])
                else {
                    panic!("multiple-input options were accepted: {line}");
                };
                assert_eq!(
                    refusal.reason,
                    crate::fallback::Reason::Option(option.to_owned(), None)
                );
            }
        }
        for codecs in ["-c:a aac -c:a pcm_s16le", "-c:a:1 aac -c:a pcm_s16le"] {
            let line = format!("-i in.mp4 {codecs} -vn -ar 48000 -ac 1 out.mp4");
            let command = args::parse(
                &line
                    .split_whitespace()
                    .map(str::to_owned)
                    .collect::<Vec<_>>(),
            )
            .unwrap();
            assert!(matches!(
                plan(&command, &report, None),
                Ok(Job::RawAudio(_))
            ));
        }
    }

    #[test]
    fn default_codecs_plan_the_same_jobs_as_explicit_codecs() {
        use crate::ffprobe::model::Unit;
        let stream = |kind, entries| Stream {
            kind,
            attached_pic: false,
            entries,
            disposition: Vec::new(),
            tags: Vec::new(),
            side_data: Vec::new(),
        };
        let report = Report {
            guessed_rates: Vec::new(),
            unstarted: Vec::new(),
            decoded_start: None,
            tags_incomplete: false,
            chapters_incomplete: false,
            chapters_converted: false,
            long_tags_differ: false,
            iso_names_supported: None,
            iso_track_names: Vec::new(),
            iso_tags_unread: false,
            iso_boxed_tags_unread: false,
            iso_track_tags_unread: Vec::new(),
            replaced_texts: Default::default(),
            summary: Default::default(),
            summary_aspects: Vec::new(),
            other_sizes: Vec::new(),
            iso_format_output: None,
            copy_timing: None,
            printed: None,
            printed_rates: Vec::new(),
            streams: vec![
                stream(StreamKind::Video, vec![]),
                stream(
                    StreamKind::Audio,
                    vec![
                        ("codec_name", Value::Str("flac".to_owned())),
                        ("sample_rate", Value::Unit(48_000, Unit::Hertz)),
                        ("channels", Value::Int(2)),
                    ],
                ),
            ],
            time_bases: vec![],
            format: vec![(
                "format_name",
                Value::Str("mov,mp4,m4a,3gp,3g2,mj2".to_owned()),
            )],
            format_tags: vec![],
            chapters: vec![],
            programs: vec![],
            setups: vec![],
            covers: vec![],
            unlisted_covers: vec![],
            iso_clean_aperture: false,
            unreached: None,
        };
        let job = |options: &str| {
            let line = format!("-i in.mp4 {options} out.mp4");
            let command = args::parse(
                &line
                    .split_whitespace()
                    .map(String::from)
                    .collect::<Vec<_>>(),
            )
            .unwrap();
            plan(&command, &report, None).unwrap()
        };
        for (implicit, explicit) in [
            ("", "-c:v libx264 -c:a aac"),
            ("-an", "-an -c:v libx264"),
            ("-c:a copy", "-c:v libx264 -c:a copy"),
            ("-c:v libx264", "-c:v libx264 -c:a aac"),
            ("-c:a aac", "-c:v libx264 -c:a aac"),
            ("-c copy -c:v libx264", "-c:v libx264 -c:a copy"),
            ("-c:v libx264 -c copy", "-c copy"),
        ] {
            assert_eq!(job(implicit), job(explicit), "{implicit}");
        }
    }

    #[test]
    fn implicit_aac_takes_verified_opus_without_changing_explicit_choices() {
        use crate::ffprobe::model::Unit;
        let mut report = Report {
            guessed_rates: Vec::new(),
            unstarted: Vec::new(),
            decoded_start: None,
            tags_incomplete: false,
            chapters_incomplete: false,
            chapters_converted: false,
            long_tags_differ: false,
            iso_names_supported: None,
            iso_track_names: Vec::new(),
            iso_tags_unread: false,
            iso_boxed_tags_unread: false,
            iso_track_tags_unread: Vec::new(),
            replaced_texts: Default::default(),
            summary: Default::default(),
            summary_aspects: Vec::new(),
            other_sizes: Vec::new(),
            iso_format_output: None,
            copy_timing: None,
            printed: None,
            printed_rates: Vec::new(),
            streams: vec![
                Stream {
                    kind: StreamKind::Video,
                    attached_pic: false,
                    entries: vec![],
                    disposition: vec![],
                    tags: vec![],
                    side_data: vec![],
                },
                Stream {
                    kind: StreamKind::Audio,
                    attached_pic: false,
                    entries: vec![
                        ("codec_name", Value::Str("opus".to_owned())),
                        ("sample_rate", Value::Unit(48_000, Unit::Hertz)),
                        ("channels", Value::Int(1)),
                    ],
                    disposition: vec![],
                    tags: vec![],
                    side_data: vec![],
                },
            ],
            time_bases: vec![],
            format: vec![("format_name", Value::Str("matroska,webm".to_owned()))],
            format_tags: vec![],
            chapters: vec![],
            programs: vec![],
            setups: vec![],
            covers: vec![],
            unlisted_covers: vec![],
            iso_clean_aperture: false,
            unreached: None,
        };
        let plan_options = |options: &str, report: &Report| {
            let line = format!("-i in.webm {options} out.mp4");
            let command = args::parse(
                &line
                    .split_whitespace()
                    .map(String::from)
                    .collect::<Vec<_>>(),
            )
            .unwrap();
            plan(&command, report, None)
        };
        for options in [
            "",
            "-c:v libx264",
            "-c:a:1 aac",
            "-c:0 libx264",
            "-c:a aac",
            "-c:a:0 aac",
            "-c:1 aac",
            "-c:a copy -c:a aac",
        ] {
            let Job::Transcode(options) = plan_options(options, &report).unwrap() else {
                panic!("{options}: AAC was not planned");
            };
            assert_eq!(options.audio_encoder, Some(args::AudioEncoder::Aac));
        }
        for options in ["-an", "-c:a copy", "-c:a aac -c:a copy"] {
            let Job::Transcode(options) = plan_options(options, &report).unwrap() else {
                panic!("{options}: video was not planned");
            };
            assert_eq!(options.audio_encoder, None);
        }
        for options in [
            "-vn",
            "-vn -c:a:1 aac",
            "-vn -c:a aac",
            "-vn -c:a:0 aac",
            "-vn -c:0 aac",
        ] {
            assert_eq!(
                plan_options(options, &report).unwrap(),
                Job::AudioEncode {
                    stream: 1,
                    encoder: args::AudioEncoder::Aac,
                    chapters: Vec::new(),
                },
                "{options}"
            );
        }
        for codec in ["flac", "mp3", "aac"] {
            report
                .streams
                .get_mut(1)
                .unwrap()
                .entries
                .get_mut(0)
                .unwrap()
                .1 = Value::Str(codec.to_owned());
            assert_eq!(
                plan_options("", &report).is_ok(),
                codec != "aac" || cfg!(feature = "aac"),
                "{codec}"
            );
        }
    }

    #[test]
    fn defaults_leave_unsupported_kinds_and_muxers_refused() {
        let streams: Vec<Stream> = [
            StreamKind::Video,
            StreamKind::Audio,
            StreamKind::Subtitle,
            StreamKind::Data,
        ]
        .into_iter()
        .map(|kind| Stream {
            kind,
            attached_pic: false,
            entries: vec![],
            disposition: vec![],
            tags: vec![],
            side_data: vec![],
        })
        .collect();
        let output: Vec<_> = streams.iter().enumerate().collect();
        for name in ["out.mp4", "out.m4a"] {
            let command = args::parse(&["-i", "in.mp4", name].map(String::from)).unwrap();
            assert_eq!(
                codecs(&command, &output),
                [
                    Some(Codec::Libx264),
                    Some(Codec::Audio(args::AudioEncoder::Aac)),
                    None,
                    None
                ]
            );
            assert!(select(&command, &streams).is_ok());
            let mapped =
                args::parse(&["-i", "in.mp4", "-map", "0", name].map(String::from)).unwrap();
            assert!(select(&mapped, &streams).is_err());
        }
        let command =
            args::parse(&["-i", "in.mp4", "-f", "segment", "out%d.mp4"].map(String::from)).unwrap();
        assert_eq!(codecs(&command, &output), [None, None, None, None]);
    }

    /// The range of `command` on an input whose start time is
    /// `origin_tenths` tenths of a second, in tenths.
    fn range(command: &str, origin_tenths: i128) -> (i128, Option<i128>) {
        let args: Vec<String> = command.split_whitespace().map(str::to_owned).collect();
        let command = args::parse(&args).unwrap();
        let origin = Rational::new(origin_tenths, 10).unwrap();
        let tenths = |r: Rational| {
            let scaled = r.num.checked_mul(10).unwrap();
            assert_eq!(scaled % i128::from(r.den), 0, "{r:?}");
            scaled / i128::from(r.den)
        };
        let (start, end) = clip_range(&command, origin).unwrap();
        (tenths(start), end.map(tenths))
    }

    #[test]
    fn aac_takes_decoded_mono_or_stereo_at_8_to_64_khz() {
        use crate::ffprobe::model::Unit;
        let stream = |codec: &str, channels: i64, rate: i64| Stream {
            kind: StreamKind::Audio,
            attached_pic: false,
            entries: vec![
                ("codec_name", Value::Str(codec.to_owned())),
                ("sample_rate", Value::Unit(rate, Unit::Hertz)),
                ("channels", Value::Int(channels)),
            ],
            disposition: Vec::new(),
            tags: Vec::new(),
            side_data: Vec::new(),
        };
        let refusal = |codec, channels, rate| match audio_source(
            args::AudioEncoder::Aac,
            &stream(codec, channels, rate),
            None,
            None,
        ) {
            Ok(()) => None,
            Err(Refusal::NotNative(n)) => Some(n.message),
            Err(other) => panic!("{other:?}"),
        };
        for (codec, channels, rate) in [
            ("flac", 2, 48_000),
            ("flac", 1, 8_000),
            ("mp3", 2, 44_100),
            ("flac", 2, 64_000),
            ("opus", 2, 48_000),
        ] {
            assert_eq!(refusal(codec, channels, rate), None, "{codec} {rate}");
        }
        assert_eq!(refusal("aac", 2, 48_000).is_none(), cfg!(feature = "aac"));
        for (codec, channels, rate, says) in [
            ("pcm_s16le", 2, 48_000, "codec this build does not decode"),
            ("flac", 6, 48_000, "other than mono or stereo with aac"),
            ("flac", 2, 96_000, "outside 8 to 64 kHz with aac"),
            ("flac", 2, 88_200, "outside 8 to 64 kHz with aac"),
            ("mp3", 1, 7_350, "outside 8 to 64 kHz with aac"),
        ] {
            let message = refusal(codec, channels, rate).unwrap_or_default();
            assert!(
                message.contains(says),
                "{codec} {channels} {rate}: {message}"
            );
        }
    }

    #[test]
    fn clip_times_count_from_the_input_start() {
        // Each checked against the pinned ffmpeg on an all-intra video at
        // one frame a second whose first frame is presented at 5 s: the
        // copied frames are those of the range.
        let at_5 = |command| range(command, 50);
        assert_eq!(
            at_5("-ss 6 -i in.mp4 -t 1 -c copy out.mp4"),
            (110, Some(120))
        );
        assert_eq!(
            at_5("-i in.mp4 -ss 6 -t 1 -c copy out.mp4"),
            (110, Some(120))
        );
        assert_eq!(
            at_5("-ss 2 -i in.mp4 -ss 3 -t 1 -c copy out.mp4"),
            (100, Some(110))
        );
        assert_eq!(
            at_5("-ss 6 -i in.mp4 -to 2 -c copy out.mp4"),
            (110, Some(130))
        );
        assert_eq!(at_5("-i in.mp4 -to 2 -c copy out.mp4"), (50, Some(70)));
        assert_eq!(
            at_5("-ss 1 -i in.mp4 -to 3 -c copy out.mp4"),
            (60, Some(90))
        );
        assert_eq!(at_5("-to 3 -i in.mp4 -c copy out.mp4"), (50, Some(80)));
        assert_eq!(at_5("-t 4 -i in.mp4 -to 2 -c copy out.mp4"), (50, Some(70)));
        assert_eq!(
            range("-ss 6 -i in.mp4 -t 1 -c copy out.mp4", 0),
            (60, Some(70))
        );
        // A negative start time: the clip starts at the timeline's 0.
        assert_eq!(range("-i in.mp4 -t 1 -c copy out.mp4", -1), (0, Some(9)));
    }
}
