//! `ffmpeg`'s arguments, read as its documentation describes them: options
//! apply to the next file named, `-i` names an input, and any other bare
//! argument an output. Only the vocabulary of
//! `docs/design/compat-cli.md` ("Step 1's vocabulary") that a writer of
//! CoreAV implements is accepted; every other option is refused by name
//! before the input is opened.

use super::Refusal;
use crate::clip::parse_time;
use crate::fallback::NotNative;
use crate::ffprobe::args::Kind2;
use crate::split::Pattern;
#[cfg(feature = "thumbnail")]
use crate::strict_safe::Reported;
use coreav_isobmff::{Error, FileSource, Rational, Source};
use std::io::Read;
use std::path::Path;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

/// The container family `-f` names before the input.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Demuxer {
    /// Explicit signed-16 little-endian audio with declared rate and channels.
    S16le(coreav_audio::raw::RawS16Format),
    /// `rawvideo` with packed 8-bit R, G, B frames.
    RawVideo(RawVideo),
    /// `image2` with the numbered PNG files that the input names.
    PngFiles(PngFiles),
    /// `mov,mp4,m4a,3gp,3g2,mj2` and its aliases.
    Isobmff,
    /// `matroska,webm` and its aliases.
    Matroska,
    /// `concat`: the input is a list of files to join.
    Concat {
        /// The demuxer's `safe` option (on unless `-safe 0`).
        safe: bool,
    },
}

/// The size and rate of raw `rgb24` frames.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct RawVideo {
    /// `-s` or `-video_size`: width in pixels.
    pub width: u32,
    /// Height in pixels.
    pub height: u32,
    /// `-r` or else `-framerate`, in lowest terms.
    pub rate: (u32, u32),
}

/// Which of the numbered files are read, and how fast they are shown.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PngFiles {
    /// `-start_number`: the lowest number the first file can have.
    pub start: u32,
    /// `-r` or else `-framerate`, in lowest terms.
    pub rate: (u32, u32),
}

/// What the output is written as: `-f`, or the output's extension.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Muxer {
    /// `avi` (`.avi`), a single bounded RIFF file.
    Avi,
    /// `mp4` (`.mp4`).
    Mp4,
    /// `ipod` (`.m4a`): an audio-only M4A file.
    Ipod,
    /// `mp3` (`.mp3`): one Layer III stream.
    Mp3,
    /// `ogg` (`.ogg`), with Opus audio.
    Ogg,
    /// `opus` (`.opus`): Ogg that takes only audio, Opus by default.
    Opus,
    /// Native FLAC (`.flac`).
    Flac,
    /// `segment`, writing MP4 segments.
    Segment,
    /// Matroska output, with H.264 and Vorbis defaults.
    Matroska,
    /// Audio-only automatic selection for .mka.
    MatroskaAudio,
    /// MPEG transport stream with bounded H.264 video copy.
    Mpegts,
    /// WebM with its restricted codec set.
    Webm,
    /// `flv` (`.flv`), with encoded H.264 video and AAC audio.
    Flv,
    /// `wav` (`.wav`), with signed 16-bit PCM by default.
    Wav,
    /// Headerless signed 16-bit little-endian PCM (`-f s16le`).
    S16le,
    /// Headerless IEEE 32-bit little-endian floating-point PCM.
    F32le,
    /// One encoded image per file.
    Image2,
    /// Encoded images one after another (`-f image2pipe`).
    Image2Pipe,
    /// Encoded video packets without a container.
    Rawvideo,
    /// YUV4MPEG2 frames and their stream header.
    Yuv4mpeg,
}

impl Muxer {
    /// Whether this muxer writes decoded video rather than a remux.
    pub fn frames(self) -> bool {
        matches!(
            self,
            Self::Image2 | Self::Image2Pipe | Self::Rawvideo | Self::Yuv4mpeg
        )
    }
    /// Whether this muxer writes Ogg.
    pub fn ogg(self) -> bool {
        matches!(self, Self::Ogg | Self::Opus)
    }
    /// Matroska output profile, when selected.
    pub fn matroska(self) -> Option<coreav_mkv::DocType> {
        match self {
            Self::Matroska | Self::MatroskaAudio => Some(coreav_mkv::DocType::Matroska),
            Self::Webm => Some(coreav_mkv::DocType::Webm),
            _ => None,
        }
    }
}

/// The native video encoders for image and raw output.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum VideoEncoder {
    /// PNG.
    Png,
    /// Windows bitmap.
    Bmp,
    /// Unconverted decoded samples.
    Rawvideo,
}

/// Frame selection and image-file naming, independent of the encoder.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct FrameOptions {
    /// `-frames:v` or `-vframes`.
    pub limit: Option<u64>,
    /// `-update 1`.
    pub update: bool,
    /// `-r` after the input, in frames per second.
    pub rate: Option<Rational>,
}

/// A stream specifier: of `-map` (input streams) or of a codec option
/// (output streams).
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Spec {
    /// Every stream.
    All,
    /// The stream with this index.
    Index(usize),
    /// Every stream of a type, or the `n`-th of them.
    Kind(Kind2, Option<usize>),
    /// `m:language[:VALUE]`: streams with a `language` tag (of this value).
    Language(Option<String>),
}

/// One `-map`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Map {
    /// Which input file, starting at zero.
    pub file: usize,
    /// `-map -0:a`: removes from what the earlier `-map` options selected.
    pub remove: bool,
    /// Which streams of the input.
    pub spec: Spec,
}

/// What a codec option asks for its streams.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Codec {
    /// IEEE 32-bit little-endian floating-point PCM.
    PcmF32,
    /// The native lossless FLAC encoder.
    Flac,
    /// Audio encoders supported by the AVI and PCM writers.
    AviAudio(AviAudio),
    /// `copy`.
    Copy,
    /// `libx264`: the video re-encoded (`docs/design/transcode.md`,
    /// "Through `coreav ffmpeg`").
    Libx264,
    /// Native lossless FFV1 video in Matroska.
    Ffv1,
    /// An encoder of one audio stream.
    Audio(AudioEncoder),
    /// A native image or raw video encoder.
    Video(VideoEncoder),
}

/// AVI and PCM audio output encoders.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AviAudio {
    /// The operator's external FFmpeg `libmp3lame` encoder.
    Mp3,
    /// Signed little-endian 16-bit PCM.
    PcmS16,
    /// Unsigned 8-bit PCM.
    PcmU8,
}

/// The audio encoders of `coreav ffmpeg` (`docs/design/transcode.md`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AudioEncoder {
    /// `libopus`: Opus (`docs/design/transcode.md`, "Opus audio").
    Libopus,
    /// `aac`, FFmpeg's built-in encoder: AAC-LC (`docs/design/transcode.md`,
    /// "AAC audio").
    Aac,
    /// `libmp3lame`, an operator-provided FFmpeg encoder process.
    Libmp3lame,
}

/// The encoder options of a command that encodes with `libx264`, as given;
/// [`crate::ffmpeg::encode`] reads their values. The last of a repeated
/// option wins, as in `ffmpeg`.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Encoding {
    /// `-crf`.
    pub crf: Option<String>,
    /// `-b:v`.
    pub bitrate: Option<String>,
    /// `-preset`.
    pub preset: Option<String>,
    /// `-g`.
    pub gop: Option<String>,
    /// `-profile:v`.
    pub profile: Option<String>,
    /// `-level` or `-level:v`.
    pub level: Option<String>,
    /// `-threads` after the input.
    pub threads: Option<String>,
    /// `-vf` or `-filter:v`.
    pub filter: Option<String>,
    /// `-s` after the input.
    pub size: Option<String>,
    /// `-pix_fmt`.
    pub pixel_format: Option<String>,
    /// `-b:a`, with `libopus` or `aac`.
    pub audio_bitrate: Option<String>,
    /// `-q:a` or `-qscale:a` for libmp3lame VBR.
    pub audio_quality: Option<String>,
    /// The options of `libopus` ([`OPUS_OPTIONS`]), in order.
    pub opus: Vec<(&'static str, String)>,
    /// A finite `-q:v` was requested, ignored only by effective libx264 encoding.
    pub video_quality: bool,
    /// `-fps_mode`, or `-vsync` for [`FrameMode::Passthrough`].
    pub mode: FrameMode,
    /// Not an option: whether the output has the source's constant rate, as
    /// FFmpeg gives HLS. FFmpeg as the encoder program then times the frames
    /// by it, and frames of a Matroska source are written again in its gaps.
    pub exact_rate: bool,
}

/// How the output's frames get their times.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum FrameMode {
    /// Without the option. Evenly spaced frames of an MP4 keep the source's
    /// clock, otherwise as `Auto`.
    #[default]
    Unset,
    /// At a constant rate with `-r` and in HLS, else as `Variable`.
    Auto,
    /// The source's times.
    Passthrough,
    /// A frame for every number at the rate: some dropped, some repeated.
    Constant,
    /// The numbers nearest the source's times, with gaps.
    Variable,
}

impl FrameMode {
    /// Whether the output gets FFmpeg's clock with this mode.
    pub fn numbers(self) -> bool {
        matches!(self, Self::Auto | Self::Constant | Self::Variable)
    }
}

impl Encoding {
    /// Whether the frames keep the source's times.
    pub fn passthrough(&self) -> bool {
        self.mode == FrameMode::Passthrough
    }

    /// Whether `-g`, `-profile:v` or `-level` is given.
    pub fn constrains(&self) -> bool {
        [&self.gop, &self.profile, &self.level]
            .into_iter()
            .any(Option::is_some)
    }
}

/// The options of the `hls` muxer.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Hls {
    /// `-hls_time`, in microseconds.
    pub time: u64,
    /// `-hls_list_size`: the most segments a playlist names, 0 for all.
    pub list_size: usize,
    /// `-start_number`: the number of the first segment.
    pub start_number: u64,
}

impl Default for Hls {
    fn default() -> Self {
        Self {
            time: 2_000_000,
            list_size: 5,
            start_number: 0,
        }
    }
}

/// What `-y` and `-n` say about an existing output.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Overwrite {
    /// Neither: `ffmpeg` asks on the terminal.
    #[default]
    Ask,
    /// `-y`.
    Yes,
    /// `-n`.
    No,
}

/// The open file that holds a copy of standard input. It may have no name,
/// so it cannot be opened again, and every handle to it shares one cursor:
/// its readers take turns.
#[derive(Clone, Debug)]
pub struct Stored(Arc<Mutex<FileSource>>);

impl Stored {
    /// Shares `file` with whoever reads the input.
    pub fn new(file: &std::fs::File) -> Result<Self, Error> {
        FileSource::from_file(file.try_clone()?).map(|source| Self(Arc::new(source.into())))
    }

    fn source(&self) -> MutexGuard<'_, FileSource> {
        self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

impl PartialEq for Stored {
    fn eq(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.0, &other.0)
    }
}

impl Eq for Stored {}

/// A command's input, for reading at any position.
#[derive(Debug)]
pub enum Input {
    /// A file opened by its path.
    File(FileSource),
    /// The copy of standard input.
    Stored(Stored),
}

impl Source for Input {
    fn len(&mut self) -> Result<u64, Error> {
        match self {
            Self::File(source) => source.len(),
            Self::Stored(stored) => stored.source().len(),
        }
    }

    fn read_exact_at(&mut self, offset: u64, buf: &mut [u8]) -> Result<(), Error> {
        match self {
            Self::File(source) => source.read_exact_at(offset, buf),
            Self::Stored(stored) => stored.source().read_exact_at(offset, buf),
        }
    }

    fn read_append(&mut self, offset: u64, len: usize, buf: &mut Vec<u8>) -> Result<(), Error> {
        match self {
            Self::File(source) => source.read_append(offset, len, buf),
            Self::Stored(stored) => stored.source().read_append(offset, len, buf),
        }
    }
}

impl Command {
    /// Opens the input for reading at any position.
    pub fn open_input(&self) -> Result<Input, Error> {
        match &self.stored {
            Some(stored) => Ok(Input::Stored(stored.clone())),
            None => FileSource::open(&self.input).map(Input::File),
        }
    }

    /// The input's path, unless it is standard input.
    pub fn input_file(&self) -> Option<&Path> {
        (!stdin(&self.input)).then(|| Path::new(&self.input))
    }
}

/// What a run of a [`Command`] does about its output.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Stage {
    /// Writes it and puts it in place.
    #[default]
    Alone,
    /// Stops with `several::planned` once it may be written.
    Planning,
    /// Writes it beside its place, with this number in its name.
    Held(usize),
}

/// How many texts an output has with the character U+FFFD. This is no part of
/// what a command asks for, so any two are equal.
#[derive(Clone, Debug, Default)]
pub struct ReplacedTexts(Arc<AtomicUsize>);

impl PartialEq for ReplacedTexts {
    fn eq(&self, _: &Self) -> bool {
        true
    }
}

impl Eq for ReplacedTexts {}

impl ReplacedTexts {
    /// Keeps the count of the latest attempt.
    pub fn set(&self, count: usize) {
        self.0.store(count, Ordering::Relaxed);
    }

    /// The count of the latest attempt, or 0.
    pub fn get(&self) -> usize {
        self.0.load(Ordering::Relaxed)
    }
}

/// The warnings of what an output lacks. This is no part of what a command asks
/// for, so any two are equal.
#[derive(Clone, Debug, Default)]
pub struct Lacks(Arc<Mutex<Vec<&'static str>>>);

impl PartialEq for Lacks {
    fn eq(&self, _: &Self) -> bool {
        true
    }
}

impl Eq for Lacks {}

impl Lacks {
    /// Keeps a warning to print after the command.
    pub fn add(&self, warning: &'static str) {
        self.lock().push(warning);
    }

    /// The warnings of every attempt.
    pub fn get(&self) -> Vec<&'static str> {
        self.lock().clone()
    }

    fn lock(&self) -> MutexGuard<'_, Vec<&'static str>> {
        self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

/// A command line `coreav ffmpeg` runs.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Command {
    /// The input file.
    pub input: String,
    /// What [`stdin`] input was stored as, to be read in its place.
    pub stored: Option<Stored>,
    /// Whether `-loglevel` shows warnings.
    pub warnings: bool,
    /// Whether `-loglevel` shows errors.
    pub errors: bool,
    /// What the decoder reported while this ran.
    #[cfg(feature = "thumbnail")]
    pub reported: Reported,
    /// What the writer replaced while this ran.
    pub replaced_texts: ReplacedTexts,
    /// What the output lacks of its source, for its size.
    pub lacks: Lacks,
    /// The remaining input files, in command-line order.
    pub more_inputs: Vec<String>,
    /// `-f` before `-i`.
    pub demuxer: Option<Demuxer>,
    /// `-ss` before `-i`: input seeking.
    pub input_seek: Option<Rational>,
    /// `-t` before `-i`.
    pub input_duration: Option<Rational>,
    /// `-to` before `-i`.
    pub input_until: Option<Rational>,
    /// Decoder workers, with zero selecting automatic parallelism.
    pub input_threads: Option<usize>,
    /// The output file, or the segment name pattern.
    pub output: String,
    /// How the output is written.
    pub muxer: Muxer,
    /// The output is an HLS playlist, whose segments come from what
    /// [`Self::muxer`] (then MP4) would write.
    pub hls: Option<Hls>,
    /// Not an option: whether the output is a file that HLS segments are cut
    /// from, which keep none of a Matroska source's tags.
    pub without_tags: bool,
    /// `-ss` after `-i`: output seeking.
    pub seek: Option<Rational>,
    /// `-t` after `-i`.
    pub duration: Option<Rational>,
    /// `-to` after `-i`.
    pub until: Option<Rational>,
    /// The `-map` options, in order.
    pub maps: Vec<Map>,
    /// The codec options, in order: for each stream the last one that
    /// names it decides.
    pub codecs: Vec<(Spec, Codec)>,
    /// Video and audio encoder options, checked by the selected writer.
    pub encoding: Encoding,
    /// `-ar` after the input: with libopus a rate it takes, otherwise only
    /// the source's.
    pub sample_rate: Option<u32>,
    /// `-ac` after the input: with libopus also 1 or 2, otherwise only the
    /// source's.
    pub channels: Option<u16>,
    /// Image and raw-video output options.
    pub frames: FrameOptions,
    /// `-noautorotate` before the input.
    pub noautorotate: bool,
    /// `-bsf:a aac_adtstoasc` on the output of a join.
    pub aac_filter: bool,
    /// `-bsf:v h264_mp4toannexb` on an MPEG-TS output.
    pub annexb_filter: bool,
    /// `-vn`.
    pub no_video: bool,
    /// Not an option: whether another output of the command line names a
    /// [`FrameMode`] that [numbers](FrameMode::numbers) its frames.
    pub beside_mode: bool,
    /// `-an`.
    pub no_audio: bool,
    /// `-sn`.
    pub no_subtitle: bool,
    /// `-dn`.
    pub no_data: bool,
    /// `-map_metadata`.
    pub map_metadata: MapMetadata,
    /// `-segment_time`, for the segment muxer (2 seconds by default).
    pub segment_time: Rational,
    /// `-strict -2` or `-strict experimental` after the input.
    pub experimental: bool,
    /// `-re`: the input is read at its own pace.
    pub realtime: bool,
    /// `-f null`: the streams are decoded, and nothing is written.
    pub null: bool,
    /// `-y`, `-n`.
    pub overwrite: Overwrite,
    /// What a run does about the output.
    pub stage: Stage,
    /// `coreav --native-opus-encoder`, which no argument sets.
    #[cfg(feature = "native-opus-encoder")]
    pub native_opus: bool,
}

impl Command {
    pub(super) fn decoder_threads(&self) -> Result<usize, Refusal> {
        let threads = self.input_threads.unwrap_or(1);
        if threads > coreav_audio::MAX_THREADS {
            return Err(Refusal::not_native(
                "more than sixteen audio decoder workers",
            ));
        }
        Ok(threads)
    }
}

/// What `-map_metadata` asks of the output's metadata.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MapMetadata {
    /// No `-map_metadata`: `ffmpeg`'s default copy.
    Default,
    /// `-map_metadata -1`: no metadata of the input.
    Strip,
    /// `-map_metadata 0:s:N`: the file's metadata from the input's stream
    /// N, and no stream's own metadata.
    Stream(usize),
}

/// An option's value, or the flag itself.
#[derive(Clone, Copy)]
enum Arity {
    Flag,
    Value,
}

/// Options that may come anywhere and apply to the whole command.
const GLOBAL: &[(&str, Arity)] = &[
    ("-y", Arity::Flag),
    ("-n", Arity::Flag),
    ("-hide_banner", Arity::Flag),
    ("-nostdin", Arity::Flag),
    ("-v", Arity::Value),
    ("-loglevel", Arity::Value),
    ("-ignore_unknown", Arity::Flag),
];

/// The encoder options native only with `-c:a libopus`.
pub(super) const OPUS_OPTIONS: &[&str] = &[
    "-vbr",
    "-application",
    "-frame_duration",
    "-compression_level",
    "-cutoff",
    "-fec",
    "-packet_loss",
];

/// Options that apply to the next file named, codec options aside.
const PER_FILE: &[(&str, Arity)] = &[
    ("-vbr", Arity::Value),
    ("-application", Arity::Value),
    ("-frame_duration", Arity::Value),
    ("-compression_level", Arity::Value),
    ("-cutoff", Arity::Value),
    ("-fec", Arity::Value),
    ("-packet_loss", Arity::Value),
    ("-strict", Arity::Value),
    ("-bsf:v", Arity::Value),
    ("-bsf:a", Arity::Value),
    ("-ar", Arity::Value),
    ("-ac", Arity::Value),
    ("-frames:v", Arity::Value),
    ("-vframes", Arity::Value),
    ("-update", Arity::Value),
    ("-r", Arity::Value),
    ("-ss", Arity::Value),
    ("-t", Arity::Value),
    ("-to", Arity::Value),
    ("-f", Arity::Value),
    ("-map", Arity::Value),
    ("-map_metadata", Arity::Value),
    ("-movflags", Arity::Value),
    ("-fflags", Arity::Value),
    ("-safe", Arity::Value),
    ("-segment_time", Arity::Value),
    ("-segment_format", Arity::Value),
    ("-threads", Arity::Value),
    ("-max_muxing_queue_size", Arity::Value),
    ("-an", Arity::Flag),
    ("-vn", Arity::Flag),
    ("-sn", Arity::Flag),
    ("-dn", Arity::Flag),
    ("-noautorotate", Arity::Flag),
    ("-re", Arity::Flag),
    ("-crf", Arity::Value),
    ("-b:v", Arity::Value),
    ("-b:a", Arity::Value),
    ("-q:a", Arity::Value),
    ("-qscale:a", Arity::Value),
    ("-q:v", Arity::Value),
    ("-q", Arity::Value),
    ("-preset", Arity::Value),
    ("-g", Arity::Value),
    ("-profile:v", Arity::Value),
    ("-level", Arity::Value),
    ("-level:v", Arity::Value),
    ("-hls_time", Arity::Value),
    ("-hls_list_size", Arity::Value),
    ("-start_number", Arity::Value),
    ("-vf", Arity::Value),
    ("-filter:v", Arity::Value),
    ("-s", Arity::Value),
    ("-pix_fmt", Arity::Value),
    ("-pixel_format", Arity::Value),
    ("-video_size", Arity::Value),
    ("-framerate", Arity::Value),
    ("-fps_mode", Arity::Value),
    ("-vsync", Arity::Value),
];

/// Options of `ffmpeg` that are refused, with the reason.
const REFUSED: &[(&str, &str)] = &[
    ("-vf", "filtering needs a decoder and an encoder"),
    ("-af", "filtering needs a decoder and an encoder"),
    ("-filter", "filtering needs a decoder and an encoder"),
    (
        "-filter_complex",
        "filtering needs a decoder and an encoder",
    ),
    ("-bsf", "bitstream filters are not applied"),
    ("-r", "changing the frame rate needs an encoder"),
    ("-s", "scaling needs an encoder"),
    ("-b", "setting a bit rate needs an encoder"),
    ("-crf", "encoding is not native"),
    ("-preset", "encoding is not native"),
    ("-metadata", "writing metadata is not native"),
    ("-map_chapters", "chapter selection is not native yet"),
    ("-sseof", "seeking from the end is not native yet"),
    (
        "-copyts",
        "keeping the input's timestamps is not native yet",
    ),
    (
        "-start_at_zero",
        "keeping the input's timestamps is not native yet",
    ),
    ("-avoid_negative_ts", "timestamp shifting is not native yet"),
    (
        "-reset_timestamps",
        "segment timestamp options are not native yet",
    ),
    ("-segment_list", "segment lists are not native yet"),
    ("-shortest", "-shortest is not native yet"),
];

fn not_native(option: &str, value: Option<&str>, why: &str) -> Refusal {
    let named = value.map_or_else(|| option.to_owned(), |v| format!("{option} {v}"));
    Refusal::NotNative(NotNative::option(
        option,
        value,
        format!("'{named}' is not supported: {why}"),
    ))
}

/// Whether a file name is surely a path to `ffmpeg`: no colon in its first
/// component (before the first `/`, and on Windows the first `\`), where
/// `ffmpeg` may read a protocol and its options (`file:in.mp4`,
/// `subfile,,start,0,,:in.mp4`, `:in.mp4`). A name that starts with `/` or
/// `./` is a path, and on Windows so is a drive letter before a separator
/// (`C:\in.mp4`, `C:/in.mp4`); elsewhere `ffmpeg` reads `C` as a protocol.
/// The concat demuxer reads the paths of a list the same way.
pub(crate) fn local(name: &str, windows: bool) -> bool {
    let drive = windows
        && matches!(name.as_bytes(), [letter, b':', b'\\' | b'/', ..] if letter.is_ascii_alphabetic());
    let separator = |c: char| c == '/' || (windows && c == '\\');
    let first = name.split(separator).next().unwrap_or(name);
    name.starts_with('/') || name.starts_with("./") || drive || !first.contains(':')
}

fn file_path(name: &str) -> String {
    match name.strip_prefix("file:") {
        Some(path)
            if cfg!(windows)
                && matches!(path.as_bytes(), [letter, b':', ..] if letter.is_ascii_alphabetic()) =>
        {
            path.to_owned()
        }
        Some(path) if path == "-" || !local(path, cfg!(windows)) => format!("./{path}"),
        Some(path) => path.to_owned(),
        None => name.to_owned(),
    }
}

/// A supported standard-input descriptor.
pub fn stdin(name: &str) -> bool {
    matches!(name, "-" | "pipe:" | "pipe:0")
}

/// A supported standard-output descriptor.
pub fn stdout(name: &str) -> bool {
    matches!(name, "-" | "pipe:" | "pipe:1")
}

fn usage(text: impl Into<String>) -> Refusal {
    Refusal::Usage(text.into())
}

/// A codec option's name: `-c`, `-codec`, `-vcodec`, `-acodec`, `-scodec`,
/// the first two with a stream specifier (`-c:v`, `-codec:a:0`).
fn codec_option(name: &str) -> Option<Result<Spec, Refusal>> {
    match name {
        "-c" | "-codec" => return Some(Ok(Spec::All)),
        "-vcodec" => return Some(Ok(Spec::Kind(Kind2::Video, None))),
        "-acodec" => return Some(Ok(Spec::Kind(Kind2::Audio, None))),
        "-scodec" => return Some(Ok(Spec::Kind(Kind2::Subtitle, None))),
        _ => {}
    }
    let spec = name
        .strip_prefix("-c:")
        .or_else(|| name.strip_prefix("-codec:"))?;
    Some(parse_spec(spec).ok_or_else(|| {
        Refusal::not_native("a codec option whose stream specifier is not a type or an index")
    }))
}

/// `N`, `TYPE` or `TYPE:N`.
fn parse_spec(text: &str) -> Option<Spec> {
    if let Some(n) = stream_index(text) {
        return Some(Spec::Index(n));
    }
    let (kind, index) = text
        .split_once(':')
        .map_or((text, None), |(k, n)| (k, Some(n)));
    let kind = match kind {
        "v" => Kind2::Video,
        "V" => Kind2::VideoNotPicture,
        "a" => Kind2::Audio,
        "s" => Kind2::Subtitle,
        "d" => Kind2::Data,
        "t" => Kind2::Attachment,
        _ => return None,
    };
    let index = match index {
        None => None,
        Some(n) => Some(stream_index(n)?),
    };
    Some(Spec::Kind(kind, index))
}

/// The number of a stream, in digits alone. `ffmpeg` takes no sign, and reads
/// digits after a zero as an octal number.
fn stream_index(text: &str) -> Option<usize> {
    let octal = text.len() > 1 && text.starts_with('0');
    let digits = text.bytes().all(|b| b.is_ascii_digit());
    let index = usize::from_str_radix(text, if octal { 8 } else { 10 });
    index.ok().filter(|_| digits)
}

/// `[-]0[:SPEC]`, with `m:language[:VALUE]` among the specifiers.
fn parse_map(text: &str) -> Result<Map, Refusal> {
    if text.starts_with('[') && text.ends_with(']') {
        return Err(not_native("-map", Some(text), "a filtergraph output label"));
    }
    let (remove, rest) = text
        .strip_prefix('-')
        .map_or((false, text), |rest| (true, rest));
    if rest.ends_with('?') {
        return Err(Refusal::not_native("an optional -map (ending in ?)"));
    }
    if rest == "a" {
        return Ok(Map {
            remove,
            file: 0,
            spec: Spec::Kind(Kind2::Audio, None),
        });
    }
    let (file, spec) = rest
        .split_once(':')
        .map_or((rest, None), |(f, s)| (f, Some(s)));
    let unsigned = file.strip_prefix('+').unwrap_or(file);
    if unsigned.len() > 1 && unsigned.starts_with('0') {
        return Err(not_native(
            "-map",
            Some(text),
            "an input index with a base prefix",
        ));
    }
    let file = file.parse::<usize>().map_err(|_| {
        not_native(
            "-map",
            Some(text),
            "an input index outside the native unsigned integer syntax",
        )
    })?;
    let spec = match spec {
        None => Spec::All,
        Some(metadata) if metadata.starts_with("m:") => {
            let mut parts = metadata.splitn(3, ':').skip(1);
            match (parts.next(), parts.next()) {
                (Some("language"), value) => Spec::Language(value.map(str::to_owned)),
                _ => {
                    return Err(Refusal::not_native(
                        "a -map metadata specifier other than language",
                    ));
                }
            }
        }
        Some(spec) => parse_spec(spec).ok_or_else(|| {
            Refusal::not_native("a -map stream specifier other than a type, an index or language")
        })?,
    };
    Ok(Map { file, remove, spec })
}

/// A time in `ffmpeg`'s duration syntax, exactly: `[HH:]MM:SS[.m...]`
/// with `MM` and `SS` below 60, or
/// `S+[.m...]` with an optional unit `s`, `ms` or `us`. `Err(true)` is
/// outside the native exact representation; `Err(false)` is malformed.
pub fn parse_duration(text: &str) -> Result<Rational, bool> {
    if text.starts_with(['-', '+']) || text.starts_with(|c: char| c.is_ascii_whitespace()) {
        return Err(true);
    }
    let (number, scale) = if let Some(n) = text.strip_suffix("ms") {
        (n, 1_000)
    } else if let Some(n) = text.strip_suffix("us") {
        (n, 1_000_000)
    } else {
        (text.strip_suffix('s').unwrap_or(text), 1)
    };
    if text.contains(':') && number != text {
        return Err(true);
    }
    let digits = |s: &str, most: usize| {
        !s.is_empty() && s.len() <= most && s.bytes().all(|b| b.is_ascii_digit())
    };
    if text.contains(':') {
        let (clock, fraction) = text
            .split_once('.')
            .map_or((text, None), |(c, f)| (c, Some(f)));
        let parts: Vec<&str> = clock.split(':').collect();
        let (hours, minutes, seconds) = match parts.as_slice() {
            [m, s] => ("0", *m, *s),
            [h, m, s] => (*h, *m, *s),
            _ => return Err(false),
        };
        let sexagesimal = |s: &str| digits(s, 2) && s.parse::<u8>().is_ok_and(|v| v < 60);
        if !digits(hours, usize::MAX) || !sexagesimal(minutes) || !sexagesimal(seconds) {
            return Err(false);
        }
        if hours.len() > 9 {
            return Err(true);
        }
        if fraction.is_some_and(|f| !f.bytes().all(|b| b.is_ascii_digit())) {
            return Err(false);
        }
        let seconds = match fraction {
            None => parse_time(seconds),
            Some(f) => parse_time(&format!("{seconds}.{f}")),
        }
        .ok_or(true)?;
        let whole = |s: &str| s.parse::<i128>().ok();
        let base = whole(hours)
            .zip(whole(minutes))
            .and_then(|(h, m)| h.checked_mul(3600)?.checked_add(m.checked_mul(60)?))
            .ok_or(true)?;
        return Rational::from_int(base).checked_add(seconds).ok_or(true);
    }
    let (whole, fraction) = number.split_once('.').unwrap_or((number, ""));
    if !digits(whole, usize::MAX) || !fraction.bytes().all(|b| b.is_ascii_digit()) {
        return Err(false);
    }
    let value = parse_time(number).ok_or(true)?;
    Rational::new(value.num, value.den.checked_mul(scale).ok_or(true)?).ok_or(true)
}

fn time(option: &str, value: &str) -> Result<Rational, Refusal> {
    parse_duration(value).map_err(|unsupported| {
        if value.starts_with('-') {
            Refusal::not_native("a negative time")
        } else if unsupported {
            not_native(
                option,
                Some(value),
                "a duration outside the native exact time syntax",
            )
        } else {
            usage(format!(
                "Invalid duration specification for {}: {value}",
                option.trim_start_matches('-')
            ))
        }
    })
}

/// A time as `ffmpeg` reads it: to whole microseconds, dropping the rest.
pub(super) fn whole_micros(seconds: Rational) -> Rational {
    seconds
        .num
        .checked_mul(1_000_000)
        .and_then(|us| Rational::new(us / i128::from(seconds.den), 1_000_000))
        .unwrap_or(seconds)
}

fn audio_rate(text: &str) -> Option<u32> {
    let (number, scale) = match text.as_bytes().last() {
        Some(b'k' | b'K') => (text.get(..text.len() - 1)?, 1_000u128),
        Some(b'M') => (text.get(..text.len() - 1)?, 1_000_000),
        Some(b'G') => (text.get(..text.len() - 1)?, 1_000_000_000),
        _ => (text, 1),
    };
    let (whole, fraction) = number.split_once('.').unwrap_or((number, ""));
    if (whole.is_empty() && fraction.is_empty())
        || !whole
            .bytes()
            .chain(fraction.bytes())
            .all(|b| b.is_ascii_digit())
    {
        return None;
    }
    let denominator = 10u128.checked_pow(u32::try_from(fraction.len()).ok()?)?;
    let whole = if whole.is_empty() {
        0
    } else {
        whole.parse::<u128>().ok()?
    };
    let fraction = if fraction.is_empty() {
        0
    } else {
        fraction.parse::<u128>().ok()?
    };
    let value = whole
        .checked_mul(denominator)?
        .checked_add(fraction)?
        .checked_mul(scale)?;
    if value % denominator != 0 {
        return None;
    }
    u32::try_from(value / denominator)
        .ok()
        .filter(|rate| *rate > 0)
}

fn rate(option: &str, text: &str) -> Result<u32, Refusal> {
    audio_rate(text).ok_or_else(|| {
        not_native(
            option,
            Some(text),
            "the sample rate must be a positive whole number of Hz",
        )
    })
}

/// The options given for one file, in order.
type Group<'a> = Vec<(&'a str, Option<&'a str>)>;

/// Parses `ffmpeg`'s arguments, without the program name.
struct Grouped<'a> {
    inputs: Vec<(&'a str, Group<'a>)>,
    outputs: Vec<(&'a str, Group<'a>)>,
    yes: bool,
    no: bool,
    null: bool,
    level: &'a str,
}

fn grouped(args: &[String]) -> Result<Grouped<'_>, Refusal> {
    grouped_with(args, &[])
}

/// Options only the native H.264 encoder reads, removed before the command is parsed.
#[cfg(feature = "native-h264-encoder")]
const NATIVE_H264: [&str; 1] = ["-qp"];

fn grouped_with<'a>(args: &'a [String], native: &[&str]) -> Result<Grouped<'a>, Refusal> {
    let mut inputs: Vec<(&str, Group)> = Vec::new();
    let mut outputs: Vec<(&str, Group)> = Vec::new();
    let (mut yes, mut no) = (false, false);
    let mut level = "info";
    let mut group: Group = Vec::new();
    let mut i = 0;
    while let Some(arg) = args.get(i) {
        let arg = arg.as_str();
        i += 1;
        if matches!(arg, "-h" | "-help" | "--help" | "-?") {
            return match args.get(i) {
                None => Err(Refusal::Help),
                Some(topic) => Err(not_native(
                    arg,
                    Some(topic),
                    "help on a topic describes FFmpeg's own components; coreav ffmpeg prints only its own usage (https://coreav.dev/docs/commands/ffmpeg)",
                )),
            };
        }
        if !arg.starts_with('-') || arg == "-" {
            outputs.push((arg, std::mem::take(&mut group)));
            continue;
        }
        let arity = GLOBAL
            .iter()
            .chain(PER_FILE.iter())
            .find(|(name, _)| *name == arg)
            .map(|(_, arity)| *arity)
            .or_else(|| {
                (arg == "-i" || codec_option(arg).is_some() || native.contains(&arg))
                    .then_some(Arity::Value)
            });
        let Some(arity) = arity else {
            let base = arg.split(':').next().unwrap_or(arg);
            let why = REFUSED.iter().find(|(name, _)| *name == base).map_or(
                "it is not in coreav ffmpeg's stream-copy vocabulary",
                |(_, why)| *why,
            );
            return Err(not_native(arg, None, why));
        };
        let value = match arity {
            Arity::Flag => None,
            Arity::Value => {
                let Some(value) = args.get(i) else {
                    return Err(usage(format!(
                        "Missing argument for option '{}'.",
                        arg.trim_start_matches('-')
                    )));
                };
                i += 1;
                Some(value.as_str())
            }
        };
        match (arg, value) {
            ("-i", Some(input)) => {
                #[cfg(not(feature = "net"))]
                if input.starts_with("http://") || input.starts_with("https://") {
                    return Err(usage(
                        "this build has no network; URL inputs are not supported",
                    ));
                }
                inputs.push((input, std::mem::take(&mut group)));
            }
            ("-y", _) => yes = true,
            ("-n", _) => no = true,
            ("-v" | "-loglevel", Some(value)) => {
                let given = crate::ffprobe::args::loglevel(value)
                    .map_err(|_| usage(format!("Invalid loglevel \"{value}\".")))?;
                if given.is_some() {
                    level = value;
                }
            }
            ("-hide_banner" | "-nostdin" | "-ignore_unknown", _) => {}
            _ => group.push((arg, value)),
        }
    }
    for (_, options) in &inputs {
        window_ends_after_it_starts(options)?;
    }
    for (output, options) in &outputs {
        window_ends_after_it_starts(options)?;
        // Without `-y`, `ffmpeg` ends here with success and reads no later output.
        if !yes && std::path::Path::new(&file_path(output)).exists() {
            break;
        }
    }
    if !group.is_empty() {
        return Err(Refusal::not_native("an option after the last output file"));
    }
    Ok(Grouped {
        inputs,
        outputs,
        yes,
        no,
        null: false,
        level,
    })
}

/// Fails as `ffmpeg` does before it opens the file of these options, when their
/// `-to`, without a `-t`, is no later than their `-ss`. Times that
/// [`parse_duration`] does not read are left to what reads the options next.
fn window_ends_after_it_starts(options: &Group) -> Result<(), Refusal> {
    let last = |name: &str| {
        let mut values = options.iter().rev().filter(|(option, _)| *option == name);
        values.next().and_then(|(_, value)| *value)
    };
    let micros = |text: &str| parse_duration(text).ok().map(whole_micros);
    let start = last("-ss").map_or(Some(Rational::from_int(0)), micros);
    let until = last("-to").and_then(micros);
    let empty = start
        .zip(until)
        .is_some_and(|(start, until)| start.checked_lt(until) == Some(false));
    if empty && last("-t").is_none() {
        return Err(usage("-to value smaller than -ss; aborting."));
    }
    Ok(())
}

/// The validated input probes of a command without output files.
pub fn summary(args: &[String]) -> Result<Option<Vec<crate::ffprobe::args::Options>>, Refusal> {
    if null(args).is_some() {
        return Ok(None);
    }
    let grouped = grouped(args)?;
    if !grouped.outputs.is_empty() || grouped.inputs.is_empty() {
        return Ok(None);
    }
    if grouped.yes && grouped.no {
        return Err(usage("Error, both -y and -n supplied. Exiting."));
    }
    if grouped.inputs.len() > coreav_isobmff_write::MAX_REMUX_INPUTS {
        return Err(Refusal::not_native("more than sixteen input files"));
    }
    let mut out = Vec::with_capacity(grouped.inputs.len());
    for (input, options) in grouped.inputs {
        let mut probe_args = vec!["-v".to_owned(), grouped.level.to_owned()];
        for (option, value) in options {
            if option != "-f" {
                return Err(Refusal::not_native(
                    "an input option in a summary-only command",
                ));
            }
            probe_args.push(option.to_owned());
            if let Some(value) = value {
                probe_args.push(value.to_owned());
            }
        }
        probe_args.push("-i".to_owned());
        probe_args.push(input.to_owned());
        out.push(
            crate::ffprobe::args::parse(&probe_args).map_err(|refusal| match refusal {
                crate::ffprobe::args::Refusal::Unsupported(reason) => Refusal::NotNative(reason),
                crate::ffprobe::args::Refusal::Usage(text) => Refusal::Usage(text),
                crate::ffprobe::args::Refusal::Help => Refusal::Help,
            })?,
        );
    }
    Ok(Some(out))
}

/// The most threads that `-f null` takes. FFmpeg fails for very many, and how
/// many those are depends on the machine.
const NULL_THREADS: usize = 64;

/// Parses an invocation that only decodes one input to `-f null`, if it has no
/// option or value but these. Any other is one that [`grouped`] takes or
/// refuses as it does without `-f null` and `-xerror`.
fn null(args: &[String]) -> Option<Command> {
    let (mut yes, mut no, mut null) = (false, false, false);
    let mut level = "info";
    let mut input = None;
    let (mut before, mut after) = (Group::new(), Group::new());
    let mut rest = args.iter().map(String::as_str);
    while let Some(arg) = rest.next() {
        let group = if input.is_none() {
            &mut before
        } else {
            &mut after
        };
        match arg {
            "-hide_banner" | "-nostdin" | "-xerror" => {}
            "-y" => yes = true,
            "-n" => no = true,
            "-v" | "-loglevel" => {
                let value = rest.next()?;
                if crate::ffprobe::args::loglevel(value).ok()?.is_some() {
                    level = value;
                }
            }
            "-threads" => {
                let count = rest.next()?;
                if threads(count).ok()? > NULL_THREADS || group.iter().any(|(name, _)| *name == arg)
                {
                    return None;
                }
                group.push((arg, Some(count)));
            }
            "-i" if input.is_none() => {
                let path = rest.next()?;
                // FFmpeg may take a name with `%` for a numbered series.
                let named = path.starts_with("file:") || local(path, cfg!(windows));
                if stdin(path) || !named || path.contains('%') {
                    return None;
                }
                input = Some(path);
            }
            "-map" if input.is_some() => group.push((arg, Some(rest.next()?))),
            "-f" if input.is_some() && !null => null = rest.next()? == "null",
            output if output == "-" || !output.starts_with('-') => {
                if rest.next().is_some() || !null {
                    return None;
                }
                return parse_grouped(Grouped {
                    inputs: vec![(input?, before)],
                    outputs: vec![(output, after)],
                    yes,
                    no,
                    null,
                    level,
                })
                .ok();
            }
            _ => return None,
        }
    }
    None
}

/// Parses an invocation that writes an output file.
pub fn parse(args: &[String]) -> Result<Command, Refusal> {
    if let Some(command) = null(args) {
        return Ok(command);
    }
    parse_grouped(grouped(args)?)
}

/// Parses an invocation into a command for each of its outputs, which share
/// its inputs.
pub fn parse_outputs(args: &[String]) -> Result<Vec<Command>, Refusal> {
    if let Some(command) = null(args) {
        return Ok(vec![command]);
    }
    let grouped = grouped(args)?;
    if grouped.outputs.len() < 2 {
        return Ok(vec![parse_grouped(grouped)?]);
    }
    let Grouped {
        inputs,
        outputs,
        yes,
        no,
        null,
        level,
    } = grouped;
    let mut commands = outputs
        .into_iter()
        .map(|output| {
            parse_grouped(Grouped {
                inputs: inputs.clone(),
                outputs: vec![output],
                yes,
                no,
                null,
                level,
            })
            .map_err(|refusal| match refusal {
                Refusal::Usage(message) => super::several::stopped(&message),
                refusal => refusal,
            })
        })
        .collect::<Result<Vec<_>, _>>()?;
    if commands.iter().any(|c| c.encoding.mode.numbers()) {
        if commands.iter().any(|c| c.encoding.passthrough()) {
            return Err(Refusal::not_native(
                "-fps_mode passthrough or -vsync beside another -fps_mode",
            ));
        }
        for command in &mut commands {
            command.beside_mode = true;
        }
    }
    Ok(commands)
}

/// The output's values of the options in [`NATIVE_H264`], the last of each.
#[cfg(feature = "native-h264-encoder")]
#[derive(Debug, Default)]
pub(super) struct NativeH264Options {
    pub qp: Option<String>,
}

#[cfg(feature = "native-h264-encoder")]
pub(super) fn native_h264(args: &[String]) -> Result<(Command, NativeH264Options), Refusal> {
    let mut grouped = grouped_with(args, &NATIVE_H264)?;
    let mut native = NativeH264Options::default();
    if let [(_, options)] = grouped.outputs.as_mut_slice() {
        options.retain(|(option, value)| {
            if *option != "-qp" {
                return true;
            }
            native.qp = value.map(str::to_owned);
            false
        });
    }
    Ok((parse_grouped(grouped)?, native))
}

fn parse_grouped(grouped: Grouped<'_>) -> Result<Command, Refusal> {
    let Grouped {
        inputs,
        outputs,
        yes,
        no,
        null,
        level,
    } = grouped;
    let level = crate::ffprobe::args::loglevel(level).ok().flatten();
    let overwrite = match (yes, no) {
        (true, true) => return Err(usage("Error, both -y and -n supplied. Exiting.")),
        (true, false) => Overwrite::Yes,
        (false, true) => Overwrite::No,
        (false, false) => Overwrite::Ask,
    };
    if inputs.len() > coreav_isobmff_write::MAX_REMUX_INPUTS {
        return Err(Refusal::not_native("more than sixteen input files"));
    }
    if inputs.len() > 1 && inputs.iter().any(|(_, group)| !group.is_empty()) {
        return Err(Refusal::not_native("input options with several inputs"));
    }
    let (input, input_options) = inputs
        .first()
        .cloned()
        .ok_or_else(|| usage("No input file: give one with -i INPUT."))?;
    let more_inputs: Vec<String> = inputs
        .iter()
        .skip(1)
        .map(|(path, _)| file_path(path))
        .collect();
    for (path, _) in inputs.iter().skip(1) {
        if *path == "-"
            || path.starts_with("pipe:")
            || (!path.starts_with("file:") && !local(path, cfg!(windows)))
        {
            return Err(Refusal::not_native(
                "an input named with a protocol or pipe",
            ));
        }
    }
    let (output, output_options) = match outputs.as_slice() {
        [] => return Err(usage("At least one output file must be specified")),
        [one] => one.clone(),
        _ => return Err(Refusal::not_native("a command with several outputs")),
    };
    let format = output_options
        .iter()
        .rev()
        .find_map(|(option, value)| (*option == "-f").then_some(*value).flatten());
    let transport = match format {
        Some("mpegts") => true,
        None => extension_muxer(output) == Some(Muxer::Mpegts),
        _ => false,
    };
    let playlist = match format {
        Some(format) => format == "hls",
        None => std::path::Path::new(output)
            .extension()
            .is_some_and(|extension| extension.eq_ignore_ascii_case("m3u8")),
    };
    transport_options(&input_options, &output_options, transport)?;
    if playlist && output.starts_with("file:") {
        return Err(Refusal::not_native(
            "an HLS playlist named with a protocol, which its lines repeat",
        ));
    }
    let mut command = Command {
        input: file_path(input),
        stored: None,
        warnings: level.is_none_or(|level| level >= 24),
        errors: level.is_none_or(|level| level >= 16),
        #[cfg(feature = "thumbnail")]
        reported: Reported::default(),
        replaced_texts: ReplacedTexts::default(),
        lacks: Lacks::default(),
        more_inputs,
        demuxer: None,
        input_seek: None,
        input_duration: None,
        input_until: None,
        input_threads: None,
        output: file_path(output),
        muxer: Muxer::Mp4,
        hls: playlist.then(Hls::default),
        without_tags: false,
        sample_rate: None,
        channels: None,
        seek: None,
        duration: None,
        until: None,
        maps: Vec::new(),
        codecs: Vec::new(),
        encoding: Encoding::default(),
        frames: FrameOptions::default(),
        noautorotate: false,
        no_video: false,
        beside_mode: false,
        no_audio: false,
        no_subtitle: false,
        no_data: false,
        map_metadata: MapMetadata::Default,
        segment_time: Rational::from_int(2),
        experimental: false,
        realtime: false,
        null,
        aac_filter: false,
        annexb_filter: false,
        overwrite,
        stage: Stage::default(),
        #[cfg(feature = "native-opus-encoder")]
        native_opus: false,
    };
    let input_format = input_options
        .iter()
        .rev()
        .find_map(|(option, value)| (*option == "-f").then_some(*value).flatten());
    let raw = input_format == Some("s16le");
    let raw_frames = (input_format == Some("rawvideo"))
        .then(|| raw_video(&input_options, &output_options))
        .transpose()?;
    let png_files = (matches!(input_format, None | Some("image2")) && names_png_files(input))
        .then(|| png_files(&input_options, &output_options))
        .transpose()?;
    let mut input_rate = None;
    let mut input_channels = None;
    let mut safe = None;
    for (option, value) in input_options {
        let text = value.unwrap_or_default();
        match option {
            "-ss" => command.input_seek = Some(time(option, text)?),
            "-t" => command.input_duration = Some(time(option, text)?),
            "-to" => command.input_until = Some(time(option, text)?),
            "-f" => {}
            _ if raw_frames.is_some() && RAW_VIDEO.contains(&option) => {}
            _ if png_files.is_some() && PNG_FILES.contains(&option) => {}
            "-ar" if raw => input_rate = Some(rate(option, text)?),
            "-ac" if raw => {
                input_channels =
                    Some(text.parse::<u16>().ok().filter(|n| *n > 0).ok_or_else(|| {
                        not_native(
                            option,
                            Some(text),
                            "an audio channel count outside the native integer syntax",
                        )
                    })?)
            }
            "-fflags" if matches!(text, "+genpts" | "genpts") => {}
            "-fflags" => {
                return Err(not_native(
                    option,
                    Some(text),
                    "of the demuxer flags only +genpts is native (MP4 and Matroska time every packet, so it changes nothing)",
                ));
            }
            "-threads" => {
                command.input_threads = Some(threads(text)?);
            }
            "-noautorotate" => command.noautorotate = true,
            "-re" => command.realtime = true,
            "-safe" => safe = Some(boolean(option, text)?),
            _ => {
                return Err(not_native(
                    option,
                    None,
                    "it is not native as an input option",
                ));
            }
        }
    }
    command.demuxer = if raw {
        let (Some(rate), Some(channels)) = (input_rate, input_channels) else {
            return Err(Refusal::not_native(
                "raw PCM input without explicit -ar and -ac",
            ));
        };
        Some(Demuxer::S16le(
            coreav_audio::raw::RawS16Format::new(rate, channels)
                .map_err(|error| not_native("-f", Some("s16le"), &error.to_string()))?,
        ))
    } else if let Some(video) = raw_frames {
        Some(Demuxer::RawVideo(video))
    } else if let Some(files) = png_files {
        Some(Demuxer::PngFiles(files))
    } else {
        input_format.map(demuxer).transpose()?
    };
    match (&mut command.demuxer, safe) {
        (Some(Demuxer::Concat { safe }), Some(given)) => *safe = given,
        (_, Some(_)) => return Err(usage("Option safe not found.")),
        (_, None) => {}
    }
    if input.starts_with("pipe:") && !stdin(input) {
        return Err(Refusal::not_native("an input from a pipe"));
    }
    if !input.starts_with("file:") && !local(input, cfg!(windows)) && !stdin(input) {
        return Err(Refusal::not_native("an input named with a protocol"));
    }
    let mut format = None;
    let mut segment_format = None;
    let mut segment_time = None;
    let mut encoders = Vec::new();
    let mut audio_encoders = Vec::new();
    let mut movflags = false;
    let mut vsync = false;
    let update = output_options
        .iter()
        .any(|(option, _)| *option == "-update");
    for (option, value) in output_options {
        let text = value.unwrap_or_default();
        if let Some(spec) = codec_option(option) {
            let codec = match text {
                "copy" => Codec::Copy,
                "libx264" => Codec::Libx264,
                "ffv1" => Codec::Ffv1,
                "libopus" => Codec::Audio(AudioEncoder::Libopus),
                "aac" => Codec::Audio(AudioEncoder::Aac),
                "libmp3lame" => Codec::Audio(AudioEncoder::Libmp3lame),
                "flac" => Codec::Flac,
                "pcm_s16le" => Codec::AviAudio(AviAudio::PcmS16),
                "pcm_f32le" => Codec::PcmF32,
                "pcm_u8" => Codec::AviAudio(AviAudio::PcmU8),
                "png" => Codec::Video(VideoEncoder::Png),
                "bmp" => Codec::Video(VideoEncoder::Bmp),
                "rawvideo" => Codec::Video(VideoEncoder::Rawvideo),
                _ => {
                    return Err(not_native(
                        option,
                        Some(text),
                        "coreav ffmpeg copies streams (-c copy) and encodes video with libx264 and audio with flac, libopus, aac or libmp3lame",
                    ));
                }
            };
            command.codecs.push((spec?, codec));
            continue;
        }
        if let Some(name) = OPUS_OPTIONS.iter().find(|name| **name == option) {
            command.encoding.opus.push((name, text.to_owned()));
            continue;
        }
        let value = Some(text.to_owned());
        let encoding = &mut command.encoding;
        match option {
            "-crf" => encoding.crf = value,
            "-b:v" => encoding.bitrate = value,
            "-preset" => encoding.preset = value,
            "-g" => encoding.gop = value,
            "-profile:v" => encoding.profile = value,
            "-level" | "-level:v" => encoding.level = value,
            "-vf" | "-filter:v" => encoding.filter = value,
            "-s" => encoding.size = value,
            "-pix_fmt" => encoding.pixel_format = value,
            "-b:a" => encoding.audio_bitrate = value,
            "-q:a" | "-qscale:a" => encoding.audio_quality = value,
            "-q:v" | "-q" => {
                if !text.parse::<f64>().is_ok_and(f64::is_finite) {
                    return Err(not_native(
                        option,
                        Some(text),
                        "video quality requires a finite number in native syntax",
                    ));
                }
                encoding.video_quality = true;
                // Without a stream type it is the audio's quality too.
                if option == "-q:v" {
                    continue;
                }
                encoding.audio_quality = value;
            }
            "-fps_mode" | "-vsync" => {
                let mode = match (option, text) {
                    (_, "passthrough") | ("-vsync", "0") => FrameMode::Passthrough,
                    ("-fps_mode", "cfr") => FrameMode::Constant,
                    ("-fps_mode", "vfr") => FrameMode::Variable,
                    ("-fps_mode", "auto") => FrameMode::Auto,
                    _ => {
                        return Err(not_native(
                            option,
                            Some(text),
                            "of the frame-rate modes only passthrough, and cfr, vfr and auto \
                             with -fps_mode, are native",
                        ));
                    }
                };
                vsync |= option == "-vsync";
                if vsync && (mode.numbers() || encoding.mode.numbers()) {
                    return Err(not_native(
                        "-vsync",
                        None,
                        "ffmpeg refuses it, also beside -fps_mode",
                    ));
                }
                if mode == FrameMode::Passthrough && encoding.mode.numbers() {
                    return Err(not_native(
                        option,
                        Some(text),
                        "it is not native after another -fps_mode",
                    ));
                }
                encoding.mode = mode;
            }
            _ => {}
        }
        if matches!(
            option,
            "-crf"
                | "-b:v"
                | "-preset"
                | "-g"
                | "-profile:v"
                | "-level"
                | "-level:v"
                | "-vf"
                | "-filter:v"
                | "-s"
                | "-pix_fmt"
                | "-fps_mode"
                | "-vsync"
        ) {
            encoders.push(option);
            continue;
        }
        if matches!(option, "-b:a" | "-q:a" | "-qscale:a" | "-q") {
            audio_encoders.push(option);
            continue;
        }
        match option {
            "-bsf:v" => command.annexb_filter = true,
            "-bsf:a"
                if text == "aac_adtstoasc"
                    && matches!(command.demuxer, Some(Demuxer::Concat { .. })) =>
            {
                command.aac_filter = true;
            }
            "-bsf:a" => {
                return Err(not_native(
                    option,
                    Some(text),
                    "bitstream filters are not applied, except aac_adtstoasc in a join, which leaves its AAC as it is",
                ));
            }
            "-frames:v" | "-vframes" => {
                command.frames.limit = Some(text.parse().map_err(|_| {
                    not_native(
                        option,
                        Some(text),
                        "a frame limit outside the native unsigned integer syntax",
                    )
                })?);
            }
            "-update" => command.frames.update = boolean(option, text)?,
            "-r" => {
                let rate = match text.split_once('/') {
                    Some((n, d)) => n
                        .parse::<i128>()
                        .ok()
                        .zip(d.parse::<u64>().ok())
                        .and_then(|(n, d)| Rational::new(n, d)),
                    None if !text.contains(':') => crate::clip::parse_time(text),
                    None => None,
                };
                let rate = match rate {
                    Some(rate) if rate.num > 0 => nearest_rate(rate).ok_or_else(|| {
                        not_native(option, Some(text), "a rate too close to 0 or too high")
                    })?,
                    Some(_) => return Err(usage("Invalid output frame rate")),
                    None if text
                        .parse::<f64>()
                        .is_ok_and(|r| !r.is_finite() || r <= 0.0)
                        || text.split_once(['/', ':']).is_some_and(|(n, d)| {
                            n.parse::<f64>()
                                .ok()
                                .zip(d.parse::<f64>().ok())
                                .is_some_and(|(n, d)| {
                                    d == 0.0 || !(n / d).is_finite() || n / d <= 0.0
                                })
                        })
                        || (text.bytes().all(|b| b.is_ascii_alphabetic())
                            && !matches!(
                                text,
                                "ntsc"
                                    | "pal"
                                    | "film"
                                    | "qntsc"
                                    | "qpal"
                                    | "sntsc"
                                    | "spal"
                                    | "PI"
                                    | "E"
                                    | "PHI"
                            )) =>
                    {
                        return Err(usage("Invalid output frame rate"));
                    }
                    None => {
                        return Err(not_native(
                            option,
                            Some(text),
                            "a frame-rate name or expression outside the native integer-ratio and decimal syntax",
                        ));
                    }
                };
                command.frames.rate = Some(rate);
            }
            "-ss" => command.seek = Some(time(option, text)?),
            "-t" => command.duration = Some(time(option, text)?),
            "-to" => command.until = Some(time(option, text)?),
            "-f" => format = Some(text),
            "-ar" => command.sample_rate = Some(rate(option, text)?),
            "-ac" => {
                command.channels =
                    Some(text.parse::<u16>().ok().filter(|n| *n > 0).ok_or_else(|| {
                        not_native(
                            option,
                            Some(text),
                            "an audio channel count outside the native integer syntax",
                        )
                    })?)
            }
            "-map" => command.maps.push(parse_map(text)?),
            "-map_metadata" => {
                let stream = text
                    .strip_prefix("0:s:")
                    .filter(|n| !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit()))
                    .and_then(|n| n.parse().ok());
                command.map_metadata = match (command.map_metadata, stream) {
                    (MapMetadata::Default, _) if text == "-1" => MapMetadata::Strip,
                    (MapMetadata::Default, Some(index)) => MapMetadata::Stream(index),
                    _ => {
                        return Err(not_native(
                            option,
                            Some(text),
                            "of -map_metadata only one -1 or 0:s:N (an input stream's index) is native",
                        ));
                    }
                };
            }
            "-movflags" if matches!(text, "+faststart" | "faststart") => movflags = true,
            "-movflags" => {
                return Err(not_native(
                    option,
                    Some(text),
                    "of the MP4 flags only +faststart is native (the movie box always comes first)",
                ));
            }
            "-segment_time" => {
                segment_time = Some(match time(option, text)? {
                    t if t.num > 0 => t,
                    _ => {
                        return Err(not_native(
                            option,
                            Some(text),
                            "a segment duration outside the native positive-duration range",
                        ));
                    }
                });
            }
            "-segment_format" => segment_format = Some(text),
            "-hls_time" | "-hls_list_size" | "-start_number" => {
                let Some(hls) = command.hls.as_mut() else {
                    return Err(not_native(option, None, "it is an option of the hls muxer"));
                };
                let outside = || {
                    not_native(
                        option,
                        Some(text),
                        "a value outside the native numeric syntax",
                    )
                };
                if option == "-hls_time" {
                    let time = time(option, text)?;
                    let micros = time
                        .num
                        .checked_mul(1_000_000)
                        .map(|n| n / i128::from(time.den));
                    hls.time = micros
                        .and_then(|micros| u64::try_from(micros).ok())
                        .ok_or_else(outside)?;
                } else {
                    let number = text.parse::<u32>().map_err(|_| outside())?;
                    if option == "-start_number" {
                        hls.start_number = number.into();
                    } else {
                        // FFmpeg takes no more than an `int` holds.
                        let number = i32::try_from(number).map_err(|_| outside())?;
                        hls.list_size = usize::try_from(number).map_err(|_| outside())?;
                    }
                }
            }
            "-threads" => {
                threads(text)?;
                command.encoding.threads = Some(text.to_owned());
            }
            "-max_muxing_queue_size" => {
                text.parse::<u32>().map_err(|_| {
                    not_native(
                        option,
                        Some(text),
                        "a queue size outside the native unsigned integer syntax",
                    )
                })?;
            }
            "-strict" if matches!(text, "-2" | "experimental") => command.experimental = true,
            "-strict" => {
                return Err(not_native(
                    option,
                    Some(text),
                    "of the strictness levels only -2 (experimental) is native",
                ));
            }
            "-an" => command.no_audio = true,
            "-vn" => command.no_video = true,
            "-sn" => command.no_subtitle = true,
            "-dn" => command.no_data = true,
            _ => {
                return Err(not_native(
                    option,
                    None,
                    "it is not native as an output option",
                ));
            }
        }
    }
    if command.null {
        return Ok(command);
    }
    if command.hls.is_none() {
        command.muxer = muxer(format, output)?;
    } else if movflags || command.experimental || command.aac_filter {
        return Err(Refusal::not_native("these options on HLS output"));
    }
    if command.muxer == Muxer::Image2Pipe && update {
        return Err(not_native(
            "-update",
            None,
            "it is native only for image files",
        ));
    }
    if movflags && command.muxer == Muxer::Flv {
        return Err(not_native(
            "-movflags",
            None,
            "it is not an option of FLV output",
        ));
    }
    if command.experimental && raw {
        return Err(Refusal::not_native("-strict with raw PCM input"));
    }
    let raw_to_mp3 = raw && command.muxer == Muxer::Mp3 && stdout(output);
    if stdin(input)
        && raw_frames.is_none()
        && !raw_to_mp3
        && !matches!(command.muxer, Muxer::S16le | Muxer::F32le)
    {
        return Err(Refusal::not_native("an input from a pipe"));
    }
    if (output == "-" || output.starts_with("pipe:"))
        && !(stdout(output)
            && (raw_to_mp3
                || command.muxer.ogg()
                || command.muxer.matroska().is_some()
                || matches!(
                    command.muxer,
                    Muxer::S16le | Muxer::F32le | Muxer::Wav | Muxer::Rawvideo | Muxer::Image2Pipe
                )))
    {
        return Err(Refusal::not_native("an output to a pipe"));
    }
    if !output.starts_with("file:") && !local(output, cfg!(windows)) && !stdout(output) {
        return Err(Refusal::not_native("an output named with a protocol"));
    }
    if let Some(option) = audio_encoders
        .iter()
        .copied()
        .find(|option| *option != "-b:a")
        && command.muxer != Muxer::Mp3
        && !command
            .codecs
            .iter()
            .any(|(_, codec)| *codec == Codec::Audio(AudioEncoder::Libmp3lame))
    {
        return Err(not_native(
            option,
            None,
            "audio quality is supported only with libmp3lame",
        ));
    }
    if let Some((option, _)) = command.encoding.opus.first()
        && !matches!(command.muxer, Muxer::Opus | Muxer::Webm)
        && !command
            .codecs
            .iter()
            .any(|(_, codec)| *codec == Codec::Audio(AudioEncoder::Libopus))
    {
        return Err(not_native(
            option,
            None,
            "it is supported only with libopus",
        ));
    }
    if let Some(option) = encoders.first()
        && !command.codecs.iter().any(|(_, c)| *c == Codec::Libx264)
        && !(command.muxer == Muxer::Mp4
            && command.encoding.bitrate.is_none()
            && command
                .encoding
                .filter
                .as_deref()
                .is_none_or(|filter| filter.starts_with("crop=")))
        && !command.muxer.frames()
        && command.muxer != Muxer::Matroska
    {
        return Err(not_native(
            option,
            None,
            "it is an encoder option, and coreav ffmpeg encodes video only with -c:v libx264",
        ));
    }
    if let Some(option) = audio_encoders.first()
        && !matches!(
            command.muxer,
            Muxer::Mp3 | Muxer::Mp4 | Muxer::Ipod | Muxer::Opus | Muxer::Webm
        )
        && !command
            .codecs
            .iter()
            .any(|(_, c)| matches!(c, Codec::Audio(_) | Codec::AviAudio(_)))
    {
        return Err(not_native(
            option,
            None,
            "it is an audio encoder option, and coreav ffmpeg encodes audio with libopus, aac or libmp3lame",
        ));
    }
    let pcm_mp4 = command.muxer == Muxer::Mp4
        && command
            .codecs
            .iter()
            .any(|(_, codec)| *codec == Codec::AviAudio(AviAudio::PcmS16));
    if !matches!(
        command.muxer,
        Muxer::Avi | Muxer::Wav | Muxer::S16le | Muxer::F32le | Muxer::Flac
    ) && command.codecs.iter().any(|(_, codec)| {
        matches!(codec, Codec::AviAudio(_) | Codec::PcmF32)
            && !(pcm_mp4 && *codec == Codec::AviAudio(AviAudio::PcmS16))
    }) {
        return Err(Refusal::not_native(
            "PCM encoding to an unsupported container",
        ));
    }
    if matches!(
        command.muxer,
        Muxer::Wav | Muxer::S16le | Muxer::F32le | Muxer::Flac
    ) || pcm_mp4 && command.no_video
    {
        if movflags {
            return Err(not_native(
                "-movflags",
                None,
                "it is not an option of native audio output",
            ));
        }
    } else if command.sample_rate.is_some()
        && !matches!(command.muxer, Muxer::Mp4 | Muxer::Ipod | Muxer::Mp3)
        && !command.muxer.ogg()
        && command.muxer.matroska().is_none()
    {
        return Err(not_native(
            "-ar",
            None,
            "it is not supported on this output",
        ));
    } else if command.channels.is_some()
        && !matches!(command.muxer, Muxer::Mp4 | Muxer::Ipod | Muxer::Mp3)
        && !command.muxer.ogg()
        && command.muxer.matroska().is_none()
    {
        return Err(not_native(
            "-ac",
            None,
            "it is not supported on this output",
        ));
    }
    // Beside a rate alone, sound can be copied.
    let limited = command.frames.limit.is_some();
    let video = Spec::Kind(Kind2::Video, None);
    let copied = command
        .codecs
        .iter()
        .enumerate()
        .any(|(at, (spec, codec))| {
            let counts = limited || !matches!(spec, Spec::Kind(Kind2::Audio, _));
            *codec == Codec::Copy && counts && !command.codecs.iter().skip(at + 1).any(|(later, _)| {
                later == spec
                    || *later == Spec::All
                    || !limited && *spec == Spec::All && *later == video
                    || matches!((later, spec), (Spec::Kind(a, None), Spec::Kind(b, _)) if a == b)
            })
        });
    let encoded_limit = (matches!(command.muxer, Muxer::Mp4 | Muxer::Matroska)
        || !limited && command.muxer == Muxer::Flv)
        && !copied
        && command.frames
            == (FrameOptions {
                limit: command.frames.limit,
                rate: command.frames.rate,
                ..FrameOptions::default()
            });
    if !command.muxer.frames() && command.frames != FrameOptions::default() && !encoded_limit {
        return Err(Refusal::not_native(
            "image and raw-video options on another output",
        ));
    }
    if command.muxer == Muxer::Segment {
        let written = match segment_format {
            None => extension_muxer(output),
            Some("mp4") => Some(Muxer::Mp4),
            Some(_) => None,
        };
        if written != Some(Muxer::Mp4) {
            return Err(Refusal::not_native("a segment format other than MP4"));
        }
        if let Some(t) = segment_time {
            command.segment_time = t;
        }
    } else {
        for (option, given) in [
            ("-segment_format", segment_format.is_some()),
            ("-segment_time", segment_time.is_some()),
        ] {
            if given {
                return Err(not_native(
                    option,
                    None,
                    "it is an option of the segment muxer (-f segment)",
                ));
            }
        }
    }
    for map in &command.maps {
        if map.file >= inputs.len() {
            return Err(usage(format!("Invalid input file index: {}.", map.file)));
        }
    }
    Ok(command)
}

fn transport_options(
    input: &Group<'_>,
    output: &Group<'_>,
    transport: bool,
) -> Result<(), Refusal> {
    if !transport {
        if let Some((option, value)) = output.iter().find(|(option, _)| *option == "-bsf:v") {
            return Err(not_native(
                option,
                *value,
                "bitstream filters are not applied",
            ));
        }
        return Ok(());
    }
    for (option, value) in input {
        if *option != "-f" {
            return Err(not_native(
                option,
                *value,
                "unqualified MPEG-TS copy input option",
            ));
        }
    }
    for (option, value) in output {
        if codec_option(option).is_some()
            || matches!(*option, "-f" | "-an" | "-sn" | "-dn" | "-map")
            || *option == "-bsf:v" && *value == Some("h264_mp4toannexb")
        {
            continue;
        }
        return Err(not_native(
            option,
            *value,
            "unqualified MPEG-TS copy output option",
        ));
    }
    Ok(())
}

fn demuxer(name: &str) -> Result<Demuxer, Refusal> {
    match name {
        "mov,mp4,m4a,3gp,3g2,mj2" | "mov" | "mp4" | "m4a" | "3gp" | "3g2" | "mj2" => {
            Ok(Demuxer::Isobmff)
        }
        "matroska,webm" | "matroska" | "webm" => Ok(Demuxer::Matroska),
        "concat" => Ok(Demuxer::Concat { safe: true }),
        _ => Err(not_native(
            "-f",
            Some(name),
            "coreav ffmpeg reads MP4/MOV, Matroska, WebM, explicit s16le with -ar and -ac, or rawvideo in rgb24",
        )),
    }
}

/// The input options that describe raw frames.
const RAW_VIDEO: [&str; 6] = [
    "-s",
    "-video_size",
    "-pix_fmt",
    "-pixel_format",
    "-r",
    "-framerate",
];

/// The output options that an encode of raw frames carries out, besides
/// those that choose a codec.
const RAW_VIDEO_OUTPUT: [&str; 14] = [
    "-f",
    "-pix_fmt",
    "-crf",
    "-b:v",
    "-preset",
    "-g",
    "-profile:v",
    "-level",
    "-level:v",
    "-threads",
    "-movflags",
    "-an",
    "-sn",
    "-dn",
];

/// Refuses every option that an encode of raw frames does not carry out,
/// because a pipe can be read only once. `described` are the options that
/// describe the input.
fn only_carried_out(
    options: &[(&str, Option<&str>)],
    output_options: &[(&str, Option<&str>)],
    described: &[&str],
) -> Result<(), Refusal> {
    let taken = |option: &str| option == "-f" || described.contains(&option);
    let carried =
        |option: &str| RAW_VIDEO_OUTPUT.contains(&option) || codec_option(option).is_some();
    let other = |(option, _): &&(&str, _)| !taken(option);
    let left = |(option, _): &&(&str, _)| !carried(option);
    if let Some((option, _)) = options.iter().find(other) {
        return Err(not_native(
            option,
            None,
            "it is not native before raw video or PNG input",
        ));
    }
    if let Some((option, _)) = output_options.iter().find(left) {
        return Err(not_native(
            option,
            None,
            "it is not native after raw video or PNG input",
        ));
    }
    Ok(())
}

/// The raw frames that the options before the input describe: `-r` goes
/// before `-framerate`, and 25 frames a second are the default.
fn raw_video(
    options: &[(&str, Option<&str>)],
    output_options: &[(&str, Option<&str>)],
) -> Result<RawVideo, Refusal> {
    only_carried_out(options, output_options, &RAW_VIDEO)?;
    let last = |name| last(options, name);
    let one = |a, b| match (last(a), last(b)) {
        (Some(_), Some(_)) => Err(not_native(a, None, "it is given beside its other name")),
        (Some(value), None) => Ok(Some((a, value))),
        (None, value) => Ok(value.map(|value| (b, value))),
    };
    match one("-pix_fmt", "-pixel_format")? {
        Some((_, "rgb24")) => {}
        Some((option, other)) => {
            return Err(not_native(
                option,
                Some(other),
                "of the pixel formats of raw video input only rgb24 is native",
            ));
        }
        None => {
            return Err(Refusal::not_native(
                "raw video input without -pix_fmt rgb24 before it",
            ));
        }
    }
    let Some((option, size)) = one("-s", "-video_size")? else {
        return Err(Refusal::not_native("raw video input without its size"));
    };
    let side = |text: &str| {
        let digits = !text.is_empty() && text.bytes().all(|b| b.is_ascii_digit());
        digits.then(|| text.parse::<u32>().ok()).flatten()
    };
    let (width, height) = size
        .split_once('x')
        .and_then(|(width, height)| side(width).zip(side(height)))
        .ok_or_else(|| not_native(option, Some(size), "the size must be WxH in pixels"))?;
    Ok(RawVideo {
        width,
        height,
        rate: frame_rate(options)?,
    })
}

/// The input options that describe numbered PNG files.
const PNG_FILES: [&str; 3] = ["-r", "-framerate", "-start_number"];

/// Whether the input is a pattern of numbered PNG files. A file that has this
/// name itself is read as what it holds, unless that is a PNG file.
fn names_png_files(input: &str) -> bool {
    let png = |file: std::fs::File| {
        let mut head = Vec::new();
        let read = file.take(8).read_to_end(&mut head);
        read.is_ok() && head == *b"\x89PNG\r\n\x1a\n"
    };
    input.ends_with(".png")
        && local(input, cfg!(windows))
        && Pattern::parse(input).is_some()
        && std::fs::metadata(input).map_or(true, |found| {
            found.is_file() && std::fs::File::open(input).is_ok_and(png)
        })
}

/// The numbered PNG files that the options before the input describe.
/// FFmpeg reads the value of `-framerate` also when `-r` replaces it.
fn png_files(
    options: &[(&str, Option<&str>)],
    output_options: &[(&str, Option<&str>)],
) -> Result<PngFiles, Refusal> {
    only_carried_out(options, output_options, &PNG_FILES)?;
    let option = "-start_number";
    let start = last(options, option).unwrap_or("0");
    let digits = !start.is_empty() && start.bytes().all(|b| b.is_ascii_digit());
    let number = digits.then(|| start.parse::<u32>().ok()).flatten();
    let start = number
        .filter(|number| *number <= 1_000_000_000)
        .ok_or_else(|| not_native(option, Some(start), "it must be up to 1000000000"))?;
    stated_rate(options, "-framerate")?;
    let rate = frame_rate(options)?;
    Ok(PngFiles { start, rate })
}

/// The value of the last option named `name`.
fn last<'a>(options: &[(&str, Option<&'a str>)], name: &str) -> Option<&'a str> {
    let mut given = options.iter().rev();
    given.find_map(|(option, value)| (*option == name).then_some(*value).flatten())
}

/// `-r` before `-framerate`, or 25 frames a second.
fn frame_rate(options: &[(&str, Option<&str>)]) -> Result<(u32, u32), Refusal> {
    let rate = match stated_rate(options, "-r")? {
        None => stated_rate(options, "-framerate")?,
        rate => rate,
    };
    Ok(rate.unwrap_or((25, 1)))
}

fn stated_rate(
    options: &[(&str, Option<&str>)],
    option: &str,
) -> Result<Option<(u32, u32)>, Refusal> {
    let Some(rate) = last(options, option) else {
        return Ok(None);
    };
    raw_rate(rate).map(Some).ok_or_else(|| {
        not_native(
            option,
            Some(rate),
            "the rate must be a ratio of whole numbers or a decimal of up to three places",
        )
    })
}

/// The rate nearest to `rate` whose terms are both at most 1,001,000, to which
/// FFmpeg rounds: 30000/1001 for 29.97002997, 899130/30001 for 29.970001.
fn nearest_rate(rate: Rational) -> Option<Rational> {
    const MOST: i128 = 1_001_000;
    let (mut a, mut b) = (rate.num, i128::from(rate.den));
    let (mut before, mut last) = ((0, 1), (1, 0));
    while b != 0 {
        let whole = a.checked_div(b)?;
        let step = |times: i128| {
            let term = |last: i128, before: i128| times.checked_mul(last)?.checked_add(before);
            Some((term(last.0, before.0)?, term(last.1, before.1)?))
        };
        let next = step(whole)?;
        if next.0 > MOST || next.1 > MOST {
            let room = |last: i128, before: i128| {
                let left = MOST.checked_sub(before)?;
                left.checked_div(last).or(Some(whole))
            };
            let times = room(last.0, before.0)?.min(room(last.1, before.1)?);
            let fraction = |(num, den): (i128, i128)| Rational::new(num, u64::try_from(den).ok()?);
            let far = |to: Rational| {
                let cross = to.num.checked_mul(rate.den.into())?;
                let gap = cross.checked_sub(rate.num.checked_mul(to.den.into())?)?;
                Rational::new(gap.checked_abs()?, to.den)
            };
            let (near, last) = (fraction(step(times)?), fraction(last));
            let closer = match (near, last) {
                (Some(near), Some(last)) if far(near)?.checked_lt(far(last)?)? => near,
                (near, last) => last.or(near)?,
            };
            return Some(closer).filter(|rate| rate.num > 0);
        }
        (before, last) = (last, next);
        (a, b) = (b, a.checked_rem(b)?);
    }
    Rational::new(last.0, u64::try_from(last.1).ok()?)
}

/// `N/D` or a decimal in lowest terms, both at most the 1,001,000 to which
/// FFmpeg rounds a rate's terms.
fn raw_rate(text: &str) -> Option<(u32, u32)> {
    let whole = |text: &str| {
        let digits = !text.is_empty() && text.bytes().all(|b| b.is_ascii_digit());
        digits.then(|| text.parse::<u64>().ok()).flatten()
    };
    let (num, den) = if let Some((num, den)) = text.split_once('/') {
        (whole(num)?, whole(den)?)
    } else if let Some((units, places)) = text.split_once('.') {
        let scale = 10u64.pow(u32::try_from(places.len()).ok().filter(|n| *n <= 3)?);
        let thousandths = whole(units)?
            .checked_mul(scale)?
            .checked_add(whole(places)?)?;
        (thousandths, scale)
    } else {
        (whole(text)?, 1)
    };
    let (mut a, mut b) = (num, den);
    while b != 0 {
        (a, b) = (b, a % b);
    }
    let term = |n: u64| {
        let n = u32::try_from(n.checked_div(a)?).ok()?;
        (1..=1_001_000).contains(&n).then_some(n)
    };
    Some((term(num)?, term(den)?))
}

/// Native boolean values: 0, 1, `true`, `yes`, `false` or `no`.
/// Other integers are usage errors for `-safe`; image options fall back
/// because another muxer may ignore them without rejecting their values.
fn boolean(option: &str, text: &str) -> Result<bool, Refusal> {
    match (text, text.parse::<i64>()) {
        (_, Ok(1)) | ("true" | "yes", _) => Ok(true),
        (_, Ok(0)) | ("false" | "no", _) => Ok(false),
        (_, Ok(_)) if option == "-safe" => Err(usage(format!(
            "Unable to parse option value \"{text}\" as boolean"
        ))),
        _ => Err(not_native(option, Some(text), "an unknown boolean value")),
    }
}

fn threads(text: &str) -> Result<usize, Refusal> {
    if text == "auto" {
        return Ok(0);
    }
    text.parse::<u32>()
        .ok()
        .and_then(|count| usize::try_from(count).ok())
        .ok_or_else(|| {
            not_native(
                "-threads",
                Some(text),
                "a thread count outside the native unsigned integer syntax",
            )
        })
}

/// The muxer `ffmpeg` guesses from an output name's extension, among those
/// CoreAV writes.
fn extension_muxer(output: &str) -> Option<Muxer> {
    let extension = std::path::Path::new(output)
        .extension()?
        .to_str()?
        .to_ascii_lowercase();
    match extension.as_str() {
        "mp4" => Some(Muxer::Mp4),
        "m4a" => Some(Muxer::Ipod),
        "mp3" => Some(Muxer::Mp3),
        "ogg" => Some(Muxer::Ogg),
        "opus" => Some(Muxer::Opus),
        "flac" => Some(Muxer::Flac),
        "avi" => Some(Muxer::Avi),
        "wav" => Some(Muxer::Wav),
        "png" | "bmp" => Some(Muxer::Image2),
        "yuv" => Some(Muxer::Rawvideo),
        "y4m" => Some(Muxer::Yuv4mpeg),
        "mkv" => Some(Muxer::Matroska),
        "mka" => Some(Muxer::MatroskaAudio),
        "ts" => Some(Muxer::Mpegts),
        "webm" => Some(Muxer::Webm),
        "flv" => Some(Muxer::Flv),
        _ => None,
    }
}

fn muxer(format: Option<&str>, output: &str) -> Result<Muxer, Refusal> {
    match format {
        Some("mp4") => Ok(Muxer::Mp4),
        Some("ipod") => Ok(Muxer::Ipod),
        Some("mp3") => Ok(Muxer::Mp3),
        Some("ogg") => Ok(Muxer::Ogg),
        Some("opus") => Ok(Muxer::Opus),
        Some("flac") => Ok(Muxer::Flac),
        Some("avi") => Ok(Muxer::Avi),
        Some("wav") => Ok(Muxer::Wav),
        Some("s16le") => Ok(Muxer::S16le),
        Some("f32le") => Ok(Muxer::F32le),
        Some("segment") => Ok(Muxer::Segment),
        Some("image2") => Ok(Muxer::Image2),
        Some("image2pipe") if stdout(output) => Ok(Muxer::Image2Pipe),
        Some("image2pipe") => Err(not_native(
            "-f",
            Some("image2pipe"),
            "it is native only to standard output",
        )),
        Some("rawvideo") => Ok(Muxer::Rawvideo),
        Some("yuv4mpegpipe") => Ok(Muxer::Yuv4mpeg),
        Some("matroska") => Ok(Muxer::Matroska),
        Some("mpegts") => Ok(Muxer::Mpegts),
        Some("webm") => Ok(Muxer::Webm),
        Some("flv") => Ok(Muxer::Flv),
        Some(other) => Err(not_native(
            "-f",
            Some(other),
            "coreav ffmpeg writes avi, mp4, ipod (M4A), mp3, ogg, opus, flac, wav, s16le, f32le, image2, image2pipe, rawvideo, yuv4mpegpipe, matroska, webm, mpegts, flv and segment",
        )),
        None => extension_muxer(output)
            .ok_or_else(|| Refusal::not_native("an unsupported output container")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::fallback::Reason;

    fn q(num: i128, den: u64) -> Rational {
        Rational::new(num, den).unwrap()
    }

    fn args(text: &str) -> Vec<String> {
        text.split_whitespace().map(str::to_owned).collect()
    }

    #[test]
    fn a_rate_is_rounded_to_terms_that_ffmpeg_keeps() {
        for (text, (num, den)) in [
            ("25", (25, 1)),
            ("29.97", (2997, 100)),
            ("29.970001", (899_130, 30_001)),
            ("30.0001", (300_001, 10_000)),
            ("12345.678", (728_395, 59)),
            ("1000.0001", (1000, 1)),
            ("90000.001", (90_000, 1)),
            ("30000000/1001001", (2997, 100)),
            ("2000000", (1_001_000, 1)),
        ] {
            let args = ["-i", "a.mp4", "-c:v", "libx264", "-r", text, "b.mp4"];
            let rate = parse(&args.map(str::to_owned))
                .unwrap()
                .frames
                .rate
                .unwrap();
            assert_eq!((rate.num, rate.den), (num, den), "{text}");
        }
        let args = ["-i", "a.mp4", "-c:v", "libx264", "-r", "1/9000000", "b.mp4"];
        assert!(parse(&args.map(str::to_owned)).is_err());
    }

    #[test]
    fn raw_video_input_states_its_size_and_rate() {
        let video = |options: &str| {
            let line = format!("-f rawvideo {options} -i - -pix_fmt yuv420p out.mp4");
            match parse(&args(&line)) {
                Ok(command) => match command.demuxer {
                    Some(Demuxer::RawVideo(video)) => Some((video.width, video.height, video.rate)),
                    other => panic!("{other:?}"),
                },
                Err(Refusal::NotNative(_)) => None,
                Err(other) => panic!("{other:?}"),
            }
        };
        for (options, expected) in [
            ("-pix_fmt rgb24 -s 64x48", Some((25, 1))),
            ("-pixel_format rgb24 -video_size 64x48", Some((25, 1))),
            ("-pix_fmt rgb24 -s 64x48 -r 50/2", Some((25, 1))),
            ("-pix_fmt rgb24 -s 64x48 -r 10 -framerate 20", Some((10, 1))),
            ("-pix_fmt rgb24 -s 64x48 -framerate 12.5", Some((25, 2))),
            ("-pix_fmt rgb24 -s 64x48 -r 29.97", Some((2_997, 100))),
            (
                "-pix_fmt rgb24 -s 64x48 -r 30000/1001",
                Some((30_000, 1_001)),
            ),
            ("-pix_fmt rgb24 -s 64x48 -r 1001000", Some((1_001_000, 1))),
            ("-pix_fmt rgb24 -s 64x48 -r 1001001", None),
            ("-pix_fmt rgb24 -s 64x48 -r 0", None),
            ("-pix_fmt rgb24 -s 64x48 -r 1/0", None),
            ("-pix_fmt rgb24 -s 64x48 -r ntsc", None),
            ("-pix_fmt rgb24 -s 64x48 -r 23.9760", None),
            ("-pix_fmt rgb24 -s 64x48 -video_size 32x24", None),
            ("-pix_fmt rgb24 -s 64x48 -ss 1", None),
            ("-pix_fmt rgb24 -s 64x48 -fflags +genpts", None),
            ("-pix_fmt rgb24 -s 64x48 -threads 2", None),
            ("-pix_fmt rgb24 -s vga", None),
            ("-pix_fmt rgb24 -s 64x", None),
            ("-pix_fmt rgb24", None),
            ("-pix_fmt bgr24 -s 64x48", None),
            ("-s 64x48", None),
        ] {
            let expected = expected.map(|rate| (64, 48, rate));
            assert_eq!(video(options), expected, "{options}");
        }
    }

    #[test]
    fn numbered_png_files_state_their_rate_and_first_number() {
        let files = |options: &str, input: &str| {
            let line = format!("{options} -i {input} -pix_fmt yuv420p out.mp4");
            match parse(&args(&line)) {
                Ok(command) => match command.demuxer {
                    Some(Demuxer::PngFiles(files)) => Some((files.start, files.rate)),
                    None => None,
                    other => panic!("{other:?}"),
                },
                Err(Refusal::NotNative(_)) => None,
                Err(other) => panic!("{other:?}"),
            }
        };
        for (options, expected) in [
            ("", Some((0, (25, 1)))),
            ("-f image2", Some((0, (25, 1)))),
            ("-framerate 10", Some((0, (10, 1)))),
            ("-framerate 10 -r 30000/1001", Some((0, (30_000, 1_001)))),
            ("-r 12.5 -start_number 7", Some((7, (25, 2)))),
            ("-start_number 007", Some((7, (25, 1)))),
            ("-start_number -1", None),
            ("-start_number 1k", None),
            ("-start_number 1000000001", None),
            ("-framerate 0", None),
            ("-framerate nope -r 30", None),
            ("-framerate nope -framerate 10", Some((0, (10, 1)))),
            ("-pattern_type glob", None),
            ("-loop 1", None),
            ("-ss 1", None),
            ("-f png_pipe", None),
        ] {
            assert_eq!(files(options, "a-%02d.png"), expected, "{options}");
        }
        for input in [
            "a.png",
            "a-%2d.png",
            "a-%d-%d.png",
            "a-%d.jpg",
            "file:a-%d.png",
        ] {
            assert_eq!(files("", input), None, "{input}");
        }
    }

    #[test]
    fn raw_video_takes_only_the_output_options_it_carries_out() {
        let parsed = |options: &str| {
            let input = "-f rawvideo -pix_fmt rgb24 -s 64x48 -i -";
            parse(&args(&format!("{input} {options} out.mp4"))).is_ok()
        };
        for options in [
            "-c:v libx264 -pix_fmt yuv420p -preset fast -crf 20 -g 5",
            "-vcodec libx264 -b:v 1M -profile:v high -level 4 -threads 2",
            "-f mp4 -movflags +faststart -an -sn -dn -level:v 4.1",
        ] {
            assert!(parsed(options), "{options}");
        }
        for options in [
            "-vn",
            "-max_muxing_queue_size 64",
            "-map 0",
            "-map_metadata -1",
            "-vf hflip",
            "-s 32x24",
            "-r 10",
            "-t 1",
            "-ss 1",
            "-frames:v 1",
            "-q:v 2",
            "-b:a 64k",
            "-ac 2",
            "-strict -2",
            "-fps_mode passthrough",
            "-bsf:v h264_mp4toannexb",
        ] {
            assert!(!parsed(options), "{options}");
        }
    }

    #[test]
    fn readers_of_a_stored_input_do_not_disturb_each_other() {
        use std::io::Write;
        const LEN: usize = 256 * 1024;
        let path = std::env::temp_dir().join(format!("coreav-stored-{}", std::process::id()));
        let mut file = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .create_new(true)
            .open(&path)
            .unwrap();
        file.write_all(&vec![1; LEN]).unwrap();
        file.write_all(&vec![2; LEN]).unwrap();
        let mut command = parse(&args("-i pipe:0 -f s16le pipe:1")).unwrap();
        command.stored = Some(Stored::new(&file).unwrap());
        std::thread::scope(|scope| {
            for byte in [1u8, 2] {
                let mut input = command.open_input().unwrap();
                scope.spawn(move || {
                    let from = u64::from(byte - 1) * LEN as u64;
                    for _ in 0..200 {
                        let mut read = Vec::new();
                        input.read_append(from, LEN, &mut read).unwrap();
                        assert!(read.len() == LEN && read.iter().all(|b| *b == byte));
                    }
                });
            }
        });
        drop(command);
        std::fs::remove_file(&path).unwrap();
    }

    fn refused(text: &str) -> Reason {
        match parse(&args(text)) {
            Err(Refusal::NotNative(n)) => n.reason,
            other => panic!("{text}: {other:?}"),
        }
    }

    #[test]
    fn transport_options_cannot_disappear_in_mp4_parsing() {
        for options in [
            "-movflags +faststart",
            "-max_muxing_queue_size 64",
            "-threads 1",
            "-map_metadata -1",
            "-bsf:v null",
            "-t 1",
        ] {
            assert!(matches!(
                parse(&args(&format!("-i in.mp4 -an -c copy {options} out.ts"))),
                Err(Refusal::NotNative(_))
            ));
        }
        for options in ["-fflags +genpts", "-threads 1", "-bsf:v h264_mp4toannexb"] {
            assert!(matches!(
                parse(&args(&format!("{options} -i in.mp4 -an -c copy out.ts"))),
                Err(Refusal::NotNative(_))
            ));
        }
        for output in ["out.ts", "-f mpegts out.bin"] {
            let command = parse(&args(&format!(
                "-i in.mp4 -an -c:v copy -bsf:v h264_mp4toannexb {output}"
            )))
            .unwrap();
            assert_eq!(command.muxer, Muxer::Mpegts);
            assert!(command.annexb_filter);
        }
        assert!(matches!(
            parse(&args("-i in.mp4 -c copy -bsf:v h264_mp4toannexb out.mp4")),
            Err(Refusal::NotNative(_))
        ));
        assert!(
            parse(&args(
                "-fflags +genpts -i in.mp4 -c copy -movflags +faststart out.mp4"
            ))
            .is_ok()
        );
    }

    #[test]
    fn unknown_thread_syntax_falls_back_and_capacity_is_decoder_specific() {
        for text in ["2*2", "invalid", "-1", "4294967296"] {
            assert!(matches!(
                parse(&args(&format!("-threads {text} -i in.mp4 -c copy out.mp4"))),
                Err(Refusal::NotNative(_))
            ));
        }
        for text in ["0", "auto", "16", "17", "32", "4294967295"] {
            let command =
                parse(&args(&format!("-threads {text} -i in.mp4 -c copy out.mp4"))).unwrap();
            if matches!(text, "0" | "auto" | "16") {
                assert!(command.decoder_threads().is_ok());
            } else {
                assert!(matches!(
                    command.decoder_threads(),
                    Err(Refusal::NotNative(_))
                ));
            }
        }
    }

    #[test]
    fn unsupported_muxer_diagnostic_includes_float_pcm() {
        assert_eq!(muxer(Some("f32le"), "out.raw").unwrap(), Muxer::F32le);
        let Err(Refusal::NotNative(refusal)) = muxer(Some("f32l"), "out.raw") else {
            panic!("unknown muxer was not refused");
        };
        assert!(
            refusal
                .message
                .split([',', ' '])
                .any(|format| format == "f32le")
        );
    }

    #[test]
    fn frame_output_options_belong_to_the_output() {
        for (output, muxer) in [
            ("out.png", Muxer::Image2),
            ("out.BMP", Muxer::Image2),
            ("out.yuv", Muxer::Rawvideo),
            ("out.y4m", Muxer::Yuv4mpeg),
        ] {
            let command = parse(&args(&format!(
                "-i in.mp4 -frames:v 3 -r 30000/1001 {output}"
            )))
            .unwrap();
            assert_eq!(command.muxer, muxer);
            assert_eq!(command.frames.limit, Some(3));
            assert_eq!(command.frames.rate, Rational::new(30000, 1001));
        }
        assert!(parse(&args("-i in.mp4 -f rawvideo -")).is_ok());
        assert!(parse(&args("-i in.mp4 -c:v png -f rawvideo -")).is_ok());
        for output in ["-", "pipe:", "pipe:1"] {
            let command =
                parse(&args(&format!("-i in.mp4 -c:v png -f image2pipe {output}"))).unwrap();
            assert_eq!(command.muxer, Muxer::Image2Pipe);
        }
        for text in [
            "-r 1 -i in.mp4 out.png",
            "-i in.mp4 -frames:v -1 out.png",
            "-i in.mp4 -r 0 out.png",
            "-i in.mp4 -r 1/0 out.png",
            "-i in.mp4 -c copy -frames:v 1 out.mp4",
            "-i in.mp4 -f image2 -",
            "-i in.mp4 -c:v png -f image2pipe out.png",
            "-i in.mp4 -c:v png -f image2pipe pipe:2",
            "-i in.mp4 -c:v png -update 0 -f image2pipe -",
        ] {
            assert!(parse(&args(text)).is_err(), "{text}");
        }
    }

    #[test]
    fn an_encoded_frame_limit_refuses_only_an_effective_copy() {
        for text in [
            "-i in.mp4 -c:v copy -c:v libx264 -frames:v 3 out.mp4",
            "-i in.mp4 -c:v:0 copy -c:v libx264 -frames:v 3 out.mp4",
        ] {
            assert_eq!(parse(&args(text)).unwrap().frames.limit, Some(3), "{text}");
        }
        for text in [
            "-i in.mp4 -c:v libx264 -c:v copy -frames:v 3 out.mp4",
            "-i in.mp4 -c:v copy -c:a aac -frames:v 3 out.mp4",
            "-i in.mp4 -c:v copy -c:v:0 libx264 -frames:v 3 out.mp4",
            "-i in.mp4 -c copy -c:v libx264 -frames:v 3 out.mp4",
        ] {
            assert!(parse(&args(text)).is_err(), "{text}");
        }
    }

    #[test]
    fn unsupported_rate_syntax_can_fall_back_but_invalid_rates_fail_usage() {
        for rate in [
            "ntsc",
            "ntsc-film",
            "pal",
            "film",
            "qntsc",
            "qpal",
            "sntsc",
            "spal",
            "1e1",
            "+1",
            "2.5/1",
            "25/1.0",
            "1e1/2",
            "1:2",
            "1+1",
        ] {
            assert!(
                matches!(
                    parse(&args(&format!("-i in.mp4 -r {rate} out.png"))),
                    Err(Refusal::NotNative(_))
                ),
                "{rate}"
            );
        }
        for rate in ["bogus", "0", "+0", "-1", "1/0", "nan", "inf"] {
            assert!(
                matches!(
                    parse(&args(&format!("-i in.mp4 -r {rate} out.png"))),
                    Err(Refusal::Usage(_))
                ),
                "{rate}"
            );
        }
    }

    #[test]
    fn help_is_coreavs_without_a_topic_and_ffmpegs_with_one() {
        for text in ["-h", "-?", "-help", "--help", "-i in.mp4 -c copy -h"] {
            assert_eq!(parse(&args(text)), Err(Refusal::Help), "{text}");
        }
        assert_eq!(
            refused("-h long"),
            Reason::Option("-h".to_owned(), Some("long".to_owned()))
        );
        assert_eq!(
            refused("--help muxer=mp4"),
            Reason::Option("--help".to_owned(), Some("muxer=mp4".to_owned()))
        );
        assert_ne!(parse(&args("-i -h -c copy out.mp4")), Err(Refusal::Help));
    }

    #[test]
    fn durations_parse_exactly() {
        assert_eq!(parse_duration("120"), Ok(q(120, 1)));
        assert_eq!(parse_duration("00:01:02.500"), Ok(q(125, 2)));
        assert_eq!(parse_duration("03:10"), Ok(q(190, 1)));
        assert_eq!(parse_duration("1:00"), Ok(q(60, 1)));
        assert_eq!(parse_duration("01:19:27"), Ok(q(4767, 1)));
        assert_eq!(parse_duration("100ms"), Ok(q(1, 10)));
        assert_eq!(parse_duration("600ms"), Ok(q(3, 5)));
        assert_eq!(parse_duration("1500us"), Ok(q(3, 2000)));
        assert_eq!(parse_duration("2.5s"), Ok(q(5, 2)));
        assert_eq!(parse_duration("-1"), Err(true));
        assert_eq!(parse_duration("00:59.5"), Ok(q(119, 2)));
        assert_eq!(parse_duration("0:5"), Ok(q(5, 1)));
        assert_eq!(parse_duration("100:00:00"), Ok(q(360_000, 1)));
        assert_eq!(parse_duration("1000000000:00:00"), Err(true));
        for bad in [
            "", "1:2:3:4", "1:234", "a", "1e3", ".5", "1:00:", "00:99", "00:60", "60:00",
            "1:00:60", "01:60:00", "00:60.5", "1.5:00", "5:", ":5",
        ] {
            assert_eq!(parse_duration(bad), Err(false), "{bad}");
        }
    }

    #[test]
    fn options_apply_to_the_next_file() {
        let c = parse(&args("-ss 60 -i in.mp4 -to 70 -c copy -y out.mp4")).unwrap();
        assert_eq!(c.input_seek, Some(q(60, 1)));
        assert_eq!(c.until, Some(q(70, 1)));
        assert_eq!(c.seek, None);
        assert_eq!(c.overwrite, Overwrite::Yes);
        assert_eq!(c.codecs, vec![(Spec::All, Codec::Copy)]);
        let c = parse(&args("-t 5 -i in.mp4 -ss 3 -c:a copy out.m4a")).unwrap();
        assert_eq!((c.input_duration, c.seek), (Some(q(5, 1)), Some(q(3, 1))));
        assert_eq!(c.muxer, Muxer::Ipod);
        assert_eq!(
            c.codecs,
            vec![(Spec::Kind(Kind2::Audio, None), Codec::Copy)]
        );
    }

    #[test]
    fn an_empty_window_fails_before_anything_else_is_read() {
        let empty = |text: &str| matches!(parse_outputs(&args(text)), Err(Refusal::Usage(m)) if m.starts_with("-to value"));
        for text in [
            "-to 0 -i in.mp4 out.y4m",
            "-i in.mp4 -ss 1 -to 1.0000009 out.y4m",
            "-ss 1:00 -to 60 -i in.mp4 out.y4m",
            "-to 2 -to 1 -ss 1 -i in.mp4 out.y4m",
            "-i in.mp4 a.mp4 -to 0 b.mp4",
            "-i in.mp4 -to 0 a.mp4 b.mp4",
            "-i a.mp4 -to 0 -i b.mp4 out.mp4",
            "-to 0 -i pipe:0 -vf scale=2:2 -c:v libx264 out.mp4",
            "-to 0 -i in.mp4",
        ] {
            assert!(empty(text), "{text}");
        }
        for text in [
            "-i in.mp4 -ss 1 -to 1.000001 out.y4m",
            "-i in.mp4 -ss 1 -to 1 -t 1 out.y4m",
            "-to 0 -to 1 -i in.mp4 out.y4m",
            "-ss 1 -i in.mp4 -to 1 out.y4m",
            "-i in.mp4 out.y4m -to 0",
            "-to 0 -i in.mp4 -h",
            "-to 0 -i in.mp4 -af volume=2 out.wav",
            "-ss -1 -to 0 -i in.mp4 out.y4m",
        ] {
            assert!(!empty(text), "{text}");
        }
    }

    #[test]
    fn the_concat_demuxer_takes_its_safe_option() {
        let demuxer = |text: &str| parse(&args(text)).unwrap().demuxer;
        let concat = |safe| Some(Demuxer::Concat { safe });
        assert_eq!(demuxer("-f concat -i l.txt -c copy o.mp4"), concat(true));
        assert_eq!(
            demuxer("-f concat -safe 0 -i l.txt -c copy o.mp4"),
            concat(false)
        );
        assert_eq!(
            demuxer("-safe 00 -f concat -i l.txt -c copy o.mp4"),
            concat(false)
        );
        assert_eq!(
            demuxer("-safe yes -f concat -i l.txt -c copy o.mp4"),
            concat(true)
        );
        for bad in [
            "-f concat -safe 2 -i l.txt -c copy o.mp4",
            "-f concat -safe -1 -i l.txt -c copy o.mp4",
            "-safe 0 -i in.mp4 -c copy o.mp4",
        ] {
            assert!(matches!(parse(&args(bad)), Err(Refusal::Usage(_))), "{bad}");
        }
    }

    #[test]
    fn maps_read_the_selector_grammar() {
        let c = parse(&args(
            "-i in.mkv -map 0 -map -0:a:2 -map 0:1 -map -0:m:language:eng -map 0:m:language -c copy out.mp4",
        ))
        .unwrap();
        let map = |remove, spec| Map {
            file: 0,
            remove,
            spec,
        };
        assert_eq!(
            c.maps,
            vec![
                map(false, Spec::All),
                map(true, Spec::Kind(Kind2::Audio, Some(2))),
                map(false, Spec::Index(1)),
                map(true, Spec::Language(Some("eng".to_owned()))),
                map(false, Spec::Language(None)),
            ]
        );
    }

    #[test]
    fn mapped_inputs_are_bounded_and_validate_file_indexes() {
        let command = parse(&args(
            "-i first.mp4 -i second.mp4 -map 1:a -map -0:a -c copy out.mp4",
        ))
        .unwrap();
        assert_eq!(command.more_inputs, ["second.mp4"]);
        assert_eq!(
            command.maps.iter().map(|map| map.file).collect::<Vec<_>>(),
            [1, 0]
        );
        assert!(matches!(
            parse(&args("-i first.mp4 -i second.mp4 -map 2:a -c copy out.mp4")),
            Err(Refusal::Usage(_))
        ));
        assert!(matches!(
            parse(&args(
                "-i first.mp4 -i https://example.invalid/second.mp4 -map 0 -c copy out.mp4"
            )),
            Err(Refusal::NotNative(_))
        ));
        let mut many = Vec::new();
        for _ in 0..=coreav_isobmff_write::MAX_REMUX_INPUTS {
            many.extend(["-i".to_owned(), "in.mp4".to_owned()]);
        }
        many.extend(["-map", "0", "-c", "copy", "out.mp4"].map(String::from));
        assert!(matches!(parse(&many), Err(Refusal::NotNative(_))));
    }

    #[test]
    fn segments_need_the_segment_muxer() {
        let c = parse(&args(
            "-i in.mp4 -c copy -map 0 -f segment -segment_time 300 -segment_format mp4 out%03d.mp4",
        ))
        .unwrap();
        assert_eq!((c.muxer, c.segment_time), (Muxer::Segment, q(300, 1)));
        assert!(matches!(
            refused("-i in.mp4 -c copy -segment_time 3 out.mp4"),
            Reason::Option(o, None) if o == "-segment_time"
        ));
        assert!(matches!(
            refused("-i in.mp4 -c copy -f segment -segment_format mpegts out%d.ts"),
            Reason::Property(_)
        ));
    }

    #[test]
    fn what_is_not_native_is_named() {
        let option = |text: &str| match refused(text) {
            Reason::Option(name, value) => (name, value),
            Reason::Property(p) => panic!("{text}: {p}"),
        };
        let named = |name: &str, value: Option<&str>| (name.to_owned(), value.map(str::to_owned));
        assert_eq!(
            option("-i in.mp4 -vf scale=2:2 out.m4a"),
            named("-vf", None)
        );
        assert_eq!(
            option("-i in.mp4 -c:v libx265 out.mp4"),
            named("-c:v", Some("libx265"))
        );
        assert_eq!(
            option("-i in.mp4 -c copy -crf 23 out.m4a"),
            named("-crf", None)
        );
        assert_eq!(
            option("-crf 23 -i in.mp4 -c:v libx264 out.mp4"),
            named("-crf", None)
        );
        assert_eq!(
            option("-i in.mp4 -c:v libx264 -fps_mode drop out.mp4"),
            named("-fps_mode", Some("drop"))
        );
        assert_eq!(
            option("-f concat -safe auto -i list.txt -c copy out.mp4"),
            named("-safe", Some("auto"))
        );
        assert_eq!(
            option("-fflags +igndts -i in.mp4 -c copy out.mp4"),
            named("-fflags", Some("+igndts"))
        );
        assert_eq!(
            option("-i in.mp4 -c copy -map_metadata 0 out.m4a"),
            named("-map_metadata", Some("0"))
        );
        assert_eq!(
            option("-i in.mp4 -c copy -movflags +frag_keyframe out.mp4"),
            named("-movflags", Some("+frag_keyframe"))
        );
        assert_eq!(
            option("-i in.mp4 -c copy -copyts out.mp4"),
            named("-copyts", None)
        );
        assert_eq!(
            option("-i in.mp4 -filter:v x out.m4a"),
            named("-filter:v", None)
        );
        assert_eq!(
            option("-i in.mp4 -c copy -f unsupported-test-muxer out.unsupported"),
            named("-f", Some("unsupported-test-muxer"))
        );
        for text in [
            "-i in.mp4 -c copy out.unsupported",
            "-i in.mp4 -ss 1 -i b.mp4 -c copy out.mp4",
            "-i - -c copy out.mp4",
            "-i in.mp4 -c copy -",
            "-i https://example.com/a.mp4 -c copy out.mp4",
            "-i in.mp4 -c copy -map 0:p:1 out.mp4",
            "-i in.mp4 -c copy -map 0:a? out.mp4",
            "-i in.mp4 -map 0:m:title:x -c copy out.mp4",
            "-i in.mp4 -c copy out.mp4 -an",
            "-ss -1 -i in.mp4 -c copy out.mp4",
        ] {
            assert!(matches!(refused(text), Reason::Property(_)), "{text}");
        }
    }

    #[test]
    fn names_with_a_colon_in_their_first_component_are_not_paths() {
        for name in [
            "file:in.mp4",
            "pipe:1",
            "https://e.com/a.mp4",
            "crypto+file:a",
            "subfile,,start,0,end,99999,,:in.mp4",
            ":in.mp4",
            ":x",
            "a,b:c",
            "a:b/c.mp4",
            "C:in.mp4",
        ] {
            assert!(!local(name, false), "{name}");
            assert!(!local(name, true), "{name}");
        }
        for name in [
            "in.mp4",
            "dir/a:b.mp4",
            "./file:in.mp4",
            "./a:b.mp4",
            "/a:b.mp4",
        ] {
            assert!(local(name, false), "{name}");
            assert!(local(name, true), "{name}");
        }
        for name in [r"C:\in.mp4", "C:/in.mp4", r"dir\a:b.mp4"] {
            assert!(local(name, true), "{name}");
            assert!(!local(name, false), "{name}");
        }
        assert!(matches!(
            refused("-i in.mp4 -c copy pipe:1"),
            Reason::Property(_)
        ));
        let command = parse(&args("-i file:in.mp4 -c copy file:out.mp4")).unwrap();
        assert_eq!(command.input, "in.mp4");
        assert_eq!(command.output, "out.mp4");
    }

    #[test]
    fn libx264_commands_keep_their_encoder_options() {
        let c = parse(&args(
            "-noautorotate -i in.mp4 -c copy -c:v libx264 -crf 19 -preset slow -preset fast -b:v 1M \
             -profile:v main -level 3 -level:v 4.1 \
             -g 10 -g 48 -vf scale=-2:360 -s 640x360 -pix_fmt yuv420p -threads 2 -vsync 0 out.mp4",
        ))
        .unwrap();
        assert!(c.noautorotate);
        assert_eq!(
            c.codecs,
            vec![
                (Spec::All, Codec::Copy),
                (Spec::Kind(Kind2::Video, None), Codec::Libx264)
            ]
        );
        let text = |s: &str| Some(s.to_owned());
        assert_eq!(
            c.encoding,
            Encoding {
                crf: text("19"),
                bitrate: text("1M"),
                preset: text("fast"),
                gop: text("48"),
                profile: text("main"),
                level: text("4.1"),
                threads: text("2"),
                filter: text("scale=-2:360"),
                size: text("640x360"),
                pixel_format: text("yuv420p"),
                mode: FrameMode::Passthrough,
                exact_rate: false,
                audio_bitrate: None,
                audio_quality: None,
                opus: Vec::new(),
                video_quality: false,
            }
        );
    }

    #[test]
    fn mp4_video_options_reach_effective_codec_selection() {
        for line in [
            "-i in.mp4 -vf crop=2:2:0:0 out.mp4",
            "-i in.mp4 -c copy -crf 23 out.mp4",
            "-i in.mp4 -c:a copy -s 32x24 out.mp4",
        ] {
            assert!(parse(&args(line)).is_ok(), "{line}");
        }
        for line in [
            "-i in.mp4 -vf scale=32:24 out.mp4",
            "-i in.mp4 -filter:v scale=32:24 out.mp4",
            "-i in.mp4 -b:v 100k out.mp4",
        ] {
            assert!(
                matches!(parse(&args(line)), Err(Refusal::NotNative(_))),
                "{line}"
            );
        }
    }

    #[test]
    fn libopus_and_its_bit_rate() {
        let c = parse(&args(
            "-i in.mkv -c:v libx264 -c:a libopus -b:a 128k out.mp4",
        ))
        .unwrap();
        assert_eq!(
            c.codecs,
            vec![
                (Spec::Kind(Kind2::Video, None), Codec::Libx264),
                (
                    Spec::Kind(Kind2::Audio, None),
                    Codec::Audio(AudioEncoder::Libopus)
                )
            ]
        );
        assert_eq!(c.encoding.audio_bitrate.as_deref(), Some("128k"));
        let c = parse(&args("-i in.mkv -c:v libx264 -b:a 128k out.mp4")).unwrap();
        assert_eq!(c.encoding.audio_bitrate.as_deref(), Some("128k"));
    }

    #[test]
    fn aac_and_its_bit_rate() {
        let c = parse(&args("-i in.mkv -c:a aac -ar 44100 -ac 1 out.mp4")).unwrap();
        assert_eq!(c.sample_rate, Some(44_100));
        assert_eq!(c.channels, Some(1));
        for line in [
            "-i in.mkv -c:v libx264 -c:a aac -b:a 96k out.mp4",
            "-i in.mkv -c:v libx264 -acodec aac -b:a 96k out.mp4",
        ] {
            let c = parse(&args(line)).unwrap();
            assert_eq!(
                c.codecs,
                vec![
                    (Spec::Kind(Kind2::Video, None), Codec::Libx264),
                    (
                        Spec::Kind(Kind2::Audio, None),
                        Codec::Audio(AudioEncoder::Aac)
                    )
                ],
                "{line}"
            );
            assert_eq!(c.encoding.audio_bitrate.as_deref(), Some("96k"), "{line}");
        }
        let option = |text: &str| match refused(text) {
            Reason::Option(name, value) => (name, value),
            Reason::Property(p) => panic!("{text}: {p}"),
        };
        let named = |name: &str, value: Option<&str>| (name.to_owned(), value.map(str::to_owned));
        for (extra, name, value) in [
            ("-profile:a aac_low", "-profile:a", None),
            ("-aac_coder twoloop", "-aac_coder", None),
            ("-q:a 2", "-q:a", None),
            ("-q 2", "-q", None),
            ("-vbr 3", "-vbr", None),
            ("-af volume=2", "-af", None),
            ("-strict 1", "-strict", Some("1")),
            ("-c:a libfdk_aac", "-c:a", Some("libfdk_aac")),
            ("-c:a aac_at", "-c:a", Some("aac_at")),
        ] {
            let line = format!("-i in.mkv -c:v libx264 -c:a aac {extra} out.mp4");
            assert_eq!(option(&line), named(name, value), "{line}");
        }
    }

    #[test]
    fn pcm_in_mp4_requires_s16() {
        for line in [
            "-i in.mp4 -ac 1 -ar 48000 -c:a pcm_s16le -vn out.mp4",
            "-i in.mp4 -c:a pcm_s16le -vn -f mp4 out.bin",
            "-i in.mp4 -ac 1 -ar 48000 -c:a pcm_s16le out.mp4",
            "-i in.mp4 -c:a pcm_s16le -f mp4 out.bin",
            "-i in.mp4 -c:a pcm_s16le -movflags +faststart out.mp4",
        ] {
            let command = parse(&args(line)).unwrap();
            assert_eq!(command.muxer, Muxer::Mp4);
            assert_eq!(command.no_video, line.contains("-vn"), "{line}");
        }
        for line in [
            "-i in.mp4 -c:a pcm_f32le out.mp4",
            "-i in.mp4 -c:a pcm_s16le out.mkv",
            "-i in.mp4 -c:a pcm_f32le -vn out.mp4",
            "-i in.mp4 -c:a pcm_s16le -vn out.mkv",
            "-i in.mp4 -c:a pcm_s16le -vn out.m4a",
        ] {
            assert_eq!(
                refused(line),
                Reason::Property("PCM encoding to an unsupported container"),
                "{line}"
            );
        }
        for format in ["avi", "wav", "s16le", "f32le", "flac"] {
            let line = format!("-i in.mp4 -c:a pcm_s16le -f {format} out.bin");
            assert!(parse(&args(&line)).is_ok(), "{line}");
        }
        assert_eq!(
            refused("-i in.mp4 -c:a pcm_s16le -vn out.ts"),
            Reason::Option("-vn".to_owned(), None)
        );
        for (option, value) in [("-ar", "48000"), ("-ac", "1")] {
            for codec in ["copy", "aac"] {
                let line = format!("-i in.mp4 -c:a {codec} -vn {option} {value} out.mp4");
                let command = parse(&args(&line)).unwrap();
                assert_eq!(command.sample_rate, (option == "-ar").then_some(48_000));
                assert_eq!(command.channels, (option == "-ac").then_some(1));
            }
        }
        assert!(parse(&args("-i in.mp4 -c copy -movflags +faststart out.mp4")).is_ok());
        assert_eq!(
            refused("-i in.mp4 -c:a pcm_s16le -vn -movflags +faststart out.mp4"),
            Reason::Option("-movflags".to_owned(), None)
        );
    }

    #[test]
    fn malformed_commands_are_usage_errors() {
        for text in [
            "-i in.mp4",
            "-c copy out.mp4",
            "-i in.mp4 -ss 1:2:3:4 -c copy out.mp4",
            "-i in.mp4 -map 1 -c copy out.mp4",
            "-i in.mp4 -c",
            "-v loud -i in.mp4 -c copy out.mp4",
        ] {
            assert!(
                matches!(parse(&args(text)), Err(Refusal::Usage(_))),
                "{text}"
            );
        }
    }
}
