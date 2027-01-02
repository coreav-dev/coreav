//! The whole transcode (`docs/design/transcode.md`, "Pipeline"): the video
//! stream `coreav thumbnail` decodes, decoded through the decode boundary
//! with the caller's backends, its presented frames encoded by the encoder
//! program, and the source remuxed to MP4 with that stream's samples
//! replaced by the encoder's.
//!
//! One thread (the caller's) demuxes, sends packets, receives frames and
//! resizes them; it sends the next packet only after it has handed every
//! frame the decoder has ready to the encoder's queue, so packets in flight
//! stay near the decoder's reorder depth. The encoder's output is read on
//! its reader thread ([`crate::encoder`]) into the Annex B reader
//! ([`crate::annexb`]), whose pictures go to a spool file next to the
//! output in decode order; the spool file is removed on success and on
//! failure. Once the encoder has finished, the pictures' presentation
//! indices give the samples' times ([`crate::timing`]), and the MP4 writer
//! (`coreav_isobmff_write::remux_mp4_replacing`, `remux_matroska_replacing`)
//! writes the output with the source's audio copied.
//!
//! One deadline covers the whole transcode: the decoder's
//! `Limits::timeout` is set to what is left of it when the decoder opens,
//! the encoder is killed at it, and the main thread checks it between
//! packets.

use std::collections::{BTreeMap, BTreeSet, HashSet, VecDeque};
use std::fmt;
use std::fs::File;
use std::io::{BufWriter, Write};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use coreav_decode::{Backend, BackendKind, Codec, DecoderInfo, ErrorKind, Packet, Policy, Skipped};
use coreav_frame::{
    Chroma, ChromaSiting, ColorInfo, Filter, Frame, FrameError, Orientation, Picture, PixelFormat,
    Pixels, Rect,
};
use coreav_isobmff::{BufferedSource, FileSource, Rational, Source};
use coreav_isobmff_write::mkv_output::SourceMetadata;
use coreav_isobmff_write::mux::{Nclx, avc1_sample_entry};
use coreav_isobmff_write::{
    AudioReplacement, ExtractError, FrameClock, MatroskaRemuxError, MatroskaRemuxOptions,
    MatroskaRemuxSummary, Metadata, OnUnsupported, OwnEnd, RemuxOptions, RemuxSummary, Replacement,
    ReplacementSample, Replacements, Rotation, remux_matroska_replacing, remux_mp4_replacing,
};
use coreav_thumbnail::{
    Container, FirstColors, Given, StatedColors, Tags, ThumbnailOptions, VideoStream,
};
use coreav_worker::ExecLauncher;

use crate::aac::AacAudio;
use crate::annexb::{self, AnnexBReader};
use crate::audio::{
    AudioEnd, AudioPlacement, AudioRange, AudioSummary, Encode, EncodedAudio, OpusAudio,
};
use crate::encoder::{
    Encoder, EncoderChoice, EncoderLimits, EncoderProgram, EncoderSettings, FrameRate, PixelShape,
    RateControl, Sink, Timing, find_encoder, min_keyint,
};
use crate::mp3::Mp3Audio;
use crate::pcm::PcmAudio;
use crate::progress::{TimeLimit, followed};
use crate::scale::Scale;
use crate::timing;

mod in_order;
mod raw_input;
pub use in_order::{Frames, Idle};
pub use raw_input::{RawFrames, RawSummary, RawVideo, encode_raw};

#[cfg(feature = "svt-av1")]
mod av1_input;
#[cfg(feature = "svt-av1")]
pub use av1_input::{
    Av1Encoding, Av1Options, Av1Summary, Av1Transcode, Av1VideoSummary, CommonOptions,
};

/// The largest spool file: 64 GiB (`docs/design/transcode.md`, "Limits").
pub const MAX_SPOOL_BYTES: u64 = 64 << 30;

/// The default `--timeout`: an hour of wall clock for the whole transcode.
pub const DEFAULT_TIMEOUT: Duration = Duration::from_secs(3600);

/// Packets sent ahead of the frames received before the transcode waits
/// for the decoder (`docs/design/transcode.md`, "Pacing"), how long it
/// waits without any frame before it counts every packet sent as one that
/// gave none, and how often it looks.
const PACE_PACKETS: usize = 64;
const PACE_STALL: Duration = Duration::from_secs(5);
const PACE_POLL: Duration = Duration::from_millis(1);

/// The encoder's address space: frames of the output size that the budget
/// holds, beyond a fixed part, per encoder thread and for the lookahead
/// (`docs/design/transcode.md`, "Limits").
const ENCODER_FRAMES: u64 = 128;
const ENCODER_FRAMES_PER_THREAD: u64 = 16;
const ENCODER_FIXED_BYTES: u64 = 1 << 30;
/// Most packets decoded before the first frame a seek keeps. FFmpeg starts
/// at any keyframe, so it is far faster on a file without closer pictures
/// that decoding can start at.
const MAX_PREROLL: usize = 3_000;
/// Most pictures decoded before a picture and shown after it, in every codec
/// [`times_in_decode_order`] names (H.264 A.3.1, `max_num_reorder_frames`).
const MAX_REORDERED: usize = 16;
/// The largest packet, and how much of its start, read for the header of its
/// first slice ([`shown_in_order`]).
const MAX_HEADED_PACKET: u64 = 16 << 20;
const MAX_HEADER: usize = 64 << 10;
/// The encoder's address space is at most this many times the decode
/// budget, and at most half the host's memory.
const ENCODER_BUDGET_TIMES: u64 = 4;

/// What happens to the source's audio.
#[derive(Clone, Debug, Default, PartialEq)]
pub enum AudioMode {
    /// Every stream MP4 can carry is stream-copied, as `coreav remux`
    /// copies it; the others are dropped and listed.
    #[default]
    Copy,
    /// Only the video stream is written.
    None,
    /// These source streams (indices among all of the source's streams)
    /// are stream-copied beside the video, as `coreav remux --streams`
    /// copies them: the streams an `ffmpeg` command line selects.
    Streams(Vec<usize>),
    /// One audio stream is encoded to Opus (`docs/design/transcode.md`,
    /// "Opus audio"); the others are dropped and listed.
    Opus(OpusAudio),
    /// One audio stream is encoded to AAC-LC by the `ffmpeg` program's
    /// `aac` encoder (`docs/design/transcode.md`, "AAC audio"); the
    /// others are dropped and listed.
    Aac(AacAudio),
    /// One audio stream is encoded to MP3 by the `ffmpeg` program's
    /// `libmp3lame` encoder (`docs/design/transcode.md`, "MP3 audio"), into
    /// MP4 output only; the others are dropped and listed.
    Mp3(Mp3Audio),
    /// One audio stream, decoded by the caller, is stored as 16-bit PCM
    /// (`docs/design/transcode.md`, "PCM in MP4"), into MP4 output only; the
    /// others are dropped and listed.
    Pcm(PcmAudio),
}

/// The source's container, as the caller detected it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SourceKind {
    /// MP4, MOV and other ISO base media files.
    Mp4,
    /// Matroska and WebM.
    Matroska,
}

/// Where an MP4 output starts in its source, in seconds from the source's
/// start, as `ffmpeg -ss` starts an encode.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum OutputStart {
    /// `-ss` before `-i`. FFmpeg moves the source's times by this one,
    /// rounded to the nearest tick of the video's time base.
    Input(Rational),
    /// `-ss` after `-i`. FFmpeg times the frames from exactly this time.
    Output(Rational),
}

impl OutputStart {
    fn seconds(self) -> Rational {
        let (Self::Input(seconds) | Self::Output(seconds)) = self;
        seconds
    }
}

/// Where an MP4 output ends before its source does, as `ffmpeg`'s output
/// options end it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum OutputLimit {
    /// `-frames:v N`: the first N presented video frames. FFmpeg closes the
    /// output where the video ends, so the encoded audio ends at its own end
    /// when that comes by the end of the last video frame, and otherwise
    /// with the last whole encoder frame that ends by it.
    Frames(u64),
    /// `-t D`, D seconds above zero: the video frames that start before D
    /// rounded to the nearest tick of the video's time base, and the first
    /// D seconds of audio, rounded to the nearest sample.
    Duration(Rational),
    /// `-t D` before `-i`: as [`OutputLimit::Duration`], but the video
    /// frames that start before D from the start of the first one kept.
    InputDuration(Rational),
}

/// The place of each frame in an output of a constant rate.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Numbered {
    /// The output's rate.
    pub rate: FrameRate,
    /// The source's time at which the output starts, in whole microseconds.
    pub origin_us: i64,
    /// For each packet of the video stream, in decode order, the place of its
    /// frame; `None` leaves it out.
    pub frames: Vec<Option<Place>>,
}

/// When a frame is shown, in frames at [`Numbered::rate`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Place {
    /// From time 0 to its start. No two frames have the same.
    pub number: u32,
    /// How long it lasts when no frame follows, at least 1.
    pub lasts: u32,
    /// How often it is written, at least 1: again for each number that
    /// follows.
    pub times: u32,
}

/// Gives the frames of `video` the times that `numbered` places them at, and
/// says which are written more than once.
fn place(
    video: &mut VideoStream,
    numbered: &Numbered,
) -> Result<std::collections::HashMap<i64, u32>, Error> {
    let FrameRate { num, den } = numbered.rate;
    let time_base = Rational::new(1, u64::from(num)).filter(|_| den > 0);
    video.time_base = time_base.ok_or_else(|| unsupported("frame numbers without a frame rate"))?;
    if numbered.frames.len() != video.packets.len() {
        return Err(unsupported("frame numbers of another video stream"));
    }
    let mut repeats = std::collections::HashMap::new();
    let mut left_out = 0_i64;
    for (packet, place) in video.packets.iter_mut().zip(&numbered.frames) {
        packet.presented = place.is_some();
        packet.dts = None;
        packet.duration = place.map(|place| u64::from(place.lasts) * u64::from(den));
        packet.pts = match place {
            Some(place) => i64::from(place.number)
                .checked_mul(i64::from(den))
                .ok_or_else(|| unsupported("frame numbers whose times overflow"))?,
            // A time that no frame of the output has.
            None => {
                left_out -= 1;
                left_out
            }
        };
        if let Some(place) = place.filter(|place| place.times > 1) {
            repeats.insert(packet.pts, place.times);
        }
    }
    Ok(repeats)
}

/// What [`transcode`] does.
#[derive(Clone, Debug)]
pub struct TranscodeOptions {
    /// Prefer native H.264 only within its supported envelope.
    #[cfg(feature = "h264-native")]
    pub native_h264: Option<crate::native_h264::NativeH264>,
    /// Matroska/WebM output instead of the default MP4 output.
    pub matroska_output: Option<coreav_mkv::DocType>,
    /// What Matroska/WebM output, or MP4 output of a Matroska source, keeps of
    /// the source beside its streams, or nothing.
    pub source_metadata: Option<Arc<SourceMetadata>>,
    /// FLV output with these tags of the source, instead of the default MP4
    /// output. Only from an MP4 source without a start or limit, with H.264
    /// video from an encoder program and no audio or AAC audio.
    pub flv_output: Option<Vec<(String, String)>>,
    /// The encoder's rate control: CRF 23 by default.
    pub rate: RateControl,
    /// One of x264's presets ([`crate::encoder::PRESETS`]): `medium` by
    /// default.
    pub preset: String,
    /// The encoder's maximum GOP length, 1 to
    /// [`crate::encoder::MAX_KEYINT`]; `None` for x264's own, 250. The
    /// native H.264 encoder takes its own IDR interval, which this must equal
    /// when both are given.
    pub keyint: Option<u32>,
    /// The profile and level of the H.264 stream.
    pub constraints: crate::encoder::Constraints,
    /// The output size; `None` for the first frame's.
    pub scale: Option<Scale>,
    /// A literal even crop of fixed-size planar 8-bit 4:2:0 frames, without scaling.
    pub crop: Option<Rect>,
    /// What the output states of the rotation in the source's container. With
    /// [`Rotation::Applied`], for H.264 output only, the pictures are encoded
    /// turned and mirrored as the container shows them. Those shown at an angle
    /// that isn't a quarter turn are encoded as stored.
    pub rotation: Rotation,
    /// The size asked for without a scaler. Where the container states it for
    /// an H.264 source, the frames are cut to it ([`VideoStream::cut`]).
    pub asked_size: Option<(u32, u32)>,
    /// The pixel format the encoder must be given (`-pix_fmt` of
    /// `coreav ffmpeg`); frames go to the encoder unconverted, so a source
    /// decoded to another format is refused before the encoder starts.
    /// `None` for the decoded format.
    pub pixel_format: Option<PixelFormat>,
    /// The size that the source's frames must decode to; a source of another
    /// size is refused before the encoder starts. Frames that
    /// [`Self::rotation`] turns or mirrors are resized to it instead. `None`
    /// for any size.
    pub frame_size: Option<(u32, u32)>,
    /// Refuse a stream whose frame size changes instead of resizing its
    /// frames to the first one's (`coreav ffmpeg`: FFmpeg resizes them with
    /// its own scaler).
    pub one_size: bool,
    /// The source's audio.
    pub audio: AudioMode,
    /// Use the FFmpeg-compatible terminal AAC delta in MP4 output.
    /// The default retains complete frame durations and native transcode bytes.
    pub aac_mp4_tail: bool,
    /// Optional metadata bitrate for MP4-sourced copied AAC, MP3 and Opus.
    /// `None` preserves metadata rather than normalizing from the source clock.
    pub copied_audio_bit_rate: Option<coreav_isobmff_write::CopiedAudioBitRate>,
    /// The cover pictures of an MP4 source to leave out, as
    /// `RemuxOptions::left_out_covers` names them; the others are copied
    /// with the movie's metadata.
    pub left_out_covers: Vec<u64>,
    /// As `RemuxOptions::enable_first_tracks`, for MP4 output from an MP4
    /// source, and `MatroskaRemuxOptions::enable_default_tracks` from a
    /// Matroska source.
    pub enable_first_tracks: bool,
    /// The chapters of MP4 output, on its timeline.
    pub chapters: coreav_isobmff_write::Chapters,
    /// As `RemuxOptions::ffmpeg_brands`, for MP4 output.
    pub ffmpeg_brands: bool,
    /// Which encoder program.
    pub encoder: EncoderChoice,
    /// The `x264` program (`--x264`); else `COREAV_X264`, else `PATH`.
    pub x264: Option<PathBuf>,
    /// The `ffmpeg` program (`--ffmpeg`); else `COREAV_FFMPEG`, else
    /// `PATH`: the video encoder with [`EncoderChoice::Ffmpeg`], and the
    /// AAC encoder with [`AudioMode::Aac`].
    pub ffmpeg: Option<PathBuf>,
    /// Encoder threads; `None` for the encoder's own choice.
    pub threads: Option<u32>,
    /// The frame rate FFmpeg finds for each source stream (`ffprobe`'s
    /// `r_frame_rate`), by stream index. FFmpeg tells libx264 the video
    /// stream's, which sets x264's minimum GOP length; the encoder is given
    /// that length ([`crate::encoder::min_keyint`]). A stream absent from
    /// the list keeps the encoder's own choice.
    pub frame_rates: Vec<(usize, FrameRate)>,
    /// Times the video's frames at a constant rate instead of their own
    /// times, for H.264 output from a Matroska source. It then says which
    /// frames [`Self::start`] and [`Self::limit`] keep.
    pub numbered: Option<Numbered>,
    /// The packet that FFmpeg starts to decode at for the same output, whose
    /// matrix and range every frame of H.264 output gets: 0 but for a seek
    /// before the input.
    pub first_decoded: usize,
    /// The packets from whose frames on [`OutputLimit::InputDuration`] counts
    /// anew.
    pub limits_anew: BTreeSet<usize>,
    /// The source's time at which the output starts where the frames keep
    /// their own times, in whole microseconds and not below 0: 0 for the
    /// source's own timeline. It must not be later than the first video
    /// frame, which stays at 0 then while the audio keeps moving.
    pub origin_us: i64,
    /// Where the encoded audio of an MP4 source starts in the whole output: it
    /// then starts late, as [`AudioPlacement::Late`] says. `None` encodes
    /// silence up to it.
    pub audio_start: Option<Duration>,
    /// Wall clock for the whole transcode, without [`Self::time`].
    pub timeout: Duration,
    /// When the transcode ends, in place of [`Self::timeout`]: it may share a
    /// clock with other work on the same output.
    pub time: Option<TimeLimit>,
    /// Which codecs may be decoded, by which backends.
    pub policy: Policy,
    /// Limits of the MP4/MOV parser and the MP4 writer.
    pub isobmff_limits: coreav_isobmff::Limits,
    /// Limits of the Matroska parser.
    pub matroska_limits: coreav_mkv::Limits,
    /// Decode limits; `timeout` is replaced by what is left of
    /// [`TranscodeOptions::timeout`], and `max_memory_bytes` also sets the
    /// encoder's address-space budget ([`encoder_memory`]).
    /// `max_decoded_bytes` is raised to the stream's packets times a frame
    /// of its declared size where that is larger ([`decoded_bytes_cap`]).
    pub decode_limits: coreav_decode::Limits,
    /// The largest spool file.
    pub max_spool_bytes: u64,
    /// Where the output starts; `None` for the source's start. Only where
    /// [`Self::limit`] is taken, and not for reordered video without
    /// presentation times, whose packets do not say which frames start
    /// before it.
    pub start: Option<OutputStart>,
    /// Where the output ends, from its start; `None` for the source's end.
    /// Only MP4 output from an MP4 source, with H.264 video and no audio or
    /// AAC audio.
    pub limit: Option<OutputLimit>,
}

impl TranscodeOptions {
    fn time_limit(&self) -> Result<TimeLimit, Error> {
        if let Some(time) = &self.time {
            return Ok(time.clone());
        }
        Instant::now()
            .checked_add(self.timeout)
            .map(TimeLimit::Deadline)
            .ok_or_else(|| unsupported("timeout out of range"))
    }

    /// The rate FFmpeg tells libx264 for the source stream at `index`.
    fn rate_of(&self, index: usize) -> Option<FrameRate> {
        let mut rates = self.frame_rates.iter();
        let listed = rates.find_map(|(i, rate)| (*i == index).then_some(*rate));
        (self.numbered.as_ref())
            .map(|numbered| numbered.rate)
            .or(listed)
    }
}

impl Default for TranscodeOptions {
    fn default() -> Self {
        Self {
            #[cfg(feature = "h264-native")]
            native_h264: None,
            matroska_output: None,
            source_metadata: None,
            flv_output: None,
            rate: RateControl::Crf(23.0),
            preset: "medium".into(),
            keyint: None,
            constraints: crate::encoder::Constraints::default(),
            scale: None,
            crop: None,
            rotation: Rotation::Follow,
            asked_size: None,
            pixel_format: None,
            frame_size: None,
            one_size: false,
            audio: AudioMode::Copy,
            aac_mp4_tail: false,
            copied_audio_bit_rate: None,
            left_out_covers: Vec::new(),
            enable_first_tracks: false,
            chapters: coreav_isobmff_write::Chapters::default(),
            ffmpeg_brands: false,
            encoder: EncoderChoice::Auto,
            x264: None,
            ffmpeg: None,
            threads: None,
            frame_rates: Vec::new(),
            numbered: None,
            first_decoded: 0,
            limits_anew: BTreeSet::new(),
            origin_us: 0,
            audio_start: None,
            timeout: DEFAULT_TIMEOUT,
            time: None,
            policy: Policy::default(),
            isobmff_limits: coreav_isobmff::Limits::default(),
            matroska_limits: coreav_mkv::Limits::default(),
            decode_limits: coreav_decode::Limits::default(),
            max_spool_bytes: MAX_SPOOL_BYTES,
            start: None,
            limit: None,
        }
    }
}

/// The encoded video stream.
#[derive(Clone, Debug)]
pub struct VideoSummary {
    /// The source stream's position among all of its streams; the output
    /// keeps its place.
    pub stream_index: usize,
    /// The source stream's codec.
    pub codec: Codec,
    /// Frames encoded: every frame the source presents, less the dropped.
    pub frames: u64,
    /// Frames dropped because their timestamp was below the one before
    /// (or they had none), or repeated it with no tick left before the
    /// next timestamp; other repeats are kept, moved one tick after the
    /// frame before (`docs/design/transcode.md`, "Which frames").
    pub dropped_frames: u64,
    /// Frames decoded that the source does not present (an edit list's
    /// leading frames), not encoded.
    pub not_presented: u64,
    /// The decoder that ran.
    pub decoder: DecoderInfo,
    /// Backends tried before it.
    pub skipped: Vec<Skipped>,
    /// The encoder program: `x264` or `ffmpeg`.
    pub encoder: &'static str,
    /// The output's width and height.
    pub width: u32,
    /// The output's height.
    pub height: u32,
    /// The output's sample aspect ratio, including declared unscaled 1:1.
    pub sample_aspect: Option<(u32, u32)>,
    /// The presented frames' average rate, snapped to a common rate, for
    /// information: the encoder is given every frame's own time.
    pub frame_rate: FrameRate,
}

/// What the MP4 writer wrote.
#[derive(Clone, Debug)]
pub enum Remuxed {
    /// Encoded packets written as FLV.
    Flv(coreav_isobmff_write::flv_output::Summary),
    /// Encoded and copied packets written as Matroska.
    OutputMatroska(coreav_isobmff_write::mkv_output::OutputSummary),
    /// From an MP4 or MOV source.
    Mp4(RemuxSummary),
    /// From a Matroska or WebM source.
    Matroska(MatroskaRemuxSummary),
}

/// What [`transcode`] wrote.
#[derive(Clone, Debug)]
pub struct Summary {
    /// The video stream.
    pub video: VideoSummary,
    /// The audio stream encoded, with [`AudioMode::Opus`],
    /// [`AudioMode::Aac`], [`AudioMode::Mp3`] or [`AudioMode::Pcm`].
    pub audio: Option<AudioSummary>,
    /// The streams written and dropped.
    pub remux: Remuxed,
}

/// Why a transcode failed. Nothing is left behind: the spool file is
/// removed, and the caller discards what was written to its output.
#[derive(Debug)]
pub enum Error {
    /// Native encoding cannot preserve the requested properties; no output is published.
    NativeIneligible(&'static str),
    /// The MP4/MOV parser rejected the source or could not read it.
    Isobmff(coreav_isobmff::Error),
    /// The Matroska parser rejected the source or could not read it.
    Matroska(coreav_mkv::Error),
    /// The video stream is not valid for its codec's specification: the
    /// rule broken (`coreav_thumbnail::Error::Invalid`).
    Invalid(&'static str),
    /// Decoding failed, no backend could decode the stream, or the
    /// deadline passed while decoding.
    Decode(coreav_decode::Error),
    /// The encoder program failed, was killed at the deadline, or wrote a
    /// stream that is not one picture for each frame sent.
    Encode(coreav_decode::Error),
    /// The source cannot be transcoded as asked, by design: a refusal of
    /// the input side only (a pixel format, an edit list, a size the
    /// encoder does not take, no encoder program), found before the
    /// encoder starts. Failures of the encoder, the Annex B reader and the
    /// MP4 writer are never this (`docs/design/transcode.md`).
    Unsupported(String),
    /// The MP4 writer failed on an MP4/MOV source (after the encode: a
    /// failure of the writer, whatever error it gives).
    Remux(ExtractError),
    /// The MP4 writer failed on a Matroska/WebM source.
    MatroskaRemux(MatroskaRemuxError),
    /// The spool file could not be created, written or read.
    Spool(std::io::ErrorKind),
    /// The audio stream to encode could not be decoded, or the source
    /// could not be read for it (`coreav-audio`'s error).
    Audio(coreav_audio::Error),
    /// The audio stream to encode, or the part of it asked for, has no
    /// samples.
    NoAudioSamples,
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::NativeIneligible(what) => write!(f, "native H.264 is ineligible: {what}"),
            Self::Isobmff(e) => write!(f, "{e}"),
            Self::Matroska(e) => write!(f, "{e}"),
            Self::Invalid(what) => write!(f, "invalid structure: {what}"),
            Self::Decode(e) => write!(f, "decoding: {}", e.message),
            Self::Encode(e) => write!(f, "encoding: {}", e.message),
            Self::Unsupported(what) => write!(f, "unsupported: {what}"),
            Self::Remux(e) => write!(f, "{e}"),
            Self::MatroskaRemux(e) => write!(f, "{e}"),
            Self::Spool(kind) => write!(f, "spool file: {kind}"),
            Self::Audio(e) => write!(f, "the audio stream: {e}"),
            Self::NoAudioSamples => write!(f, "unsupported: the audio stream has no samples"),
        }
    }
}

impl std::error::Error for Error {}

fn native_matroska_error(error: coreav_mkv::Error) -> Error {
    match error {
        coreav_mkv::Error::Unsupported { .. } => {
            Error::NativeIneligible("the native Matroska cadence or track cannot be represented")
        }
        error => Error::Matroska(error),
    }
}

impl From<coreav_thumbnail::Error> for Error {
    fn from(e: coreav_thumbnail::Error) -> Self {
        use coreav_thumbnail::Error as T;
        match e {
            T::Isobmff(e) => Self::Isobmff(e),
            T::Matroska(e) => Self::Matroska(e),
            T::Invalid(what) => Self::Invalid(what),
            T::Decode(e) => Self::Decode(e),
            T::Frame(e) => Self::Unsupported(e.to_string()),
            T::NoVideo => Self::Unsupported("no video stream".into()),
            T::TimeOutOfRange => Self::Unsupported("no presented frame".into()),
            T::Unsupported(what) | T::Encode(what) => Self::Unsupported(what),
        }
    }
}

fn unsupported(what: impl Into<String>) -> Error {
    Error::Unsupported(what.into())
}

fn timed_out(time: &TimeLimit) -> Error {
    Error::Decode(time.error())
}

/// Transcodes `source` (`docs/design/transcode.md`): its video stream to
/// H.264 by the encoder program, written with the source's other streams
/// as MP4 to `out`.
///
/// `kind` is the source's container. `backends` decode the video (the
/// policy's order chooses among them); `launcher` runs the encoder under
/// the sandbox's limits (`None`: run directly, for tests). The spool file
/// is created next to `output`, the path the caller writes `out` to (or
/// will rename it to), and removed before this returns.
pub fn transcode<S: Source, W: Write>(
    source: S,
    kind: SourceKind,
    options: &TranscodeOptions,
    backends: &[&dyn Backend],
    launcher: Option<&ExecLauncher>,
    output: &Path,
    out: W,
) -> Result<Summary, Error> {
    let time = options.time_limit()?;
    execute(
        source,
        kind,
        Job {
            options,
            launcher,
            time,
            video: VideoMode::H264,
        },
        backends,
        output,
        out,
    )?
    .legacy()
}

struct Job<'a> {
    options: &'a TranscodeOptions,
    launcher: Option<&'a ExecLauncher>,
    time: TimeLimit,
    video: VideoMode,
}

enum VideoMode {
    H264,
    #[cfg(feature = "svt-av1")]
    Av1(av1_input::Runtime),
}

enum PreparedVideo {
    H264 {
        presented: Presented,
        frame_rate: FrameRate,
        program: H264Program,
    },
    #[cfg(feature = "svt-av1")]
    Av1(av1_input::Plan),
}

enum H264Program {
    External(EncoderProgram),
    #[cfg(feature = "h264-native")]
    Native(crate::native_h264::NativeH264),
}

impl H264Program {
    fn name(&self) -> &'static str {
        match self {
            Self::External(program) => program.name(),
            #[cfg(feature = "h264-native")]
            Self::Native(_) => "coreav-h264",
        }
    }
}

struct CompletedJob {
    video: CompletedVideo,
    stream_index: usize,
    source_codec: Codec,
    decoder: DecoderInfo,
    skipped: Vec<Skipped>,
    audio: Option<AudioSummary>,
    remux: Remuxed,
}

impl CompletedJob {
    fn legacy(self) -> Result<Summary, Error> {
        let (encoder, frame_rate) = match self.video.encoding {
            Encoding::H264 {
                encoder,
                frame_rate,
            } => (encoder, frame_rate),
            #[cfg(feature = "svt-av1")]
            Encoding::Av1(_) => {
                return Err(encode_error("AV1 cannot produce a legacy summary".into()));
            }
        };
        Ok(Summary {
            video: VideoSummary {
                stream_index: self.stream_index,
                codec: self.source_codec,
                frames: self.video.frames,
                dropped_frames: self.video.dropped,
                not_presented: self.video.not_presented,
                decoder: self.decoder,
                skipped: self.skipped,
                encoder,
                width: self.video.width,
                height: self.video.height,
                sample_aspect: self.video.sample_aspect,
                frame_rate,
            },
            audio: self.audio,
            remux: self.remux,
        })
    }
}

fn execute<S: Source, W: Write>(
    source: S,
    kind: SourceKind,
    job: Job<'_>,
    backends: &[&dyn Backend],
    output: &Path,
    out: W,
) -> Result<CompletedJob, Error> {
    let time = job.time.clone();
    time.while_writing(
        out,
        |out| encode_and_mux(source, kind, job, backends, output, out),
        Error::Decode,
    )
}

fn encode_and_mux<S: Source, W: Write>(
    mut source: S,
    kind: SourceKind,
    job: Job<'_>,
    backends: &[&dyn Backend],
    output: &Path,
    out: W,
) -> Result<CompletedJob, Error> {
    let Job {
        options,
        launcher,
        time,
        video: mode,
    } = job;
    if let Some(crop) = options.crop {
        if options.scale.is_some() {
            return Err(unsupported("a crop beside a scale"));
        }
        if !options.one_size {
            return Err(unsupported("a crop of frames whose size may change"));
        }
        if !matches!(mode, VideoMode::H264) {
            return Err(unsupported("a crop with an AV1 encoder"));
        }
        if !(2..=crate::encoder::MAX_SIZE).contains(&crop.width)
            || !(2..=crate::encoder::MAX_SIZE).contains(&crop.height)
            || [crop.width, crop.height, crop.x, crop.y]
                .iter()
                .any(|v| v % 2 != 0)
        {
            return Err(unsupported(
                "a crop needs positive even dimensions and even offsets",
            ));
        }
    }
    if options.matroska_output.is_some() && matches!(options.audio, AudioMode::Mp3(_)) {
        return Err(unsupported("MP3 encoding beside video in Matroska output"));
    }
    if options.matroska_output.is_some() && matches!(options.audio, AudioMode::Pcm(_)) {
        return Err(unsupported("PCM audio beside video in Matroska output"));
    }
    let part = options.start.is_some() || options.limit.is_some();
    if options.flv_output.is_some() {
        #[cfg(feature = "h264-native")]
        let native = options.native_h264.is_some();
        #[cfg(not(feature = "h264-native"))]
        let native = false;
        if part
            || native
            || options.matroska_output.is_some()
            || kind != SourceKind::Mp4
            || !matches!(mode, VideoMode::H264)
            || !matches!(options.audio, AudioMode::None | AudioMode::Aac(_))
        {
            return Err(unsupported(
                "FLV output other than a whole MP4 source with H.264 video from an encoder program and no audio or AAC audio",
            ));
        }
    }
    let start = options
        .start
        .unwrap_or(OutputStart::Output(Rational::from_int(0)));
    if part {
        if options.numbered.is_none()
            && (options.matroska_output.is_some() || kind != SourceKind::Mp4)
            || !matches!(mode, VideoMode::H264)
            || !matches!(
                options.audio,
                AudioMode::None | AudioMode::Aac(_) | AudioMode::Mp3(_)
            )
        {
            return Err(unsupported(
                "a seek or an output limit outside MP4 output from an MP4 source with H.264 video and no audio or AAC or MP3 audio",
            ));
        }
        match options.limit {
            Some(OutputLimit::Frames(0)) => return Err(unsupported("a frame limit of zero")),
            Some(OutputLimit::Duration(seconds) | OutputLimit::InputDuration(seconds))
                if seconds.num <= 0 =>
            {
                return Err(unsupported("an output duration that is not above zero"));
            }
            // It would count from the source's start, not from the seek.
            Some(OutputLimit::InputDuration(_))
                if matches!(options.start, Some(OutputStart::Output(_))) =>
            {
                return Err(unsupported("an input duration with an output seek"));
            }
            _ => {}
        }
    }
    let mut demux = ThumbnailOptions::at(Rational::from_int(0));
    demux.isobmff_limits = options.isobmff_limits;
    demux.matroska_limits = options.matroska_limits;
    demux.policy = options.policy.clone();
    let mut video = coreav_thumbnail::video_stream(&mut source, &demux)?;
    match (kind, video.container) {
        (SourceKind::Mp4, Container::Mp4) | (SourceKind::Matroska, Container::Matroska) => {}
        _ => return Err(unsupported("the source is not of the container named")),
    }
    if let Some(warning) = video.warnings.first() {
        // The packets' times would not be the sample tables' the writer
        // keeps.
        return Err(unsupported(format!("the video stream has {warning}")));
    }
    let turn = options.rotation == Rotation::Applied;
    if turn && !matches!(mode, VideoMode::H264) {
        return Err(unsupported("turned pictures for an AV1 encoder"));
    }
    let mut orientation = match video.orientation {
        Some(orientation) if turn => orientation,
        _ => Orientation::UPRIGHT,
    };
    // When the container presents the pictures, before a seek or a frame rate
    // moves them and leaves some out.
    let shown_at = (turn && video.orientation == Some(Orientation::UPRIGHT)).then(|| {
        let packets = video.packets.iter();
        let times = packets.map(|p| p.presented.then_some(p.pts));
        times.collect::<Vec<_>>()
    });
    let (initial, given) = opening(&video, &mut source, options.first_decoded);
    let repeats = match &options.numbered {
        Some(_) if !matches!(mode, VideoMode::H264) => {
            return Err(unsupported("frame numbers other than for H.264 video"));
        }
        Some(numbered) => place(&mut video, numbered)?,
        None => Default::default(),
    };
    let flv_rate = match (&options.flv_output, &options.numbered) {
        (None, _) => None,
        (Some(_), Some(numbered)) => Some(numbered.rate),
        (Some(_), None) => Some(
            options
                .frame_rates
                .iter()
                .find_map(|(index, rate)| (*index == video.stream_index).then_some(*rate))
                .ok_or_else(|| unsupported("FLV output of a video without a known frame rate"))?,
        ),
    };
    if options.flv_output.is_some()
        && options.numbered.is_none()
        && !starts_with_a_whole_frame(&video)
    {
        return Err(unsupported(
            "FLV output of a video whose edit list does not start with a whole frame at time 0",
        ));
    }
    let mut video_end = None;
    let mut first = 0;
    let mut end = video.packets.len();
    let prepared = match mode {
        VideoMode::H264 => {
            let mut presented = Presented::of(&video)?;
            if let Some(numbered) = &options.numbered {
                presented.repeat(&repeats, numbered.rate.den)?;
            }
            let frame_rate = presented.frame_rate(video.time_base);
            let missing = match options.encoder {
                EncoderChoice::X264 => "no x264 program: install one, or name it with --x264",
                EncoderChoice::Ffmpeg => {
                    "no ffmpeg program: install one with libx264, or name it with --ffmpeg"
                }
                EncoderChoice::Auto => {
                    "no encoder program: install x264 or ffmpeg with libx264, or name one with --x264 or --ffmpeg"
                }
            };
            let external = || {
                find_encoder(
                    options.encoder,
                    options.x264.clone(),
                    options.ffmpeg.clone(),
                )
                .map(H264Program::External)
                .ok_or_else(|| unsupported(missing))
            };
            #[cfg(feature = "h264-native")]
            let (program, frame_rate) = match options.native_h264 {
                Some(native) => {
                    if options
                        .keyint
                        .is_some_and(|k| k != native.idr_interval.get())
                    {
                        return Err(unsupported(
                            "a maximum GOP length other than the native H.264 encoder's IDR interval",
                        ));
                    }
                    if options.matroska_output == Some(coreav_mkv::DocType::Webm) {
                        return Err(Error::NativeIneligible("native H.264 cannot write WebM"));
                    }
                    let source_rate = options.rate_of(video.stream_index);
                    let frame_rate = native_timing(&presented, &video, source_rate)?;
                    (H264Program::Native(native), frame_rate)
                }
                None => (external()?, frame_rate),
            };
            #[cfg(not(feature = "h264-native"))]
            let program = external()?;
            if part && options.numbered.is_none() {
                seek(&mut video, &presented, start)?;
                presented = Presented::of(&video)?;
            }
            if options.start.is_some() {
                first = video.decode_start(&mut source)?;
                let wanted = video.packets.iter().position(|p| p.presented);
                if wanted.is_some_and(|wanted| wanted - first > MAX_PREROLL) {
                    return Err(unsupported(
                        "a seek too far after the last picture that decoding can start at",
                    ));
                }
            }
            if let Some(limit) = options.limit {
                let limit = match options.numbered {
                    Some(_) => OutputLimit::Frames(u64::MAX),
                    None => limit,
                };
                let anew = video.among_equal_times(&options.limits_anew, 0);
                video_end = Some(presented.limit(limit, &anew, video.time_base)?);
                end = presented.decode_end(&video, &mut source, first);
            }
            PreparedVideo::H264 {
                presented,
                frame_rate,
                program,
            }
        }
        #[cfg(feature = "svt-av1")]
        VideoMode::Av1(runtime) => {
            PreparedVideo::Av1(av1_input::Plan::new(&video, options, runtime, &time)?)
        }
    };
    if let Some(shown_at) = shown_at {
        // FFmpeg decodes from the start where the seek is the output's, and
        // else from the last keyframe, also one that a decoder can't start at
        // without losing the pictures shown before it.
        let pts = |index: usize| video.packets.get(index).map(|p| p.pts);
        let from = match options.start {
            Some(OutputStart::Output(_)) | None => 0,
            Some(OutputStart::Input(_)) => {
                let shown = video.packets.iter().enumerate();
                let shown = shown.filter(|(_, p)| p.presented);
                let wanted = shown.min_by_key(|(_, p)| p.pts);
                let last = wanted.and_then(|(index, wanted)| {
                    let before = video.packets.get(..=index)?;
                    before
                        .iter()
                        .rposition(|p| p.keyframe && p.pts <= wanted.pts)
                });
                last.unwrap_or(first).max(first)
            }
        };
        let shown_at = |index: usize| {
            let shown = shown_at.get(index).copied().flatten();
            shown.filter(|_| from == 0 || pts(index) >= pts(from))
        };
        orientation = video.coded_orientation(&mut source, from..end, shown_at, || time.step());
        if time.reached() {
            return Err(timed_out(&time));
        }
    }
    // Also where the decoder turns the frames itself, which is known later.
    let sideways = orientation.swaps_sides();
    if sideways {
        video.pixel_aspect = video.pixel_aspect.map(|(h, v)| (v, h));
    }
    #[cfg(feature = "h264-native")]
    let native_rate = match &prepared {
        PreparedVideo::H264 {
            frame_rate,
            program: H264Program::Native(_),
            ..
        } => Some(*frame_rate),
        _ => None,
    };
    #[cfg(not(feature = "h264-native"))]
    let native_rate = None;
    let cadence_error = |error| match native_rate {
        Some(_) => native_matroska_error(error),
        None => Error::Matroska(error),
    };
    let cadence = options
        .matroska_output
        .and(native_rate.or(options.numbered.as_ref().map(|numbered| numbered.rate)))
        .map(|rate| {
            use coreav_isobmff_write::mkv_output::VideoCadence;
            let as_ffmpeg = native_rate.is_none() && kind != SourceKind::Matroska;
            let cadence = if as_ffmpeg {
                VideoCadence::rounded_down
            } else {
                VideoCadence::new
            };
            cadence(video.stream_index, rate.num, rate.den)
        })
        .transpose()
        .map_err(cadence_error)?;
    // Before the video: a stream that cannot be encoded is refused before
    // the video encoder starts.
    let encode = match &options.audio {
        AudioMode::Opus(opus) => Some(Encode::Opus(opus)),
        AudioMode::Aac(aac) => {
            let program = find_encoder(EncoderChoice::Ffmpeg, None, options.ffmpeg.clone())
                .ok_or_else(|| {
                    unsupported(
                        "no ffmpeg program for AAC audio: install FFmpeg, whose built-in aac \
                         encoder encodes it, or name it with --ffmpeg",
                    )
                })?;
            Some(Encode::Aac(aac, program.path().to_path_buf()))
        }
        AudioMode::Mp3(mp3) => {
            let program = find_encoder(EncoderChoice::Ffmpeg, None, options.ffmpeg.clone())
                .ok_or_else(|| {
                    unsupported("no ffmpeg program for MP3 audio: install FFmpeg with libmp3lame")
                })?;
            Some(Encode::Mp3(mp3, program.path().to_path_buf()))
        }
        _ => None,
    };
    let numbered = options.numbered.as_ref();
    let clock = numbered.map(|numbered| FrameClock {
        num: numbered.rate.num,
        den: numbered.rate.den,
        durations: &[],
    });
    let origin_us = numbered.map_or(options.origin_us, |numbered| numbered.origin_us);
    let origin_ns = i128::from(origin_us) * 1_000;
    let placement = if part {
        AudioPlacement::Range(AudioRange {
            origin_ns: u64::try_from(origin_ns)
                .map_err(|_| unsupported("a seek or an output limit in a source before time 0"))?,
            start: start.seconds(),
            end: match options.limit {
                Some(OutputLimit::InputDuration(seconds)) if options.start.is_none() => {
                    Some(AudioEnd::After(seconds))
                }
                Some(OutputLimit::Duration(seconds) | OutputLimit::InputDuration(seconds)) => {
                    Some(AudioEnd::At(seconds))
                }
                Some(OutputLimit::Frames(_)) => video_end.map(AudioEnd::FramesBy),
                None => None,
            },
        })
    } else {
        let origin_ns = match u64::try_from(origin_ns.max(0)) {
            Err(_) if encode.is_some() => {
                return Err(unsupported("encoded audio in a file that starts this late"));
            }
            origin => origin.unwrap_or(0),
        };
        match options.audio_start.filter(|_| kind == SourceKind::Mp4) {
            Some(start) => AudioPlacement::Late { start, origin_ns },
            None => AudioPlacement::Source { origin_ns },
        }
    };
    let mut audio = match (encode, &options.audio) {
        (_, AudioMode::Pcm(pcm)) => Some(EncodedAudio::pcm(pcm)?),
        (Some(encode), _) => match crate::audio::encode(
            &mut source,
            &encode,
            placement,
            crate::audio::Timing {
                gaps: coreav_audio::Gaps::Report,
                ..Default::default()
            },
            &coreav_audio::Limits {
                isobmff: options.isobmff_limits,
                matroska: options.matroska_limits,
                ..coreav_audio::Limits::default()
            },
            launcher,
            &time,
            output,
            options.max_spool_bytes,
        ) {
            // FFmpeg leaves the audio track out of such a part in MP4, and
            // writes one without packets in Matroska.
            Err(Error::NoAudioSamples) if part && options.matroska_output.is_none() => None,
            encoded => Some(encoded?),
        },
        (None, _) => None,
    };
    if let Some(encoded) = audio.as_mut().filter(|_| kind == SourceKind::Matroska) {
        encoded.start_from(origin_ns);
    }
    // FFmpeg writes no packets for audio with nothing after its delay.
    if options.flv_output.is_some()
        && options.audio_start.is_some()
        && audio
            .as_ref()
            .is_some_and(|audio| audio.leading_silence > 0)
    {
        return Err(unsupported("audio that presents nothing after its delay"));
    }
    if let (Some(doc_type), PreparedVideo::H264 { presented, .. }) =
        (options.matroska_output, &prepared)
    {
        let copied = match &options.audio {
            AudioMode::Streams(audio) => audio.clone(),
            _ => Vec::new(),
        };
        let output = coreav_isobmff_write::mkv_output::OutputOptions {
            matroska_source: kind == SourceKind::Matroska,
            doc_type,
            streams: Some(copied),
            metadata: None,
            encoders: &[],
            origin: Rational::from_int(0),
            unknown_shape: false,
            frame_rate: None,
        };
        let encoded: Vec<_> = std::iter::once(presented.times.len())
            .chain(audio.as_ref().map(|audio| audio.samples.len()))
            .collect();
        coreav_isobmff_write::mkv_output::packets_fit(
            &mut source,
            &output,
            &encoded,
            &options.isobmff_limits,
            &options.matroska_limits,
        )
        .map_err(|_| unsupported("more packets than the Matroska writer takes"))?;
    }
    let mut limits = options.decode_limits.clone();
    limits.timeout = time.left();
    limits.max_decoded_bytes = decoded_bytes_cap(
        &limits,
        video.packets.len(),
        video
            .stream
            .width
            .zip(video.stream.height)
            .filter(|&(w, h)| w > 0 && h > 0),
    );
    let from = given.packet;
    let as_coded = matches!(prepared, PreparedVideo::H264 { .. })
        && video.needs_own_colors(&mut source, initial, &[from, first], true);
    let open = if as_coded {
        coreav_decode::open_as_coded
    } else {
        coreav_decode::open
    };
    let opened = open(&video.stream, &options.policy, &limits, backends).map_err(Error::Decode)?;
    // The encoder may not take an odd size, and other decoders' frames went to
    // it whole.
    let native = opened.decoder.info().backend == BackendKind::Native;
    if video.orientation == Some(Orientation::UPRIGHT) && opened.decoder.info().turns_frames() {
        orientation = Orientation::UPRIGHT;
    }
    let asked = options
        .asked_size
        .filter(|(width, height)| native || (width % 2 == 0 && height % 2 == 0));
    let decoder = followed(opened.decoder, &time);
    let decoder = video
        .cut(&mut source, decoder, asked, |read| time.go_on(read))
        .map_err(Error::Decode)?;
    #[cfg(not(feature = "av1-measurement"))]
    let mut decoder = decoder;
    #[cfg(feature = "av1-measurement")]
    let mut decoder: Box<dyn coreav_decode::Decoder> =
        Box::new(crate::av1::measurement::Decoder::new(decoder));
    let spool = Arc::new(Spool::create(output, "spool")?);
    // x264 reads the frames' times from a file, written before it starts:
    // the presented frames' times, which are the frames sent unless the
    // decoder leaves one out (docs/design/transcode.md).
    let timecodes = match &prepared {
        PreparedVideo::H264 {
            program: H264Program::External(EncoderProgram::X264(_)),
            presented,
            ..
        } => {
            let file = Spool::create(output, "timecodes")?;
            let (num, den) = time_base_terms(video.time_base)?;
            let mut handle = file.handle()?;
            crate::encoder::write_timecodes(&mut handle, &presented.times, num, den).map_err(
                |e| match e.kind {
                    ErrorKind::Io => Error::Spool(std::io::ErrorKind::Other),
                    _ => Error::Encode(e),
                },
            )?;
            Some(file)
        }
        _ => None,
    };
    let mut run = match prepared {
        PreparedVideo::H264 {
            presented,
            frame_rate,
            program,
        } => VideoRun::H264(Box::new(Run {
            colors: {
                let info = decoder.info();
                let converted = info.fell_back() && !as_coded;
                let mut colors = Colors::new(
                    &video,
                    &mut source,
                    info,
                    converted,
                    (options.first_decoded, given),
                    initial,
                );
                for index in from..first {
                    if video.packets.get(index).is_some_and(|p| p.keyframe) {
                        time.go_on(true).map_err(Error::Decode)?;
                        colors.note(&video, &mut source, index);
                    }
                }
                colors
            },
            timecodes: timecodes.as_ref().map(|t| t.path.clone()),
            options,
            video: &video,
            orientation,
            sideways,
            keep: part.then_some(presented.times.len()),
            presented,
            frame_rate,
            program,
            launcher,
            time: time.clone(),
            spool: &spool,
            encoder: None,
            first_size: None,
            sent: Arc::new(AtomicU64::new(0)),
            sent_pts: Vec::new(),
            sent_durations: Vec::new(),
            repeats,
            last: None,
            decode_order: times_in_decode_order(&video),
            pending: BTreeMap::new(),
            dropped: 0,
            not_presented: 0,
        })),
        #[cfg(feature = "svt-av1")]
        PreparedVideo::Av1(plan) => VideoRun::Av1(Box::new(av1_input::Run::new(
            plan,
            &video,
            options,
            launcher,
            time.clone(),
            Arc::clone(&spool),
        )?)),
    };
    // The packets sent that wait for a frame, oldest first, and their bytes.
    let mut pace = Pace {
        sizes: VecDeque::new(),
        bytes: 0,
        cap: limits.max_pending_bytes / 4,
        stall: PACE_STALL,
    };
    let mut unread = None;
    for (index, packet) in video.packets.iter().enumerate().take(end).skip(first) {
        if time.reached() {
            return Err(timed_out(&time));
        }
        // Past the cap, wait for the decoder before sending more: a decoder
        // slower than the reads (a long ProRes file through the fallback)
        // would otherwise queue the stream until the decoder's packet limit
        // fails it (`docs/design/transcode.md`, "Pacing").
        if pace.full() {
            pace.wait(
                &time,
                || decoder.receive_frame().map_err(Error::Decode),
                |frame| {
                    let counts = run.presented(&frame);
                    run.take(frame)?;
                    Ok(counts)
                },
            )?;
        }
        let data = match video.read_packet(&mut source, index, limits.max_packet_bytes) {
            Ok(data) => data,
            Err(error) => {
                unread = Some(error);
                break;
            }
        };
        decoder
            .send_packet(&Packet {
                data: &data,
                pts: Some(packet.pts),
                dts: packet.dts,
                keyframe: packet.keyframe,
                // Decoded as a reference; its frame is not wanted.
                discard: !packet.presented,
            })
            .map_err(Error::Decode)?;
        run.packet_sent(&mut source, index);
        if packet.presented {
            pace.sent(data.len());
        }
        // Every frame ready goes to the encoder before the next packet.
        while let Some(frame) = decoder.receive_frame().map_err(Error::Decode)? {
            if run.presented(&frame) {
                pace.received();
            }
            run.take(frame)?;
        }
    }
    while let Some(frame) = decoder.settled_frame().map_err(Error::Decode)? {
        run.take(frame)?;
    }
    if let Some(error) = unread {
        return Err(error.into());
    }
    decoder.send_eof().map_err(Error::Decode)?;
    while let Some(frame) = decoder.receive_frame().map_err(Error::Decode)? {
        run.take(frame)?;
    }
    let decoder_info = decoder.info().clone();
    drop(decoder);
    let completed = run.finish()?;
    if time.reached() {
        return Err(timed_out(&time));
    }
    // Read back through the handle that created the file, never by path.
    let data = BufferedSource::new(FileSource::from_file(spool.handle()?).map_err(spool_read)?);
    let replacement = Replacement {
        stream_index: video.stream_index,
        sample_entry: &completed.sample_entry,
        width: completed.presentation_size.0,
        height: completed.presentation_size.1,
        rotation: options.rotation,
        samples: &completed.samples,
        last_duration: completed.last_duration,
        own_timeline: (part && clock.is_none()).then_some(match options.start {
            Some(_) => OwnEnd::LastFrame,
            None => OwnEnd::SourceEdit,
        }),
        clock: clock.map(|clock| FrameClock {
            durations: &completed.durations,
            ..clock
        }),
        origin_ns,
        data,
    };
    let audio_description = audio
        .as_ref()
        .map(|encoded| encoded.mp4_description())
        .transpose()?;
    let audio_replacement = match (&audio, &audio_description) {
        (Some(encoded), Some((sample_entry, roll))) => Some(AudioReplacement {
            stream_index: encoded.summary.stream_index,
            sample_entry,
            timescale: encoded.timescale,
            samples: &encoded.samples,
            sample_ticks: encoded.packet_samples,
            start: encoded.start,
            priming: u32::from(encoded.summary.pre_skip),
            presented: encoded.summary.samples,
            aac_mp4_tail: options.aac_mp4_tail,
            roll: *roll,
            data: BufferedSource::new(
                FileSource::from_file(encoded.spool.handle()?).map_err(spool_read)?,
            ),
        }),
        _ => None,
    };
    let replacements = Replacements {
        video: Some(replacement),
        audio: audio_replacement,
    };
    let streams = match &options.audio {
        AudioMode::Copy => None,
        AudioMode::None => Some(vec![video.stream_index]),
        AudioMode::Opus(_) | AudioMode::Aac(_) | AudioMode::Mp3(_) | AudioMode::Pcm(_) => Some(
            std::iter::once(video.stream_index)
                .chain(audio.as_ref().map(|a| a.summary.stream_index))
                .collect(),
        ),
        AudioMode::Streams(audio) => Some(
            std::iter::once(video.stream_index)
                .chain(audio.iter().copied().filter(|&s| s != video.stream_index))
                .collect(),
        ),
    };
    let remux = if let (Some(tags), Some(rate)) = (&options.flv_output, flv_rate) {
        let summary = coreav_isobmff_write::flv_output::write_output(
            &coreav_isobmff_write::flv_output::Options {
                time_base: video.time_base,
                frame_rate: (rate.num, rate.den),
                video_bit_rate: match options.rate {
                    RateControl::Bitrate(kbps) => u64::from(kbps) * 1000,
                    _ => 0,
                },
                audio_bit_rate: match (&options.audio, &audio) {
                    (AudioMode::Aac(aac), Some(encoded)) => crate::aac::encoder_bit_rate(
                        aac.bitrate,
                        encoded.timescale,
                        encoded.summary.channels,
                    ),
                    _ => 0,
                },
                tags: tags.clone(),
            },
            &options.isobmff_limits,
            replacements,
            out,
        )
        .map_err(|error| match error {
            coreav_isobmff_write::ExtractError::Source(coreav_isobmff::Error::Unsupported {
                reason,
            }) => unsupported(reason),
            error => Error::Remux(error),
        })?;
        Remuxed::Flv(summary)
    } else if let Some(doc_type) = options.matroska_output {
        let video_encoder = std::iter::once((video.stream_index, completed.encoder_tag()));
        let audio_encoder = audio
            .iter()
            .map(|a| (a.summary.stream_index, a.encoder_tag()));
        let encoders: Vec<_> = video_encoder.chain(audio_encoder).collect();
        let output_options = coreav_isobmff_write::mkv_output::OutputOptions {
            matroska_source: kind == SourceKind::Matroska,
            doc_type,
            streams,
            metadata: options.source_metadata.as_deref(),
            encoders: &encoders,
            origin: Rational::new(origin_ns, 1_000_000_000).unwrap_or(Rational::from_int(0)),
            unknown_shape: options.constraints.shape != crate::encoder::PixelShape::File,
            frame_rate: (options.rate_of(video.stream_index)).map(|rate| (rate.num, rate.den)),
        };
        let summary = match cadence {
            Some(cadence) => coreav_isobmff_write::mkv_output::write_output_with_video_cadence(
                &mut source,
                &output_options,
                &options.isobmff_limits,
                &options.matroska_limits,
                replacements,
                cadence,
                out,
            )
            .map_err(cadence_error)?,
            None => coreav_isobmff_write::mkv_output::write_output(
                &mut source,
                &output_options,
                &options.isobmff_limits,
                &options.matroska_limits,
                replacements,
                out,
            )
            .map_err(Error::Matroska)?,
        };
        Remuxed::OutputMatroska(summary)
    } else {
        match kind {
            SourceKind::Mp4 => Remuxed::Mp4(
                remux_mp4_replacing(
                    &mut source,
                    &options.isobmff_limits,
                    &isobmff_allowlist(video.stream.codec, audio.as_ref().map(|a| a.summary.codec)),
                    &RemuxOptions {
                        copied_audio_bit_rate: options.copied_audio_bit_rate,
                        interleave_packets: false,
                        round_delays: false,
                        origin: None,
                        rebuild_durations: false,
                        enable_first_tracks: options.enable_first_tracks,
                        ffmpeg_brands: options.ffmpeg_brands,
                        streams,
                        on_unsupported: OnUnsupported::Drop,
                        metadata: Metadata::Copy,
                        left_out_covers: options.left_out_covers.clone(),
                        timecodes: Vec::new(),
                        chapters: options.chapters.clone(),
                    },
                    replacements,
                    out,
                )
                .map_err(Error::Remux)?,
            ),
            SourceKind::Matroska => Remuxed::Matroska(
                remux_matroska_replacing(
                    &mut source,
                    &options.matroska_limits,
                    &options.isobmff_limits,
                    &matroska_allowlist(
                        video.stream.codec,
                        audio.as_ref().map(|a| a.summary.codec),
                    ),
                    &MatroskaRemuxOptions {
                        streams,
                        on_unsupported: OnUnsupported::Drop,
                        // Another video stream that MP4 cannot carry is dropped
                        // and listed: the replaced one is the output's video.
                        drop_video: true,
                        chapters: options.chapters.clone(),
                        ffmpeg_brands: options.ffmpeg_brands,
                        enable_default_tracks: options.enable_first_tracks,
                        metadata: options.source_metadata.clone().map(Into::into),
                    },
                    replacements,
                    out,
                )
                .map_err(Error::MatroskaRemux)?,
            ),
        }
    };
    Ok(CompletedJob {
        video: completed,
        stream_index: video.stream_index,
        source_codec: video.stream.codec,
        decoder: decoder_info,
        skipped: opened.skipped,
        audio: audio.map(|a| a.summary),
        remux,
    })
}

fn encode_error(message: String) -> Error {
    Error::Encode(coreav_decode::Error::new(ErrorKind::Backend, message))
}

pub(crate) fn spool_read(error: coreav_isobmff::Error) -> Error {
    match error {
        coreav_isobmff::Error::Io(kind) => Error::Spool(kind),
        // The spool file is CoreAV's own: never an input's error.
        other => encode_error(format!("the spool file: {other}")),
    }
}

/// The ISOBMFF allowlist of the writer: the default, VP8 when it is the
/// video stream's codec, and the codec of the audio stream encoded (FLAC),
/// which the default leaves out, so that the replaced streams are kept.
fn isobmff_allowlist(
    codec: Codec,
    audio: Option<coreav_audio::Codec>,
) -> coreav_isobmff::Allowlist {
    use coreav_isobmff::Codec as I;
    let mut codecs = coreav_isobmff::Allowlist::default().codecs().to_vec();
    let video = (codec == Codec::Vp8).then_some(I::Vp8);
    let audio = audio.map(|codec| match codec {
        coreav_audio::Codec::Flac => I::Flac,
        coreav_audio::Codec::Mp3 => I::Mp3,
        coreav_audio::Codec::Opus => I::Opus,
        #[cfg(feature = "aac")]
        coreav_audio::Codec::Aac => I::Aac,
    });
    for own in video.into_iter().chain(audio) {
        if !codecs.contains(&own) {
            codecs.push(own);
        }
    }
    coreav_isobmff::Allowlist::new(&codecs)
}

/// The Matroska allowlist of the writer: the default, the video stream's
/// codec (a long-tail codec the decode policy allows, which the default
/// leaves out) and the codec of the audio stream encoded (FLAC),
/// so that the replaced streams are kept.
fn matroska_allowlist(codec: Codec, audio: Option<coreav_audio::Codec>) -> coreav_mkv::Allowlist {
    use coreav_mkv::Codec as M;
    let mut codecs = coreav_mkv::Allowlist::default().codecs().to_vec();
    let own = match codec {
        Codec::H264 => M::H264,
        Codec::Hevc => M::Hevc,
        Codec::Av1 => M::Av1,
        Codec::Vp9 => M::Vp9,
        Codec::Vp8 => M::Vp8,
        Codec::ProRes => M::ProRes,
        Codec::Mpeg4 => M::Mpeg4,
        Codec::Mpeg1Video => M::Mpeg1Video,
        Codec::Mpeg2Video => M::Mpeg2Video,
        Codec::Mjpeg => M::Mjpeg,
        Codec::Theora => M::Theora,
        Codec::Ffv1 => M::Ffv1,
    };
    let audio = audio.map(|codec| match codec {
        coreav_audio::Codec::Flac => M::Flac,
        coreav_audio::Codec::Mp3 => M::Mp3,
        coreav_audio::Codec::Opus => M::Opus,
        #[cfg(feature = "aac")]
        coreav_audio::Codec::Aac => M::Aac,
    });
    for own in std::iter::once(own).chain(audio) {
        if !codecs.contains(&own) {
            codecs.push(own);
        }
    }
    coreav_mkv::Allowlist::new(&codecs)
}

/// The frames the source presents: their timestamps, and the durations
/// of their packets.
struct Presented {
    /// Presentation timestamps of the presented packets.
    pts: HashSet<i64>,
    /// The presented timestamps, sorted, without repeats.
    distinct: Vec<i64>,
    /// The source timestamp of each of `times`, before any move.
    sources: Vec<i64>,
    /// The times the frames are sent at when the decoder returns every
    /// presented frame: the presented timestamps in increasing order, each
    /// repeat moved or dropped by [`frame_time`].
    times: Vec<i64>,
    /// The last presented timestamp, before any move.
    last: i64,
    /// Per presented timestamp: its packet's duration, when known.
    durations: std::collections::HashMap<i64, u64>,
}

/// The time a presented frame at source timestamp `pts` is sent at, after
/// a frame at source timestamp `source` sent at `sent` (`last`), or `None`
/// when it is dropped (`docs/design/transcode.md`, "Which frames"): its own
/// time when that is above the last frame's; when its timestamp repeats
/// the last one's (Matroska's millisecond times can give several frames
/// one time), one tick after the last frame sent if that is below `limit`
/// (the source's next time, `None` after the last one), else dropped, so a
/// repeat never moves onto or past a later frame's own time; dropped when
/// its timestamp is below the last one's.
fn frame_time(last: Option<(i64, i64)>, pts: i64, limit: Option<i64>) -> Option<i64> {
    match last {
        None => Some(pts),
        Some((source, _)) if pts < source => None,
        Some((_, sent)) if pts > sent => Some(pts),
        Some((_, sent)) => sent
            .checked_add(1)
            .filter(|time| limit.is_none_or(|limit| *time < limit)),
    }
}

/// Whether the presented frames' times are their composition times counted
/// from the first one's. FLV has no edit list to say otherwise.
fn starts_with_a_whole_frame(video: &VideoStream) -> bool {
    let presented = || video.packets.iter().filter(|p| p.presented);
    let Some(first) = presented().map(|p| p.pts).min() else {
        return false;
    };
    presented().all(|p| {
        p.time.is_some_and(|time| {
            let ticks = i128::from(p.pts) - i128::from(first);
            let left = time.num.checked_mul(i128::from(video.time_base.den));
            let right = ticks
                .checked_mul(video.time_base.num)
                .and_then(|n| n.checked_mul(i128::from(time.den)));
            left.is_some() && left == right
        })
    })
}

impl Presented {
    fn of(video: &VideoStream) -> Result<Self, Error> {
        let mut pts = HashSet::new();
        let mut durations = std::collections::HashMap::new();
        for p in video.packets.iter().filter(|p| p.presented) {
            pts.insert(p.pts);
            if let Some(d) = p.duration.filter(|d| *d > 0) {
                durations.insert(p.pts, d);
            }
        }
        if pts.is_empty() {
            return Err(unsupported("the source presents no video frame"));
        }
        let mut distinct: Vec<i64> = pts.iter().copied().collect();
        distinct.sort_unstable();
        let mut sorted: Vec<i64> = video
            .packets
            .iter()
            .filter(|p| p.presented)
            .map(|p| p.pts)
            .collect();
        sorted.sort_unstable();
        let mut presented = Self {
            pts,
            distinct,
            sources: Vec::with_capacity(sorted.len()),
            times: Vec::with_capacity(sorted.len()),
            last: 0,
            durations,
        };
        let mut last = None;
        for pts in sorted {
            if let Some(time) = frame_time(last, pts, presented.next_after(pts)) {
                presented.times.push(time);
                presented.sources.push(pts);
                last = Some((pts, time));
            }
        }
        let Some((last, _)) = last else {
            return Err(unsupported("the source presents no video frame"));
        };
        presented.last = last;
        Ok(presented)
    }

    /// Sends the frames at the times in `repeats` that often, `step` apart.
    fn repeat(
        &mut self,
        repeats: &std::collections::HashMap<i64, u32>,
        step: u32,
    ) -> Result<(), Error> {
        if repeats.is_empty() {
            return Ok(());
        }
        let (mut times, mut sources) = (Vec::new(), Vec::new());
        for (time, source) in self.times.iter().zip(&self.sources) {
            for again in 0..repeats.get(source).copied().unwrap_or(1) {
                let later = i64::from(again).checked_mul(i64::from(step));
                let later = later.and_then(|later| time.checked_add(later));
                times.push(later.ok_or_else(|| unsupported("repeats whose times overflow"))?);
                sources.push(*source);
            }
        }
        (self.times, self.sources) = (times, sources);
        Ok(())
    }

    /// The time a repeat of timestamp `pts` must stay below: the next
    /// presented timestamp; `None` after the last one, where no later frame
    /// can be passed (a Matroska block's duration is mostly unstated).
    fn next_after(&self, pts: i64) -> Option<i64> {
        let next = self.distinct.partition_point(|t| *t <= pts);
        self.distinct.get(next).copied()
    }

    /// The presented frames' average rate (frames over the presented
    /// span, the last frame's duration included), snapped to an integer or
    /// `N × 1000/1001` rate within 0.1% of one: for the summary, and for
    /// FFmpeg when it gets one frame. The encoder is otherwise given every
    /// frame's own time, not a rate (`docs/design/transcode.md`, "Rate
    /// control and timestamps").
    fn frame_rate(&self, time_base: Rational) -> FrameRate {
        const FALLBACK: FrameRate = FrameRate { num: 25, den: 1 };
        let n = self.times.len() as u128;
        let (first, last) = match (self.times.first(), self.times.last()) {
            (Some(f), Some(l)) => (*f, *l),
            _ => return FALLBACK,
        };
        let span = u128::try_from(i128::from(last) - i128::from(first)).unwrap_or(0);
        let last_duration = self
            .durations
            .get(&self.last)
            .map(|d| u128::from(*d))
            .or_else(|| {
                // The mean interval, when the last frame's duration is unknown.
                (n > 1).then(|| span / (n - 1))
            });
        let ticks = span.saturating_add(last_duration.unwrap_or(0));
        // Seconds = ticks × num / den, so the rate is n × den / (ticks × num).
        let (Ok(tb_num), tb_den) = (u128::try_from(time_base.num), u128::from(time_base.den))
        else {
            return FALLBACK;
        };
        let (num, den) = (n.saturating_mul(tb_den), ticks.saturating_mul(tb_num));
        if num == 0 || den == 0 {
            return FALLBACK;
        }
        snap(num, den)
    }

    /// The duration of the last frame sent, in the stream's units: its
    /// packet's (the packet at `source`, its timestamp before any move),
    /// else the interval before it, else 1.
    fn last_duration(&self, sent: &[i64], source: Option<i64>) -> u32 {
        let own = source.and_then(|t| self.durations.get(&t)).copied();
        let before = match sent {
            [.., a, b] => u64::try_from(i128::from(*b) - i128::from(*a)).ok(),
            _ => None,
        };
        own.or(before)
            .and_then(|d| u32::try_from(d).ok())
            .filter(|d| *d > 0)
            .unwrap_or(1)
    }

    fn contains(&self, pts: i64) -> bool {
        self.pts.contains(&pts)
    }

    /// Keeps only the frames `limit` keeps, timed from 0 ([`seek`]); the
    /// end of the last frame kept, in seconds. An input's duration counts anew
    /// from the frames `anew`, each its time and how many others of that time
    /// come before it.
    fn limit(
        &mut self,
        limit: OutputLimit,
        anew: &BTreeSet<(i64, usize)>,
        time_base: Rational,
    ) -> Result<Rational, Error> {
        let overflow = || unsupported("an output limit whose times overflow");
        let seconds = |ticks: i128| {
            ticks
                .checked_mul(time_base.num)
                .and_then(|num| Rational::new(num, time_base.den))
        };
        let keep = match limit {
            OutputLimit::Frames(frames) => usize::try_from(frames).unwrap_or(usize::MAX),
            OutputLimit::InputDuration(length) => {
                let mut first = self.times.first().copied().unwrap_or(0);
                let length = ticks(length, time_base).ok_or_else(overflow)?.round();
                let mut place = None;
                (self.times.iter().zip(&self.sources))
                    .take_while(|(time, source)| {
                        let equal = place.filter(|(last, _)| last == *source);
                        let count =
                            equal.map_or(0, |(_, count): (i64, usize)| count.saturating_add(1));
                        place = Some((**source, count));
                        if anew.contains(&(**source, count)) {
                            first = **time;
                        }
                        i128::from(**time) - i128::from(first) < length
                    })
                    .count()
            }
            OutputLimit::Duration(end) => {
                // The pinned FFmpeg cuts at `end` rounded to the nearest
                // tick when the first frame starts at 0, else at `end`.
                let end = ticks(end, time_base).ok_or_else(overflow)?;
                let end = match self.times.first() {
                    Some(0) => Rational::from_int(end.round()),
                    _ => end,
                };
                self.times
                    .iter()
                    .take_while(|time| {
                        i128::from(**time)
                            .checked_mul(i128::from(end.den))
                            .is_some_and(|time| time < end.num)
                    })
                    .count()
            }
        };
        self.times.truncate(keep);
        self.sources.truncate(keep);
        let (Some(last), Some(source)) = (self.times.last(), self.sources.last()) else {
            return Err(unsupported("an output limit that keeps no video frame"));
        };
        let duration = self.last_duration(&self.times, Some(*source));
        seconds(i128::from(*last) + i128::from(duration)).ok_or_else(overflow)
    }

    /// How many of the stream's packets the frames kept depend on, when
    /// decoding starts at the packet `first`. Nothing after them is decoded, so
    /// damage there cannot fail the output.
    fn decode_end<S: Source>(&self, video: &VideoStream, source: &mut S, first: usize) -> usize {
        let last = self.sources.last();
        let kept = video
            .packets
            .iter()
            .rposition(|p| p.presented && Some(&p.pts) <= last)
            .map_or(0, |index| index.saturating_add(1));
        if !times_in_decode_order(video) {
            return kept;
        }
        // The times do not tell then which packets hold the frames shown first.
        let reordered = most_reordered(video.stream.config.as_ref());
        let end = kept.saturating_add(reordered).min(video.packets.len());
        if end == kept || shown_in_order(video, source, first..kept, end, reordered) {
            kept
        } else {
            end
        }
    }

    /// The interval between the frames, when it is one and the same.
    fn interval(&self) -> Option<i64> {
        let mut steps = self.times.windows(2).map(|w| match w {
            [a, b] => b.checked_sub(*a),
            _ => None,
        });
        let step = steps.next()?.filter(|step| *step > 0)?;
        steps.all(|s| s == Some(step)).then_some(step)
    }

    /// Whether every frame is presented within half a frame of its place at
    /// a constant `rate`.
    fn follows(&self, rate: FrameRate, time_base: Rational) -> bool {
        self.keeps_to(rate, time_base, |off, frame, _| off < frame)
    }

    /// Whether the frames are evenly spaced at `rate`, but for the rounding of
    /// their times to ticks, such as milliseconds.
    fn is_even(&self, rate: FrameRate, time_base: Rational) -> bool {
        self.keeps_to(rate, time_base, |off, _, tick| off < tick)
    }

    /// Whether `near` holds for every frame, given twice its distance from its
    /// place at a constant `rate`, and the length of a frame and twice that of
    /// a tick in the same unit.
    fn keeps_to(
        &self,
        rate: FrameRate,
        time_base: Rational,
        near: impl Fn(i128, i128, i128) -> bool,
    ) -> bool {
        let Some(first) = self.times.first().map(|time| i128::from(*time)) else {
            return false;
        };
        let seconds = i128::from(time_base.den).checked_mul(i128::from(rate.den));
        let frames = time_base.num.checked_mul(i128::from(rate.num));
        let (Some(den), Some(num)) = (seconds, frames) else {
            return false;
        };
        let Some(tick) = num.checked_mul(2) else {
            return false;
        };
        frames != Some(0)
            && den > 0
            && (0i128..).zip(&self.times).all(|(index, time)| {
                let place = index.checked_mul(den);
                let at = (i128::from(*time) - first).checked_mul(num);
                place
                    .zip(at)
                    .and_then(|(place, at)| at.checked_sub(place)?.checked_abs()?.checked_mul(2))
                    .is_some_and(|off| near(off, den, tick))
            })
    }
}

/// `seconds` in ticks of `time_base`.
fn ticks(seconds: Rational, time_base: Rational) -> Option<Rational> {
    let den = seconds
        .den
        .checked_mul(u64::try_from(time_base.num).ok()?)?;
    let num = seconds.num.checked_mul(i128::from(time_base.den))?;
    Rational::new(num, den)
}

/// Moves `video` onto the timeline of an output that starts at `start` in
/// its presentation, as the pinned `ffmpeg` moves it: the frames that start
/// before that time, rounded to the nearest tick, are not presented, and
/// the first one kept starts at the multiple of the frame interval nearest
/// its distance from that time, halves rounded up. `presented` are the
/// frames of `video` as it is. The first of them must start where the
/// presentation starts: `ffmpeg` drops a first frame that starts earlier,
/// which this encode keeps.
fn seek(video: &mut VideoStream, presented: &Presented, start: OutputStart) -> Result<(), Error> {
    let overflow = || unsupported("a seek whose times overflow");
    let origin = video.presentation.map_or(0, |window| window.start);
    if presented.times.first() != Some(&origin) {
        return Err(unsupported(
            "a seek or an output limit on video whose first frame does not start where its presentation starts",
        ));
    }
    let exact = ticks(start.seconds(), video.time_base).ok_or_else(overflow)?;
    let cut = i64::try_from(exact.round())
        .ok()
        .and_then(|cut| origin.checked_add(cut))
        .ok_or_else(overflow)?;
    let Some(first) = presented.distinct.iter().copied().find(|pts| *pts >= cut) else {
        return Err(unsupported("a seek that leaves no video frame"));
    };
    let from = match start {
        OutputStart::Input(_) => Rational::from_int(exact.round()),
        OutputStart::Output(_) => exact,
    };
    // The first frame's distance from `from`, in ticks over `from.den`.
    let gap = first
        .checked_sub(origin)
        .and_then(|first| i128::from(first).checked_mul(i128::from(from.den)))
        .and_then(|first| first.checked_sub(from.num))
        .ok_or_else(overflow)?;
    let time = if gap == 0 {
        0
    } else {
        let interval = presented.interval().ok_or_else(|| {
            unsupported("a seek between frames of video whose frames are not evenly spaced")
        })?;
        u64::try_from(interval)
            .ok()
            .and_then(|interval| Rational::new(gap, from.den.checked_mul(interval)?))
            .and_then(|intervals| i64::try_from(intervals.round()).ok())
            .and_then(|intervals| intervals.checked_mul(interval))
            .ok_or_else(overflow)?
    };
    let moved = first.checked_sub(time).ok_or_else(overflow)?;
    for packet in &mut video.packets {
        packet.presented &= packet.pts >= first;
        packet.pts = packet.pts.checked_sub(moved).ok_or_else(overflow)?;
        packet.dts = match packet.dts {
            Some(dts) => Some(dts.checked_sub(moved).ok_or_else(overflow)?),
            None => None,
        };
    }
    Ok(())
}

/// Whether the stream's times are its decode times: an MP4 track of a
/// codec whose pictures can be decoded out of presentation order (H.264,
/// HEVC, MPEG-1, -2 and -4 video) and whose samples have no composition
/// offsets (no `ctts`, or only zeros), so every packet's presentation time
/// equals its decode time. A decoder that reorders pictures (B-frames)
/// then returns them with times out of order, as a muxer that had no presentation times writes them (`ffmpeg
/// -i IN.h264 -c copy OUT.mp4`). The frames are then given the presented
/// times in increasing order, the order the decoder returns them in, as
/// FFmpeg's decoder gives them its packets' decode times: dropping each
/// frame whose time is not above the last one's would drop every
/// reordered frame (`docs/design/transcode.md`, "Times in decode order").
fn times_in_decode_order(video: &VideoStream) -> bool {
    let reorders = matches!(
        video.stream.codec,
        Codec::H264 | Codec::Hevc | Codec::Mpeg4 | Codec::Mpeg1Video | Codec::Mpeg2Video
    );
    reorders
        && video.container == Container::Mp4
        && video.packets.iter().all(|p| p.dts == Some(p.pts))
}

/// Whether the coded pictures show that no packet of `kept..end` is shown
/// before one of the `kept` ([`annexb::shown_in_order`]).
fn shown_in_order<S: Source>(
    video: &VideoStream,
    source: &mut S,
    kept: std::ops::Range<usize>,
    end: usize,
    reordered: usize,
) -> bool {
    let Some(record) = video
        .stream
        .config
        .as_ref()
        .filter(|config| config.kind == coreav_decode::ConfigKind::Avcc)
    else {
        return false;
    };
    let std::ops::Range {
        start: first,
        end: kept,
    } = kept;
    // The pictures from a keyframe on are shown after those before it.
    let end = (kept..end)
        .find(|index| video.packets.get(*index).is_some_and(|p| p.keyframe))
        .unwrap_or(end);
    let samples = (first..end).map(|index| {
        // One that cannot be read has no header, as a damaged one.
        let mut sample = video
            .read_packet(source, index, MAX_HEADED_PACKET)
            .unwrap_or_default();
        sample.truncate(MAX_HEADER);
        sample
    });
    // Every kept picture counts: one decoded long before the others may be
    // shown after them all.
    let kept = kept.saturating_sub(first);
    annexb::shown_in_order(&record.data, samples, kept, reordered)
}

/// Most pictures that a stream with this configuration has before a picture in
/// decode order and after it in display order.
fn most_reordered(config: Option<&coreav_decode::CodecConfig>) -> usize {
    config
        .filter(|config| config.kind == coreav_decode::ConfigKind::Avcc)
        .and_then(|config| annexb::most_reordered(&config.data))
        .and_then(|frames| usize::try_from(frames).ok())
        .map_or(MAX_REORDERED, |frames| frames.min(MAX_REORDERED))
}

/// `num / den` frames a second as the encoder's rate: the nearer of the
/// nearest integer rate and the nearest `N × 1000/1001` rate when it is
/// within 0.1%, else the rate itself (to a thousandth of a frame a second
/// when its terms do not fit 32 bits).
fn snap(num: u128, den: u128) -> FrameRate {
    let rate = num as f64 / den as f64;
    let integer = rate.round();
    let ntsc = (rate * 1.001).round();
    let error = |candidate: f64| (rate - candidate).abs() / candidate;
    let mut best: Option<(f64, FrameRate)> = None;
    if integer >= 1.0 && integer <= f64::from(u32::MAX) {
        best = Some((
            error(integer),
            FrameRate {
                num: integer as u32,
                den: 1,
            },
        ));
    }
    if ntsc >= 1.0 && ntsc * 1000.0 <= f64::from(u32::MAX) {
        let e = error(ntsc * 1000.0 / 1001.0);
        if best.is_none_or(|(b, _)| e < b) {
            best = Some((
                e,
                FrameRate {
                    num: (ntsc as u32) * 1000,
                    den: 1001,
                },
            ));
        }
    }
    if let Some((e, snapped)) = best {
        if e <= 0.001 {
            return snapped;
        }
    }
    let g = gcd(num, den);
    let (n, d) = (num / g.max(1), den / g.max(1));
    if let (Ok(n), Ok(d)) = (u32::try_from(n), u32::try_from(d)) {
        return FrameRate { num: n, den: d };
    }
    let thousandths = (rate * 1000.0).round();
    if thousandths >= 1.0 && thousandths <= f64::from(u32::MAX) {
        FrameRate {
            num: thousandths as u32,
            den: 1000,
        }
    } else {
        FrameRate { num: 25, den: 1 }
    }
}

fn gcd(mut a: u128, mut b: u128) -> u128 {
    while b != 0 {
        (a, b) = (b, a % b);
    }
    a
}

/// The presented packets sent whose frames have not come yet, as far as
/// the transcode can tell: frames come in presentation order, so each
/// frame received retires the oldest packet.
struct Pace {
    sizes: VecDeque<u64>,
    bytes: u64,
    /// Bytes ahead of the decoder past which the transcode waits.
    cap: u64,
    /// How long without any frame before every packet counted is retired.
    stall: Duration,
}

impl Pace {
    fn sent(&mut self, len: usize) {
        let len = u64::try_from(len).unwrap_or(u64::MAX);
        self.sizes.push_back(len);
        self.bytes = self.bytes.saturating_add(len);
    }

    fn received(&mut self) {
        if let Some(len) = self.sizes.pop_front() {
            self.bytes = self.bytes.saturating_sub(len);
        }
    }

    fn full(&self) -> bool {
        self.sizes.len() > PACE_PACKETS && self.bytes > self.cap
    }

    /// Waits until the packets ahead of the decoder are under the caps:
    /// `poll` gives the next frame ready, if any, and `take` takes it and
    /// says whether it retires a packet (a presented frame). After
    /// [`PACE_STALL`] without any frame, nothing is in flight that will
    /// come (the decoder dropped those frames, or holds them until it has
    /// more), so every packet counted is retired.
    fn wait<T>(
        &mut self,
        time: impl Into<TimeLimit>,
        mut poll: impl FnMut() -> Result<Option<T>, Error>,
        mut take: impl FnMut(T) -> Result<bool, Error>,
    ) -> Result<(), Error> {
        let time = time.into();
        let mut last = Instant::now();
        while self.full() {
            if time.reached() {
                return Err(timed_out(&time));
            }
            if let Some(frame) = poll()? {
                if take(frame)? {
                    self.received();
                }
                last = Instant::now();
            } else if last.elapsed() >= self.stall {
                self.sizes.clear();
                self.bytes = 0;
            } else {
                std::thread::sleep(PACE_POLL);
            }
        }
        Ok(())
    }
}

/// Whether the decoder's `frame` is one of a presented packet, which
/// retires a packet of [`Pace`].
fn presented_frame(run: &Run<'_>, frame: &Frame) -> bool {
    frame.pts.is_some_and(|pts| run.presented.contains(pts))
}

/// Bytes of a frame of the declared size in the widest format a decoder
/// outputs (4:4:4 at two bytes a sample), for the decoded-bytes cap.
const CAP_BYTES_PER_PIXEL: u64 = 6;

/// The decoded-bytes cap of a transcode (the limits policy: decoded bytes
/// per request are bounded): the configured one, or, where larger, the
/// stream's packets times a frame of its declared size at
/// [`CAP_BYTES_PER_PIXEL`] (each packet decodes to at most one frame; four
/// times an 8-bit 4:2:0 frame leaves room for a stream that grows within
/// it), or of `max_frame_bytes` where the size is not declared. The
/// configured default (4 GiB) suits one thumbnail, and is about 55 s of
/// 1080p.
#[doc(hidden)]
pub fn decoded_bytes_cap(
    limits: &coreav_decode::Limits,
    packets: usize,
    size: Option<(u32, u32)>,
) -> u64 {
    let packets = u64::try_from(packets).unwrap_or(u64::MAX);
    let frame = size.map_or(limits.max_frame_bytes, |(w, h)| {
        u64::from(w)
            .saturating_mul(u64::from(h))
            .saturating_mul(CAP_BYTES_PER_PIXEL)
            .min(limits.max_frame_bytes)
    });
    limits.max_decoded_bytes.max(packets.saturating_mul(frame))
}

/// The memory this process may use, in bytes: the host's (`MemTotal` of
/// `/proc/meminfo`), or a container's limit where it is lower (cgroup v2
/// `memory.max`, v1 `memory.limit_in_bytes`); `None` where the system says
/// neither.
fn host_memory() -> Option<u64> {
    let total = std::fs::read_to_string("/proc/meminfo")
        .ok()
        .and_then(|text| {
            let line = text.lines().find(|l| l.starts_with("MemTotal:"))?;
            let kib: u64 = line
                .trim_start_matches("MemTotal:")
                .trim()
                .trim_end_matches("kB")
                .trim()
                .parse()
                .ok()?;
            kib.checked_mul(1024)
        });
    let cgroup = [
        "/sys/fs/cgroup/memory.max",
        "/sys/fs/cgroup/memory/memory.limit_in_bytes",
    ]
    .iter()
    .filter_map(|path| {
        std::fs::read_to_string(path)
            .ok()?
            .trim()
            .parse::<u64>()
            .ok()
    })
    .min();
    match (total, cgroup) {
        (Some(t), Some(c)) => Some(t.min(c)),
        (t, c) => t.or(c),
    }
}

/// The encoder's address-space budget for `settings`: the decode budget,
/// or more for large frames, which x264 holds many of (one per frame
/// thread and lookahead position, and its references; 8K at `medium` on 8
/// CPUs takes about 8 GB), up to [`ENCODER_BUDGET_TIMES`] times the decode
/// budget and half of `host` (the host's memory; twice the decode budget
/// where it is unknown), so a hostile stream of large frames cannot take
/// the host's memory.
fn encoder_memory(settings: &EncoderSettings, budget: u64, host: Option<u64>) -> u64 {
    let format = settings.format;
    // A plane without a size (none of the formats the encoder takes) counts
    // as large as the cap allows.
    let frame: u64 = (0..format.plane_count())
        .map(|plane| {
            format
                .plane_size(plane, settings.width, settings.height)
                .zip(format.row_bytes(plane, settings.width, settings.height))
                .and_then(|((_, rows), row)| u64::try_from(row).ok()?.checked_mul(u64::from(rows)))
                .unwrap_or(u64::MAX)
        })
        .fold(0, u64::saturating_add);
    // x264's default: 1.5 threads a CPU.
    let threads = settings.threads.map_or_else(
        || {
            let cpus = std::thread::available_parallelism().map_or(1, |n| n.get());
            u64::try_from(cpus).unwrap_or(1).saturating_mul(3) / 2
        },
        u64::from,
    );
    let frames =
        ENCODER_FRAMES.saturating_add(ENCODER_FRAMES_PER_THREAD.saturating_mul(threads.max(1)));
    let wanted = frame
        .saturating_mul(frames)
        .saturating_add(ENCODER_FIXED_BYTES);
    let cap = budget
        .saturating_mul(ENCODER_BUDGET_TIMES)
        .min(host.map_or(budget.saturating_mul(2), |h| h / 2));
    wanted.min(cap).max(budget)
}

struct CompletedVideo {
    sample_entry: Vec<u8>,
    samples: Vec<ReplacementSample>,
    last_duration: u32,
    /// How long the frame of each sample lasts, when they are numbered.
    durations: Vec<u32>,
    presentation_size: (u32, u32),
    frames: u64,
    dropped: u64,
    not_presented: u64,
    encoding: Encoding,
    width: u32,
    height: u32,
    sample_aspect: Option<(u32, u32)>,
}

impl CompletedVideo {
    /// The `ENCODER` tag of the stream. Both encoder programs run libx264.
    fn encoder_tag(&self) -> String {
        let encoder = match self.encoding {
            Encoding::H264 {
                encoder: "x264" | "ffmpeg",
                ..
            } => "libx264",
            Encoding::H264 { encoder, .. } => encoder,
            #[cfg(feature = "svt-av1")]
            Encoding::Av1(_) => "libsvtav1",
        };
        format!("CoreAV {encoder}")
    }
}

enum Encoding {
    H264 {
        encoder: &'static str,
        frame_rate: FrameRate,
    },
    #[cfg(feature = "svt-av1")]
    Av1(Av1Encoding),
}

enum VideoRun<'a> {
    H264(Box<Run<'a>>),
    #[cfg(feature = "svt-av1")]
    Av1(Box<av1_input::Run<'a>>),
}

impl VideoRun<'_> {
    fn presented(&self, frame: &Frame) -> bool {
        match self {
            Self::H264(run) => presented_frame(run, frame),
            #[cfg(feature = "svt-av1")]
            Self::Av1(run) => run.presented(frame),
        }
    }

    fn packet_sent<S: Source>(&mut self, source: &mut S, index: usize) {
        match self {
            Self::H264(run) => {
                run.colors.note(run.video, source, index);
                let Some(packet) = run.video.packets.get(index) else {
                    return;
                };
                if run.decode_order && packet.presented {
                    let count = run.pending.entry(packet.pts).or_insert(0);
                    *count = count.saturating_add(1);
                }
            }
            #[cfg(feature = "svt-av1")]
            Self::Av1(_) => {}
        }
    }

    fn take(&mut self, frame: Frame) -> Result<(), Error> {
        match self {
            Self::H264(run) => run.take(frame),
            #[cfg(feature = "svt-av1")]
            Self::Av1(run) => run.take(frame),
        }
    }

    fn finish(self) -> Result<CompletedVideo, Error> {
        match self {
            Self::H264(run) => run.finish(),
            #[cfg(feature = "svt-av1")]
            Self::Av1(run) => run.finish(),
        }
    }
}

enum H264Encoder {
    External(Box<Encoder<SpoolSink>>),
    #[cfg(feature = "h264-native")]
    Native(Box<crate::native_h264::Encoder<SpoolSink>>),
}

impl H264Encoder {
    fn frames_sent(&self) -> u64 {
        match self {
            Self::External(encoder) => encoder.frames_sent(),
            #[cfg(feature = "h264-native")]
            Self::Native(encoder) => encoder.frames_sent(),
        }
    }

    fn finish(self) -> Result<SpoolSink, Error> {
        match self {
            Self::External(encoder) => encoder.finish().map_err(Error::Encode),
            #[cfg(feature = "h264-native")]
            Self::Native(encoder) => encoder.finish(),
        }
    }

    fn send_frame_at(&mut self, pixels: Pixels, time: i64) -> Result<(), Error> {
        match self {
            Self::External(encoder) => encoder.send_frame_at(pixels, time).map_err(Error::Encode),
            #[cfg(feature = "h264-native")]
            Self::Native(encoder) => encoder.send_frame(pixels, time),
        }
    }
}

/// The colours that FFmpeg starts with where it decodes from packet `first` on,
/// and the packet that it gives pictures from. By the container's times, which
/// [`place`] changes.
pub(crate) fn opening<S: Source>(
    video: &VideoStream,
    source: &mut S,
    first: usize,
) -> (ColorInfo, Given) {
    let config = video.stream.config.as_ref();
    let in_order = video.packets.is_sorted_by_key(|packet| packet.pts)
        && !config.is_some_and(|config| annexb::states_reordering(&config.data));
    let initial = video.opening_color(source, in_order);
    let delay = match config.and_then(|config| annexb::most_reordered(&config.data)) {
        Some(most) if !in_order => usize::try_from(most).unwrap_or(0),
        _ => 0,
    };
    (initial, video.first_given(source, first, delay))
}

/// The matrix and range of the frames, and those that all of them get.
pub(crate) struct Colors {
    stated: StatedColors,
    first: FirstColors,
    /// The packet that FFmpeg gives pictures from.
    from: usize,
    /// The colours of the pictures decoded before the first one shown.
    hidden: Vec<Tags>,
    shown: bool,
    /// Those that the file states apart from its pictures.
    source: ColorInfo,
    /// The matrix of the pictures that state none.
    unstated: Option<u8>,
    /// The matrix and range that the first frame encoded is converted to, and
    /// its own primaries and transfer.
    opened: Option<ColorInfo>,
}

impl Colors {
    pub(crate) fn new<S: Source>(
        video: &VideoStream,
        source: &mut S,
        decoder: &DecoderInfo,
        converted: bool,
        (start, given): (usize, Given),
        initial: ColorInfo,
    ) -> Self {
        let stated = StatedColors::new(video, source, decoder, start, given, initial);
        Self {
            first: FirstColors::new(video.stream.codec, converted),
            from: given.packet,
            hidden: Vec::new(),
            stated,
            shown: false,
            source: video.initial_color(),
            unstated: None,
            opened: None,
        }
    }

    /// Gives pictures that state no matrix this one.
    pub(crate) fn with_unstated(self, matrix: Option<u8>) -> Self {
        Self {
            unstated: matrix,
            ..self
        }
    }

    /// Notes the colours of packet `index`, before its frame comes.
    pub(crate) fn note<S: Source>(&mut self, video: &VideoStream, source: &mut S, index: usize) {
        let tags = self.stated.note(video, source, index);
        if index < self.from || self.shown {
            return;
        }
        self.shown = video.packets.get(index).is_some_and(|p| p.presented);
        if !self.shown && self.hidden.last() != Some(&tags) {
            self.hidden.push(tags);
        }
    }

    /// The colours of `frame` and those to convert it to.
    pub(crate) fn follow(&mut self, frame: &mut Frame) -> [ColorInfo; 2] {
        let unstated = self.unstated;
        // FFmpeg takes an unstated range for limited when it encodes.
        let ranged = |color: ColorInfo| ColorInfo {
            matrix: color.matrix.or(unstated),
            full_range: color.full_range.or(Some(false)),
            ..color
        };
        let stated = self.stated.apply(frame).map(|(tags, _)| tags);
        let pixels = stated.and_then(|(_, pixels)| pixels);
        if let Some((color, _)) = stated.filter(|_| !self.stated.by_decoder()) {
            frame.color.full_range = color.full_range;
        }
        if let Some(later) = self.stated.later().filter(|_| self.opened.is_none()) {
            let later = later.map(|(color, pixels)| (ranged(color), pixels));
            self.first.start(later, frame.format());
        }
        for (color, pixels) in self.hidden.drain(..) {
            self.first.follow((ranged(color), pixels), frame.format());
        }
        let colors = (self.first).follow((ranged(frame.color), pixels), frame.format());
        self.opened.get_or_insert(ColorInfo {
            matrix: colors[1].matrix,
            full_range: colors[1].full_range,
            ..stated.map_or(self.source, |(color, _)| color)
        });
        colors
    }

    /// What the output states where a file of unchanged colours states `color`.
    pub(crate) fn stated(&self, color: ColorInfo) -> ColorInfo {
        let (opened, source) = (self.opened.unwrap_or(self.source), self.source);
        let pick = |opened, source, color| if opened == source { color } else { opened };
        ColorInfo {
            primaries: pick(opened.primaries, source.primaries, color.primaries),
            transfer: pick(opened.transfer, source.transfer, color.transfer),
            matrix: pick(opened.matrix, source.matrix, color.matrix),
            full_range: match opened.full_range {
                Some(full) if full != (source.full_range == Some(true)) => Some(full),
                // FFmpeg as the decoder can name the range of an earlier picture.
                Some(false) if self.from > 0 && color.full_range == Some(true) => source.full_range,
                _ => color.full_range,
            },
            ..color
        }
    }
}

/// The transcode's state while frames come.
struct Run<'a> {
    colors: Colors,
    options: &'a TranscodeOptions,
    video: &'a VideoStream,
    /// How the decoded pictures are turned before the encoder.
    orientation: Orientation,
    /// The source's sides change places, turned here or by the decoder.
    sideways: bool,
    /// With an output limit: the frames it keeps, the first of
    /// `presented`'s times.
    keep: Option<usize>,
    presented: Presented,
    frame_rate: FrameRate,
    program: H264Program,
    launcher: Option<&'a ExecLauncher>,
    time: TimeLimit,
    spool: &'a Spool,
    /// x264's timecode file.
    timecodes: Option<PathBuf>,
    /// The encoder, once the first presented frame started it.
    encoder: Option<(H264Encoder, EncoderSettings)>,
    /// The first presented frame's decoded size.
    first_size: Option<(u32, u32)>,
    /// Frames sent, for the reader's picture limit.
    sent: Arc<AtomicU64>,
    /// The time each frame was sent at: its source presentation time, or
    /// the time [`frame_time`] moved it to.
    sent_pts: Vec<i64>,
    /// How long each frame sent lasts, when they are numbered.
    sent_durations: Vec<u32>,
    /// The times of the frames that are sent more than once, and how often.
    repeats: std::collections::HashMap<i64, u32>,
    /// The last frame sent: its source presentation time, and the time it
    /// was sent at.
    last: Option<(i64, i64)>,
    /// The source's times are its decode times
    /// ([`times_in_decode_order`]): each frame takes the earliest
    /// presented time of the packets sent whose time no frame took yet,
    /// kept in `pending` with the packets that have it, instead of its own
    /// packet's.
    decode_order: bool,
    pending: BTreeMap<i64, u32>,
    dropped: u64,
    not_presented: u64,
}

impl Run<'_> {
    /// Whether the encoder is told `rate`, the one `coreav ffprobe` states
    /// ([`crate::encoder::Constraints::ffmpeg_rates`]). Without a bit rate,
    /// frames keep their times where that can get the encode further from
    /// FFmpeg's:
    ///
    /// - Frames off their places in a clip so short, or at a rate so high, that
    ///   FFmpeg can find another rate.
    /// - With x264, a first frame before the start, which FFmpeg leaves out.
    /// - With x264, more than 210 frames a second with an average of 70 or
    ///   less, as with a long last frame. FFmpeg then states the average.
    fn states(&self, rate: FrameRate) -> bool {
        const SHORT: usize = 8;
        let constraints = self.options.constraints;
        let bit_rate = matches!(self.options.rate, RateControl::Bitrate(_));
        let x264 = matches!(self.program, H264Program::External(EncoderProgram::X264(_)));
        if constraints.exact_rate && (bit_rate || !x264) {
            return true;
        }
        let time_base = self.video.time_base;
        if !constraints.ffmpeg_rates || !self.presented.follows(rate, time_base) {
            return false;
        }
        if bit_rate {
            return true;
        }
        let above = |rate: FrameRate, limit| u64::from(rate.num) > u64::from(rate.den) * limit;
        let short = self.presented.times.len() < SHORT;
        if (short || above(rate, 60)) && !self.presented.is_even(rate, time_base) {
            return false;
        }
        let start = self.video.presentation.map_or(0, |window| window.start);
        // A seek or a limit has moved the times, and takes no such source.
        let early = self.keep.is_none()
            && self.options.numbered.is_none()
            && self.presented.times.first() < Some(&start);
        let averaged = above(rate, 210) && !above(self.frame_rate, 70);
        !(x264 && (early || averaged))
    }

    fn finish(self) -> Result<CompletedVideo, Error> {
        let Some((encoder, settings)) = self.encoder else {
            return Err(unsupported("the decoder returned no presented frame"));
        };
        if self.keep.is_some() && self.sent_pts != self.presented.times {
            return Err(unsupported(
                "the decoder did not return the frames a seek or an output limit keeps",
            ));
        }
        let frames = encoder.frames_sent();
        let sink = encoder.finish()?;
        let encoded = sink.close(frames)?;
        let config = encoded.config;
        if config.width != settings.width || config.height != settings.height {
            return Err(encode_error(format!(
                "the encoder's stream is {}x{}, not the {}x{} of its frames",
                config.width, config.height, settings.width, settings.height
            )));
        }
        let order: Vec<u64> = encoded.pictures.iter().map(|p| p.presentation).collect();
        let last_duration = self
            .presented
            .last_duration(&self.sent_pts, self.last.map(|(source, _)| source));
        let declared = self.keep.is_some() || self.options.keyint.is_some();
        let reorder = match self.program {
            H264Program::External(_) => config.max_num_reorder_frames,
            #[cfg(feature = "h264-native")]
            H264Program::Native(_) => None,
        };
        let last = u64::from(last_duration);
        let durations = order
            .iter()
            .filter_map(|k| self.sent_durations.get(usize::try_from(*k).ok()?))
            .copied()
            .collect();
        let times = match (reorder, &self.options.numbered) {
            (Some(reorder), Some(_)) => {
                timing::sample_times_delayed(&self.sent_pts, &order, last, reorder)
            }
            (reorder, _) => timing::sample_times_reordered(
                &self.sent_pts,
                &order,
                last,
                reorder.filter(|_| declared),
            ),
        }
        .map_err(|e| encode_error(e.to_string()))?;
        if declared
            && times
                .iter()
                .any(|t| u32::try_from(t.composition_offset).is_err())
        {
            return Err(unsupported(
                "a seek, an output limit or a GOP length whose decode times need composition offsets above 32 bits",
            ));
        }
        let samples = encoded
            .pictures
            .iter()
            .zip(&times)
            .map(|(p, t)| ReplacementSample {
                size: p.size,
                sync: p.idr,
                decode_time: t.dts,
                presentation_time: t.pts,
            })
            .collect();
        let sample_entry = sample_entry(&config, &settings)?;
        let presentation_size = presentation_size(&settings)?;
        Ok(CompletedVideo {
            sample_entry,
            samples,
            last_duration,
            durations,
            presentation_size,
            frames,
            dropped: self.dropped,
            not_presented: self.not_presented,
            encoding: Encoding::H264 {
                encoder: self.program.name(),
                frame_rate: settings.frame_rate,
            },
            width: settings.width,
            height: settings.height,
            sample_aspect: settings.sample_aspect,
        })
    }

    /// The colours that the output states for a frame that states `frame`.
    fn color(&self, frame: ColorInfo) -> ColorInfo {
        self.colors.stated(self.video.stream.color.or(frame))
    }

    /// One frame from the decoder: encoded when the source presents it
    /// and its time is not below the last one's ([`frame_time`]). Its
    /// pixels go to the encoder where they are, in CPU memory or in the
    /// decoder's shared memory, unless they are converted or resized.
    fn take(&mut self, frame: Frame) -> Result<(), Error> {
        if self.keep.is_some_and(|keep| self.sent_pts.len() >= keep) {
            return Ok(());
        }
        let Some(pts) = frame.pts else {
            self.dropped += 1;
            return Ok(());
        };
        if !self.presented.contains(pts) {
            self.not_presented += 1;
            return Ok(());
        }
        let pts = if self.decode_order {
            let Some(mut earliest) = self.pending.first_entry() else {
                self.dropped += 1;
                return Ok(());
            };
            let pts = *earliest.key();
            let count = earliest.get_mut();
            *count = count.saturating_sub(1);
            if *count == 0 {
                earliest.remove();
            }
            pts
        } else {
            pts
        };
        let Some(time) = frame_time(self.last, pts, self.presented.next_after(pts)) else {
            self.dropped += 1;
            return Ok(());
        };
        let frame_error = |e: coreav_frame::FrameError| unsupported(format!("frame: {e}"));
        // NVDEC's NV12 (and P010) to planar, without loss.
        let pixels = match frame.format() {
            PixelFormat::SemiPlanar { .. } => Pixels::Cpu(
                frame
                    .pixels
                    .into_cpu()
                    .and_then(|p| p.to_planar())
                    .map_err(frame_error)?,
            ),
            _ => match frame.pixels {
                Pixels::Cuda(_) => Pixels::Cpu(frame.pixels.into_cpu().map_err(frame_error)?),
                pixels => pixels,
            },
        };
        let mut frame = Frame { pixels, ..frame };
        let (format, coded) = (frame.format(), frame.color);
        let [own, target] = self.colors.follow(&mut frame);
        frame.color = coded;
        let pixels = if Picture::recolors(format, &own, &target) {
            frame.color.matrix = target.matrix;
            frame.color.full_range = target.full_range;
            let picture = frame.pixels.into_cpu().map_err(frame_error)?;
            Pixels::Cpu(picture.recolored(&own, &target).map_err(frame_error)?)
        } else {
            frame.pixels
        };
        let pixels = if self.orientation.is_upright() {
            pixels
        } else {
            Pixels::Cpu(
                pixels
                    .into_cpu()
                    .and_then(|picture| turned(&picture, self.orientation))
                    .map_err(frame_error)?,
            )
        };
        let decoded = Frame { pixels, ..frame };
        #[cfg(feature = "h264-native")]
        if self.options.native_h264.is_some() {
            let color = self.color(decoded.color);
            if decoded.format() != PixelFormat::YUV420P
                || !native_size(decoded.width(), decoded.height())
                || color
                    .chroma_location
                    .is_some_and(|c| c != coreav_frame::ChromaLocation::Left)
                || self.sent_pts.last().is_some_and(|last| {
                    !native_interval(
                        i128::from(time) - i128::from(*last),
                        self.video.time_base,
                        self.frame_rate,
                    )
                })
            {
                return Err(Error::NativeIneligible(
                    "the decoded picture is outside native H.264 limits",
                ));
            }
        }
        if self.encoder.is_none() {
            let settings = self.settings(&decoded)?;
            let mut sink = SpoolSink::new(self.spool, Arc::clone(&self.sent), self.options)?;
            if let Some(numbered) = &self.options.numbered
                && self.video.container != coreav_thumbnail::Container::Matroska
            {
                let FrameRate { num, den } = numbered.rate;
                sink.reader.state_rate(num, den);
            }
            let encoder = match &self.program {
                H264Program::External(program) => {
                    let limits = EncoderLimits::new(encoder_memory(
                        &settings,
                        self.options.decode_limits.max_memory_bytes,
                        host_memory(),
                    ));
                    H264Encoder::External(Box::new(
                        Encoder::spawn(
                            program,
                            &settings,
                            self.launcher,
                            &limits,
                            &self.time,
                            sink,
                        )
                        .map_err(|e| match e.kind {
                            // A format or size the encoder does not take: refused before
                            // it starts.
                            ErrorKind::Unsupported => Error::Unsupported(e.message),
                            _ => Error::Encode(e),
                        })?,
                    ))
                }
                #[cfg(feature = "h264-native")]
                H264Program::Native(request) => {
                    H264Encoder::Native(Box::new(crate::native_h264::Encoder::new(
                        &settings,
                        *request,
                        self.options.max_spool_bytes,
                        sink,
                    )?))
                }
            };
            self.encoder = Some((encoder, settings));
        }
        #[cfg(feature = "h264-native")]
        let color = crate::native_h264::color(self.color(decoded.color));
        let Some((encoder, settings)) = self.encoder.as_mut() else {
            return Err(encode_error("the encoder is gone".into()));
        };
        #[cfg(feature = "h264-native")]
        if self.options.native_h264.is_some() && color != settings.color {
            return Err(Error::NativeIneligible(
                "the color description changes within the stream",
            ));
        }
        if decoded.format() != settings.format {
            return Err(unsupported(format!(
                "the pixel format changed within the stream, from {:?} to {:?}",
                settings.format,
                decoded.format()
            )));
        }
        let size = (decoded.width(), decoded.height());
        if self.options.one_size && *self.first_size.get_or_insert(size) != size {
            return Err(unsupported(
                "the frame size changes within the stream, and the frames are not resized",
            ));
        }
        if self.time.reached() {
            return Err(timed_out(&self.time));
        }
        let pixels = if let Some(crop) = self.options.crop {
            let picture = decoded.pixels.into_cpu().map_err(frame_error)?;
            Pixels::Cpu(
                picture
                    .crop(crop)
                    .map_err(|e| unsupported(format!("cropping: {e}")))?,
            )
        } else if size == (settings.width, settings.height) {
            decoded.pixels
        } else {
            // FFmpeg's default scale at the same pixel format
            // (docs/design/transcode.md, "Size").
            let picture = decoded.pixels.into_cpu().map_err(frame_error)?;
            Pixels::Cpu(
                picture
                    .resize_with(
                        settings.width,
                        settings.height,
                        Filter::Bicubic,
                        ChromaSiting::FfmpegCompatible,
                    )
                    .map_err(|e| unsupported(format!("resizing: {e}")))?,
            )
        };
        // A resize of a large frame takes time of its own.
        if self.time.reached() {
            return Err(timed_out(&self.time));
        }
        let den = (self.options.numbered.as_ref()).map_or(0, |n| n.rate.den);
        let step = i64::from(den);
        let mut time = time;
        for _ in 1..self.repeats.get(&pts).copied().unwrap_or(1) {
            if self.time.reached() {
                return Err(timed_out(&self.time));
            }
            self.sent.fetch_add(1, Ordering::SeqCst);
            encoder.send_frame_at(pixels.clone(), time)?;
            self.sent_pts.push(time);
            self.sent_durations.push(den);
            time = time.saturating_add(step);
        }
        if self.options.numbered.is_some() {
            let own = self.presented.durations.get(&pts).copied();
            let own = own.filter(|_| !self.repeats.contains_key(&pts));
            self.sent_durations
                .push(own.and_then(|d| u32::try_from(d).ok()).unwrap_or(den));
        }
        // Before the frame is queued: the encoder may write its picture as
        // soon as the writer thread has written the frame.
        self.sent.fetch_add(1, Ordering::SeqCst);
        let encoded = encoder.send_frame_at(pixels, time);
        #[cfg(feature = "h264-native")]
        if self.options.native_h264.is_some() && self.time.reached() {
            return Err(timed_out(&self.time));
        }
        encoded?;
        self.time.moved();
        self.sent_pts.push(time);
        self.last = Some((pts, time));
        Ok(())
    }

    /// The encoder's settings from the first presented frame: its format
    /// (refused unless the encoder takes it), the output size, the sample
    /// aspect ratio that keeps the display aspect ratio, the colour
    /// description and the frame rate.
    fn settings(&self, frame: &Frame) -> Result<EncoderSettings, Error> {
        if let Some(wanted) = self.options.pixel_format
            && frame.format() != wanted
        {
            return Err(unsupported(
                "the frames decode to another pixel format than the one asked for, and are not converted",
            ));
        }
        let (width, height) = (frame.width(), frame.height());
        // A size asked for is that of the turned picture.
        let turned_to = (self.options.frame_size.or(self.options.asked_size))
            .filter(|_| !self.orientation.is_upright())
            .filter(|asked| *asked != (width, height));
        if turned_to.is_none()
            && (self.options.frame_size).is_some_and(|wanted| wanted != (width, height))
        {
            return Err(unsupported(
                "the frames decode to another size than the one asked for, and are not resized",
            ));
        }
        let scaled_to = self
            .options
            .scale
            .map(|scale| {
                scale.resolve(width, height).ok_or_else(|| {
                    unsupported(format!("--scale gives no valid size for {width}x{height}"))
                })
            })
            .transpose()?
            .or(turned_to);
        let (out_w, out_h) = if let Some(crop) = self.options.crop {
            if frame.format() != PixelFormat::YUV420P {
                return Err(unsupported("cropping needs planar 8-bit 4:2:0 frames"));
            }
            if crop
                .x
                .checked_add(crop.width)
                .is_none_or(|right| right > width)
                || crop
                    .y
                    .checked_add(crop.height)
                    .is_none_or(|bottom| bottom > height)
            {
                return Err(unsupported(format!(
                    "the crop {}:{}:{}:{} does not fit the {width}x{height} frames",
                    crop.width, crop.height, crop.x, crop.y
                )));
            }
            (crop.width, crop.height)
        } else {
            scaled_to.unwrap_or((width, height))
        };
        #[cfg(feature = "h264-native")]
        if self.options.native_h264.is_some() {
            crate::native_h264::aspect(self.video.pixel_aspect)?;
        }
        let sample_aspect = match self.options.constraints.shape {
            PixelShape::File => sample_aspect(self.video.pixel_aspect, (width, height), scaled_to),
            PixelShape::Stream(shape) => shape
                .map(|(h, v)| {
                    let (h, v) = if self.sideways { (v, h) } else { (h, v) };
                    let shape = Some((u64::from(h), u64::from(v)));
                    sample_aspect(shape, (width, height), scaled_to).unwrap_or((1, 1))
                })
                .filter(|shape| shows(*shape, (out_w, out_h))),
        };
        let color = output_color(self.color(frame.color));
        #[cfg(feature = "h264-native")]
        let color = if self.options.native_h264.is_some() {
            crate::native_h264::color(self.color(frame.color))
        } else {
            color
        };
        let (num, den) = time_base_terms(self.video.time_base)?;
        let rate = self.options.rate_of(self.video.stream_index);
        let interval = self.presented.interval();
        let settings = EncoderSettings {
            timing: Timing::Timestamps {
                num,
                den,
                interval: interval.and_then(|ticks| u64::try_from(ticks).ok()),
                timecodes: self.timecodes.clone(),
            },
            color,
            sample_aspect,
            preset: self.options.preset.clone(),
            constraints: self.options.constraints,
            rate: self.options.rate,
            threads: self.options.threads,
            keyint: self.options.keyint,
            min_keyint: rate.map(|rate| min_keyint(rate, self.options.keyint)),
            even_rate: rate.filter(|rate| self.states(*rate)),
            uneven_rate: rate.filter(|_| self.options.numbered.is_some() && interval.is_none()),
            ..EncoderSettings::new(out_w, out_h, frame.format(), self.frame_rate)
        };
        #[cfg(feature = "h264-native")]
        if self.options.native_h264.is_some() {
            presentation_size(&settings).map_err(|_| {
                Error::NativeIneligible("the sample aspect does not fit the MP4 display size")
            })?;
        }
        settings.validate().map_err(|e| match e.kind {
            ErrorKind::Unsupported | ErrorKind::Limit => Error::Unsupported(e.message),
            _ => Error::Encode(e),
        })?;
        // FFmpeg reads each frame from one Matroska block, which its reader
        // caps; x264 takes every size up to 16,384 a side (`MAX_SIZE`).
        if let H264Program::External(EncoderProgram::Ffmpeg(_)) = self.program {
            let bytes = settings
                .frame_bytes()
                .map_err(|e| Error::Unsupported(e.message))?;
            if bytes > crate::rawmkv::MAX_FRAME_BYTES {
                return Err(unsupported(format!(
                    "a {out_w}x{out_h} frame of {bytes} bytes is more than ffmpeg reads in one \
                     Matroska block ({} bytes); use x264 or --scale",
                    crate::rawmkv::MAX_FRAME_BYTES
                )));
            }
        }
        Ok(settings)
    }
}

/// `picture` as `orientation` shows it. FFmpeg widens 4:2:2 on its side to
/// 4:4:4 first and encodes that.
fn turned(picture: &Picture, orientation: Orientation) -> Result<Picture, FrameError> {
    if orientation.swaps_sides() && picture.format().chroma() == Some(Chroma::Cs422) {
        picture.with_chroma(Chroma::Cs444)?.oriented(orientation)
    } else {
        picture.oriented(orientation)
    }
}

#[cfg(feature = "h264-native")]
fn native_size(width: u32, height: u32) -> bool {
    (16..=1920).contains(&width)
        && (16..=1080).contains(&height)
        && width % 2 == 0
        && height % 2 == 0
}

#[cfg(feature = "h264-native")]
fn native_interval(ticks: i128, time_base: Rational, rate: FrameRate) -> bool {
    ticks > 0
        && ticks
            .checked_mul(time_base.num)
            .and_then(|n| n.checked_mul(i128::from(rate.num)))
            == i128::from(time_base.den).checked_mul(i128::from(rate.den))
}

#[cfg(feature = "h264-native")]
fn native_rate(
    times: &[i64],
    duration: Option<u64>,
    time_base: Rational,
) -> Result<FrameRate, Error> {
    let invalid =
        || Error::NativeIneligible("native H.264 needs an exactly constant supported frame rate");
    let period = match times {
        [a, b, ..] => u64::try_from(i128::from(*b) - i128::from(*a)).map_err(|_| invalid())?,
        [_] => duration.ok_or_else(invalid)?,
        _ => return Err(invalid()),
    };
    if period == 0
        || duration.is_some_and(|d| d != period)
        || times.windows(2).any(|w| match w {
            [a, b] => i128::from(*b) - i128::from(*a) != i128::from(period),
            _ => true,
        })
    {
        return Err(invalid());
    }
    let num = u128::from(time_base.den);
    let den = u128::try_from(time_base.num)
        .ok()
        .filter(|n| *n > 0)
        .and_then(|n| n.checked_mul(u128::from(period)))
        .ok_or_else(invalid)?;
    let divisor = gcd(num, den);
    if divisor == 0 {
        return Err(invalid());
    }
    let rate = coreav_h264_encoder::FrameRate::new(
        u32::try_from(num / divisor).map_err(|_| invalid())?,
        u32::try_from(den / divisor).map_err(|_| invalid())?,
    )
    .map_err(|_| invalid())?;
    let (num, den) = rate.as_ratio();
    if u32::try_from(period).is_err() {
        return Err(Error::NativeIneligible(
            "the constant interval does not fit the MP4 sample clock",
        ));
    }
    Ok(FrameRate { num, den })
}

#[cfg(feature = "h264-native")]
fn legacy_native_rate(
    presented: &Presented,
    time_base: Rational,
    aspect: Option<(u64, u64)>,
    source_rate: Option<FrameRate>,
) -> Option<FrameRate> {
    let rate = FrameRate { num: 30, den: 1 };
    (aspect.is_none_or(|(n, d)| n == 0 || d == 0 || n == d)
        && source_rate.is_none_or(|r| r.den > 0 && r.den.checked_mul(30) == Some(r.num))
        && presented.times.windows(2).all(|w| match w {
            [a, b] => native_interval(i128::from(*b) - i128::from(*a), time_base, rate),
            _ => false,
        })
        && native_interval(
            i128::from(presented.last_duration(&presented.times, Some(presented.last))),
            time_base,
            rate,
        ))
    .then_some(rate)
}

#[cfg(feature = "h264-native")]
fn native_timing(
    presented: &Presented,
    video: &VideoStream,
    source_rate: Option<FrameRate>,
) -> Result<FrameRate, Error> {
    let size = video.stream.width.zip(video.stream.height);
    if !size.is_some_and(|(w, h)| native_size(w, h))
        || presented.times.len() != video.packets.iter().filter(|p| p.presented).count()
    {
        return Err(Error::NativeIneligible(
            "native H.264 needs fixed-size constant-rate input",
        ));
    }
    if let Some(rate) =
        legacy_native_rate(presented, video.time_base, video.pixel_aspect, source_rate)
    {
        return Ok(rate);
    }
    if presented.times.len() != presented.distinct.len() {
        return Err(Error::NativeIneligible(
            "native H.264 needs distinct presentation timestamps",
        ));
    }
    let duration = video
        .packets
        .iter()
        .find(|p| p.presented && p.pts == presented.last)
        .and_then(|p| p.duration);
    native_rate(&presented.times, duration, video.time_base)
}

/// The colour description the encoder signals: the frames', without the
/// chroma location (not passed) and without colour primaries 22, which
/// neither program can signal (`docs/design/transcode.md`, "The encoder
/// program"), so that `colr` says what the stream's VUI says.
fn output_color(color: ColorInfo) -> ColorInfo {
    ColorInfo {
        primaries: color.primaries.filter(|p| *p != 22),
        chroma_location: None,
        ..color
    }
}

/// Whether a picture of this size has at least one pixel in each direction
/// when its longer pixel side is scaled down to the shorter one. FFmpeg's
/// observed behavior is to ignore any other shape.
fn shows((h, v): (u32, u32), (width, height): (u32, u32)) -> bool {
    let (side, by, of) = if h > v { (height, v, h) } else { (width, h, v) };
    u64::from(side) * u64::from(by) >= u64::from(of) && of > 0
}

/// The output's sample aspect ratio: the source's (`pixel_aspect`, 1:1
/// when not stated) times the change of the pixel grid's shape, so that the
/// display aspect ratio is kept, reduced. Unscaled output retains a valid
/// source declaration; scaled output omits 1:1.
fn sample_aspect(
    pixel_aspect: Option<(u64, u64)>,
    (in_w, in_h): (u32, u32),
    scaled_to: Option<(u32, u32)>,
) -> Option<(u32, u32)> {
    let pixel_aspect = pixel_aspect.filter(|(h, v)| *h > 0 && *v > 0);
    let (h, v) = pixel_aspect.unwrap_or((1, 1));
    let (out_w, out_h) = scaled_to.unwrap_or((in_w, in_h));
    let num = u128::from(h) * u128::from(in_w) * u128::from(out_h);
    let den = u128::from(v) * u128::from(in_h) * u128::from(out_w);
    let g = gcd(num, den).max(1);
    let (num, den) = (num / g, den / g);
    if num == 0 || den == 0 || num == den && (pixel_aspect.is_none() || scaled_to.is_some()) {
        return None;
    }
    match (u32::try_from(num), u32::try_from(den)) {
        (Ok(n), Ok(d)) => Some((n, d)),
        // Too large to state exactly: the encoder refuses what H.264
        // cannot signal anyway; keep a ratio within 32 bits that it can
        // reduce or refuse.
        _ => {
            let shift = 128 - num.max(den).leading_zeros();
            let shift = shift.saturating_sub(32);
            let (n, d) = (num >> shift, den >> shift);
            Some((
                u32::try_from(n).unwrap_or(u32::MAX).max(1),
                u32::try_from(d).unwrap_or(u32::MAX).max(1),
            ))
        }
    }
}

/// The `avc1` sample entry: `avcC` from the encoder's parameter sets,
/// `colr` when a code point is known, `pasp` when the settings state an aspect.
fn sample_entry(config: &annexb::Config, settings: &EncoderSettings) -> Result<Vec<u8>, Error> {
    let color = settings.color;
    let colour = (color.primaries.is_some() || color.transfer.is_some() || color.matrix.is_some())
        .then(|| Nclx {
            primaries: color.primaries.map_or(2, u16::from),
            transfer: color.transfer.map_or(2, u16::from),
            matrix: color.matrix.map_or(2, u16::from),
            full_range: color.full_range.unwrap_or(false),
        });
    let width = u16::try_from(config.width)
        .map_err(|_| encode_error("the encoder's stream is too wide for avc1".into()))?;
    let height = u16::try_from(config.height)
        .map_err(|_| encode_error("the encoder's stream is too tall for avc1".into()))?;
    avc1_sample_entry(width, height, &config.avcc, settings.sample_aspect, colour)
        .map_err(|e| encode_error(format!("the encoder's configuration: {e}")))
}

/// The track header's presentation size, 16.16 fixed point: the width
/// stretched by the sample aspect ratio, as FFmpeg writes it.
fn presentation_size(settings: &EncoderSettings) -> Result<(u32, u32), Error> {
    let (n, d) = settings.sample_aspect.unwrap_or((1, 1));
    let width = ((u64::from(settings.width) * u64::from(n)) << 16) / u64::from(d.max(1));
    let height = u64::from(settings.height) << 16;
    match (u32::try_from(width), u32::try_from(height)) {
        (Ok(w), Ok(h)) => Ok((w, h)),
        _ => Err(encode_error(
            "the display width does not fit the track header".into(),
        )),
    }
}

/// The terms of the stream's time base, seconds per tick.
fn time_base_terms(time_base: Rational) -> Result<(u64, u64), Error> {
    match u64::try_from(time_base.num) {
        Ok(num) if num > 0 => Ok((num, time_base.den)),
        _ => Err(unsupported("the video stream has no time base")),
    }
}

/// A file of the transcode next to the output (the spool file, x264's
/// timecode file), removed when dropped. It is created new and kept open:
/// every write and read goes through this handle, never through the path
/// again, so a link put in its place cannot redirect them.
#[derive(Debug)]
pub(crate) struct Spool {
    path: PathBuf,
    file: File,
}

impl Spool {
    /// A new file `.{name}.coreav-{pid}.{kind}` next to `output`, the name
    /// shortened to fit 255 bytes, its path absolute (the encoder reads the
    /// timecode file from it).
    pub(crate) fn create(output: &Path, kind: &str) -> Result<Self, Error> {
        let name = output
            .file_name()
            .map_or_else(|| "output".into(), |n| n.to_string_lossy().into_owned());
        let suffix = format!(".coreav-{}.{kind}", std::process::id());
        let mut end = name.len().min(255usize.saturating_sub(suffix.len() + 1));
        while !name.is_char_boundary(end) {
            end = end.saturating_sub(1);
        }
        let kept = name.get(..end).unwrap_or_default();
        let path = std::path::absolute(output.with_file_name(format!(".{kept}{suffix}")))
            .map_err(|e| Error::Spool(e.kind()))?;
        let mut options = File::options();
        options.read(true).write(true).create_new(true);
        #[cfg(unix)]
        std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
        let file = options.open(&path).map_err(|e| Error::Spool(e.kind()))?;
        Ok(Self { path, file })
    }

    /// Another handle to the same open file.
    pub(crate) fn handle(&self) -> Result<File, Error> {
        self.file.try_clone().map_err(|e| Error::Spool(e.kind()))
    }

    fn writer(&self) -> Result<BufWriter<File>, Error> {
        self.handle().map(|f| BufWriter::with_capacity(1 << 20, f))
    }
}

impl Drop for Spool {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.path);
    }
}

/// One picture in the spool file.
#[derive(Clone, Copy, Debug)]
struct Spooled {
    size: u32,
    idr: bool,
    presentation: u64,
}

/// The encoder's output on its reader thread: through the Annex B reader
/// into the spool file.
struct SpoolSink {
    reader: AnnexBReader,
    sent: Arc<AtomicU64>,
    file: BufWriter<File>,
    bytes: u64,
    max_bytes: u64,
    pictures: Vec<Spooled>,
}

/// What the encoder wrote, once it finished.
struct Encoded {
    config: annexb::Config,
    pictures: Vec<Spooled>,
}

impl SpoolSink {
    fn new(spool: &Spool, sent: Arc<AtomicU64>, options: &TranscodeOptions) -> Result<Self, Error> {
        let limits = annexb::Limits {
            max_nal_unit_bytes: usize::try_from(options.isobmff_limits.max_packet_bytes)
                .unwrap_or(usize::MAX),
            max_access_unit_bytes: usize::try_from(options.isobmff_limits.max_packet_bytes)
                .unwrap_or(usize::MAX),
            max_pictures: 0,
            ..annexb::Limits::default()
        };
        Ok(Self {
            reader: AnnexBReader::new(limits),
            sent,
            file: spool.writer()?,
            bytes: 0,
            max_bytes: options.max_spool_bytes,
            pictures: Vec::new(),
        })
    }

    /// Moves the pictures the reader has finished to the spool file.
    fn drain(&mut self) -> Result<(), coreav_decode::Error> {
        while let Some(picture) = self.reader.pop() {
            let size = u32::try_from(picture.data.len())
                .map_err(|_| sink_error(ErrorKind::Limit, "an encoded picture over 4 GiB"))?;
            self.bytes = self.bytes.saturating_add(u64::from(size));
            if self.bytes > self.max_bytes {
                return Err(sink_error(
                    ErrorKind::Limit,
                    "the encoded video is larger than the spool file limit",
                ));
            }
            self.file
                .write_all(&picture.data)
                .map_err(|e| sink_error(ErrorKind::Io, &format!("spool file: {}", e.kind())))?;
            self.pictures.push(Spooled {
                size,
                idr: picture.idr,
                presentation: picture.presentation,
            });
        }
        Ok(())
    }

    /// Ends the stream: its last pictures, the file flushed and closed, and
    /// the checks that it is one picture for each of the `frames` sent.
    fn close(mut self, frames: u64) -> Result<Encoded, Error> {
        self.reader.set_max_pictures(frames);
        self.reader
            .finish()
            .map_err(|e| encode_error(format!("the encoder's output: {e}")))?;
        self.drain().map_err(Error::Encode)?;
        self.file.flush().map_err(|e| Error::Spool(e.kind()))?;
        let pictures = self.pictures;
        if u64::try_from(pictures.len()).ok() != Some(frames) {
            return Err(encode_error(format!(
                "the encoder returned {} pictures for {frames} frames",
                pictures.len()
            )));
        }
        let config = self
            .reader
            .config()
            .cloned()
            .ok_or_else(|| encode_error("the encoder's output has no coded picture".into()))?;
        Ok(Encoded { config, pictures })
    }
}

fn sink_error(kind: ErrorKind, message: &str) -> coreav_decode::Error {
    coreav_decode::Error::new(kind, message)
}

impl Sink for SpoolSink {
    fn write(&mut self, bytes: &[u8]) -> Result<bool, coreav_decode::Error> {
        let before = self.reader.pictures();
        self.reader
            .set_max_pictures(self.sent.load(Ordering::SeqCst));
        self.reader.push(bytes).map_err(|e| {
            coreav_decode::Error::new(ErrorKind::Backend, format!("the encoder's output: {e}"))
        })?;
        self.drain()?;
        Ok(self.reader.pictures() > before)
    }
}

#[cfg(test)]
mod tests {
    #[cfg(feature = "h264-native")]
    #[test]
    fn native_h264_geometry_and_timing_are_exact_not_snapped() {
        use super::{native_interval, native_size};
        use coreav_isobmff::Rational;
        for (w, h) in [(16, 16), (1920, 1080), (18, 34)] {
            assert!(native_size(w, h));
        }
        for (w, h) in [
            (14, 16),
            (16, 1082),
            (1922, 1080),
            (17, 16),
            (16, 17),
            (3840, 2160),
        ] {
            assert!(!native_size(w, h));
        }
        let time_base = Rational::new(1, 15360).unwrap();
        let rate = FrameRate { num: 30, den: 1 };
        assert!(native_interval(512, time_base, rate));
        for ticks in [-1, 0, 511, 513, i128::MAX] {
            assert!(!native_interval(ticks, time_base, rate));
        }
        assert!(!native_interval(
            1,
            Rational::new(1001, 30000).unwrap(),
            rate
        ));
    }
    use super::*;

    #[test]
    fn a_stream_reorders_what_it_declares_or_the_most_h264_allows() {
        let record = |sps: &[u8]| coreav_decode::CodecConfig {
            kind: coreav_decode::ConfigKind::Avcc,
            data: [&[1, 100, 0, 10, 0xff, 0xe1, 0, sps.len() as u8], sps].concat(),
        };
        let two = [
            0x67, 0x64, 0x00, 0x0a, 0xac, 0xd9, 0x44, 0x7b, 0x01, 0x10, 0x00, 0x00, 0x03, 0x00,
            0x10, 0x00, 0x00, 0x03, 0x01, 0x40, 0xf1, 0x22, 0x59, 0x60,
        ];
        let none = [
            0x67, 0x64, 0x00, 0x0a, 0xac, 0xb2, 0x08, 0xf6, 0x02, 0x20, 0x00, 0x00, 0x03, 0x00,
            0x20, 0x00, 0x00, 0x03, 0x02, 0x81, 0xe2, 0x44, 0xc9,
        ];
        assert_eq!(most_reordered(Some(&record(&two))), 2);
        assert_eq!(most_reordered(Some(&record(&none))), 0);
        assert_eq!(most_reordered(Some(&record(&two[..18]))), 16);
        assert_eq!(most_reordered(None), 16);
        // Without a declaration: 1280x720 at level 3.1, 1920x1080 at level 4
        // and 64x48 at level 1.2.
        let hd = [0x27, 0x64, 0x00, 0x1f, 0xac, 0x56, 0x80, 0x50, 0x05, 0xb9];
        let full_hd = [
            0x27, 0x42, 0x00, 0x28, 0xab, 0x40, 0x3c, 0x01, 0x13, 0xf2, 0xa0,
        ];
        let small = [
            0x27, 0x64, 0x00, 0x0c, 0xac, 0x56, 0x83, 0x0d, 0xe0, 0x41, 0x86, 0x50,
        ];
        assert_eq!(most_reordered(Some(&record(&hd))), 5);
        assert_eq!(most_reordered(Some(&record(&full_hd))), 4);
        assert_eq!(most_reordered(Some(&record(&small))), 16);
        // The 1280x720 set with 8 reference frames, and with picture order
        // count type 2.
        let references = [
            0x27, 0x64, 0x00, 0x1f, 0xac, 0x56, 0x24, 0x05, 0x00, 0x5b, 0x90,
        ];
        let in_order = [0x27, 0x64, 0x00, 0x1f, 0xac, 0x4d, 0x00, 0xa0, 0x0b, 0x72];
        assert_eq!(most_reordered(Some(&record(&references))), 8);
        assert_eq!(most_reordered(Some(&record(&in_order))), 0);
        let mut intra = hd;
        intra[2] = 0x10;
        assert_eq!(most_reordered(Some(&record(&intra))), 0);
        let mut unknown_level = hd;
        unknown_level[3] = 7;
        assert_eq!(most_reordered(Some(&record(&unknown_level))), 16);
    }

    #[test]
    fn native_matroska_retry_keeps_io_and_malformed_errors_terminal() {
        assert!(matches!(
            native_matroska_error(coreav_mkv::Error::Unsupported {
                reason: "rounded presentation times collide",
            }),
            Error::NativeIneligible(_)
        ));
        for error in [
            coreav_mkv::Error::Io(std::io::ErrorKind::UnexpectedEof),
            coreav_mkv::Error::InvalidElement {
                offset: 0,
                id: 0,
                reason: "invalid block",
            },
            coreav_mkv::Error::Overflow { offset: 0 },
        ] {
            assert!(matches!(native_matroska_error(error), Error::Matroska(_)));
        }
    }

    #[cfg(feature = "h264-native")]
    fn bx(kind: &[u8; 4], body: &[u8]) -> Vec<u8> {
        let size = u32::try_from(body.len() + 8).unwrap();
        [&size.to_be_bytes()[..], kind, body].concat()
    }
    #[cfg(feature = "h264-native")]
    fn full(kind: &[u8; 4], flags: u32, body: &[u8]) -> Vec<u8> {
        bx(kind, &[&flags.to_be_bytes()[..], body].concat())
    }
    #[cfg(feature = "h264-native")]
    fn words(values: &[u32]) -> Vec<u8> {
        values.iter().flat_map(|v| v.to_be_bytes()).collect()
    }

    /// A 16x16 H.264 MP4 of `frames` frames, each a tick long and of 8 zero
    /// bytes.
    #[cfg(feature = "h264-native")]
    fn movie(timescale: u32, frames: u32) -> Vec<u8> {
        let mut entry = vec![0u8; 6];
        entry.extend_from_slice(&1u16.to_be_bytes());
        entry.extend_from_slice(&[0u8; 16]);
        entry.extend_from_slice(&[0, 16, 0, 16]);
        entry.extend_from_slice(&[0u8; 50]);
        entry.extend_from_slice(&bx(b"avcC", &[1, 66, 0, 30, 0xff, 0xe0, 0]));
        let mut tkhd = words(&[0, 0, 1, 0, frames]);
        tkhd.extend_from_slice(&[0u8; 16]);
        tkhd.extend_from_slice(&words(&[0x10000, 0, 0, 0, 0x10000, 0, 0, 0, 0x4000_0000]));
        tkhd.extend_from_slice(&words(&[16 << 16, 16 << 16]));
        let mut hdlr = words(&[0]);
        hdlr.extend_from_slice(b"vide");
        hdlr.extend_from_slice(&[0u8; 13]);
        let dref = full(b"dref", 0, &[words(&[1]), full(b"url ", 1, &[])].concat());
        let stbl = [
            full(b"stsd", 0, &[words(&[1]), bx(b"avc1", &entry)].concat()),
            full(b"stts", 0, &words(&[1, frames, 1])),
            full(b"stsc", 0, &words(&[1, 1, frames, 1])),
            full(b"stsz", 0, &words(&[8, frames])),
            full(b"stco", 0, &words(&[1, 0])),
        ]
        .concat();
        let minf = [
            full(b"vmhd", 1, &[0; 8]),
            bx(b"dinf", &dref),
            bx(b"stbl", &stbl),
        ]
        .concat();
        let mdia = [
            full(
                b"mdhd",
                0,
                &[words(&[0, 0, timescale, frames]), vec![0x55, 0xc4, 0, 0]].concat(),
            ),
            full(b"hdlr", 0, &hdlr),
            bx(b"minf", &minf),
        ]
        .concat();
        let trak = bx(
            b"trak",
            &[full(b"tkhd", 3, &tkhd), bx(b"mdia", &mdia)].concat(),
        );
        let mut mvhd = words(&[0, 0, timescale, frames]);
        mvhd.extend_from_slice(&[0u8; 76]);
        mvhd.extend_from_slice(&words(&[2]));
        let ftyp = bx(b"ftyp", b"isom\0\0\x02\0isom");
        let moov = bx(b"moov", &[full(b"mvhd", 0, &mvhd), trak].concat());
        let offset = u32::try_from(ftyp.len() + moov.len() + 8).unwrap();
        let moov = moov
            .windows(4)
            .position(|w| w == b"stco")
            .map(|at| {
                let mut moov = moov.clone();
                moov[at + 12..at + 16].copy_from_slice(&offset.to_be_bytes());
                moov
            })
            .unwrap();
        [ftyp, moov, bx(b"mdat", &vec![0u8; frames as usize * 8])].concat()
    }

    #[cfg(feature = "h264-native")]
    fn blank(pts: Option<i64>) -> Frame {
        let format = coreav_frame::PixelFormat::YUV420P;
        Frame {
            pts,
            color: coreav_frame::ColorInfo::default(),
            pixels: coreav_frame::Picture::zeroed(16, 16, format)
                .unwrap()
                .into(),
        }
    }

    /// Gives a blank 16x16 frame for each packet after `each`, and none from
    /// the packet at `stuck` on.
    #[cfg(feature = "h264-native")]
    struct Slow {
        each: Duration,
        stuck: Option<usize>,
    }

    #[cfg(feature = "h264-native")]
    struct SlowDecoder {
        each: Duration,
        stuck: Option<usize>,
        packets: usize,
        ready: std::collections::VecDeque<Frame>,
        info: coreav_decode::DecoderInfo,
    }

    #[cfg(feature = "h264-native")]
    impl Backend for Slow {
        fn kind(&self) -> coreav_decode::BackendKind {
            coreav_decode::BackendKind::Native
        }
        fn supports(
            &self,
            _: &coreav_decode::StreamConfig,
            _: &coreav_decode::StreamTraits,
        ) -> coreav_decode::Support {
            coreav_decode::Support::Yes
        }
        fn open(
            &self,
            _: &coreav_decode::StreamConfig,
            _: &coreav_decode::Limits,
        ) -> Result<Box<dyn coreav_decode::Decoder>, coreav_decode::Error> {
            Ok(Box::new(SlowDecoder {
                each: self.each,
                stuck: self.stuck,
                packets: 0,
                ready: std::collections::VecDeque::new(),
                info: coreav_decode::DecoderInfo {
                    backend: coreav_decode::BackendKind::Native,
                    isolation: coreav_decode::Isolation::InProcess,
                    decoder: "slow".into(),
                },
            }))
        }
    }

    #[cfg(feature = "h264-native")]
    impl coreav_decode::Decoder for SlowDecoder {
        fn send_packet(
            &mut self,
            packet: &coreav_decode::Packet<'_>,
        ) -> Result<(), coreav_decode::Error> {
            std::thread::sleep(self.each);
            if self.stuck.is_none_or(|stuck| self.packets < stuck) {
                self.ready.push_back(blank(packet.pts));
            }
            self.packets += 1;
            Ok(())
        }
        fn send_eof(&mut self) -> Result<(), coreav_decode::Error> {
            Ok(())
        }
        fn receive_frame(&mut self) -> Result<Option<Frame>, coreav_decode::Error> {
            Ok(self.ready.pop_front())
        }
        fn info(&self) -> &coreav_decode::DecoderInfo {
            &self.info
        }

        fn hold(&mut self, work: &mut dyn FnMut() -> Duration) {
            work();
        }
    }

    #[cfg(feature = "h264-native")]
    #[test]
    fn an_encode_ends_only_after_a_time_without_progress() {
        let patience = Duration::from_secs(2);
        let data = movie(25, 12);
        let output =
            std::env::temp_dir().join(format!("coreav-progress-{}.mp4", std::process::id()));
        let encode = |stuck, time| {
            let options = TranscodeOptions {
                native_h264: Some(crate::native_h264::NativeH264::new(
                    crate::native_h264::RateMode::Crf(23),
                )),
                timeout: patience,
                time,
                ..TranscodeOptions::default()
            };
            let each = Duration::from_millis(300);
            let source = coreav_isobmff::SliceSource::new(&data);
            let backend = Slow { each, stuck };
            let mut file = Vec::new();
            let kind = SourceKind::Mp4;
            transcode(
                source,
                kind,
                &options,
                &[&backend],
                None,
                &output,
                &mut file,
            )
            .map(|done| done.video.frames)
        };
        let limit = || Some(TimeLimit::progress(patience).unwrap());
        assert_eq!(encode(None, limit()).unwrap(), 12);
        for (stuck, time) in [(Some(2), limit()), (None, None)] {
            let ended = encode(stuck, time);
            assert!(
                matches!(&ended, Err(Error::Decode(e)) if e.kind == ErrorKind::Timeout),
                "{stuck:?}: {ended:?}"
            );
        }
    }

    /// Counts the reads from `packets` on, and waits before the first `slow`.
    #[cfg(feature = "h264-native")]
    struct SlowPackets<'a> {
        file: coreav_isobmff::SliceSource<'a>,
        packets: u64,
        slow: u64,
        each: Duration,
        read: &'a AtomicU64,
    }

    #[cfg(feature = "h264-native")]
    impl Source for SlowPackets<'_> {
        fn len(&mut self) -> Result<u64, coreav_isobmff::Error> {
            self.file.len()
        }
        fn read_exact_at(
            &mut self,
            offset: u64,
            bytes: &mut [u8],
        ) -> Result<(), coreav_isobmff::Error> {
            if offset >= self.packets {
                if self.read.fetch_add(1, Ordering::Relaxed) < self.slow {
                    std::thread::sleep(self.each);
                }
            }
            self.file.read_exact_at(offset, bytes)
        }
    }

    #[cfg(feature = "h264-native")]
    #[test]
    fn a_look_for_orientation_messages_ends_at_the_limit() {
        const PACKETS: u64 = 12;
        let patience = Duration::from_secs(1);
        let mut data = movie(25, 12);
        // NAL unit lengths of one byte, and half a turn in every packet.
        let record = (data.windows(5)).position(|bytes| bytes == [1, 66, 0, 30, 0xff]);
        data[record.unwrap() + 4] = 0xfc;
        let packets = data.len() - 12 * 8;
        for packet in data[packets..].chunks_mut(8) {
            packet.copy_from_slice(&[6, 6, 47, 3, 0x10, 0, 0x14, 0]);
        }
        let output = std::env::temp_dir().join(format!("coreav-turn-{}.mp4", std::process::id()));
        let encode = |time| {
            let options = TranscodeOptions {
                native_h264: Some(crate::native_h264::NativeH264::new(
                    crate::native_h264::RateMode::Crf(23),
                )),
                rotation: Rotation::Applied,
                timeout: patience,
                time,
                ..TranscodeOptions::default()
            };
            let read = AtomicU64::new(0);
            let source = SlowPackets {
                file: coreav_isobmff::SliceSource::new(&data),
                packets: packets as u64,
                // The first packet is read once before.
                slow: PACKETS + 1,
                each: Duration::from_millis(150),
                read: &read,
            };
            let backend = Slow {
                each: Duration::ZERO,
                stuck: None,
            };
            let done = transcode(
                source,
                SourceKind::Mp4,
                &options,
                &[&backend],
                None,
                &output,
                &mut Vec::new(),
            );
            (done.map(|done| done.video.frames), read.into_inner())
        };
        let (ended, read) = encode(None);
        assert!(
            matches!(&ended, Err(Error::Decode(e)) if e.kind == ErrorKind::Timeout),
            "{ended:?}"
        );
        assert!(read < PACKETS, "{read}");
        // Every packet looked at is progress.
        let (ended, read) = encode(Some(TimeLimit::progress(patience).unwrap()));
        assert_eq!(ended.unwrap(), PACKETS);
        assert!(read >= 2 * PACKETS, "{read}");
    }

    /// x264 gives most pictures after its last frame, and the reader holds
    /// them until the period ends.
    #[cfg(unix)]
    #[test]
    fn pictures_that_start_after_the_last_frame_are_progress() {
        use crate::encoder::Process;
        const PICTURES: u64 = 12;
        let dir = std::env::temp_dir().join(format!("coreav-flush-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        for (at, part) in annexb::tests::one_period(PICTURES).iter().enumerate() {
            std::fs::write(dir.join(format!("{at:02}")), part).unwrap();
        }
        let encode = |script: &str, frames: u64| {
            let spool = Spool::create(&dir.join(format!("{frames}.mp4")), "spool").unwrap();
            let sent = Arc::new(AtomicU64::new(frames));
            let sink = SpoolSink::new(&spool, sent, &TranscodeOptions::default()).unwrap();
            let script = format!("cd '{}'; cat >/dev/null; {script}", dir.display());
            let program = Path::new("/bin/sh");
            let started = Instant::now();
            let mut process = Process::spawn(
                "a stand-in",
                "frames",
                coreav_worker::exec::direct_command(program, &["-c".into(), script.into()]),
                program,
                TimeLimit::progress(Duration::from_secs(1)).unwrap(),
                sink,
            )
            .unwrap();
            process.enqueue(vec![0; 1 << 10]).unwrap();
            let ended = process.finish();
            let pictures = ended.map(|sink| sink.close(frames).unwrap().pictures.len());
            (started.elapsed(), pictures)
        };
        let flush = "for f in ??; do cat $f; sleep 0.3; done";
        let (time, pictures) = encode(flush, PICTURES);
        assert_eq!(pictures.unwrap(), 12);
        assert!(time > Duration::from_secs(3), "{time:?}");
        // No more pictures count than there were frames.
        let error = encode(flush, 4).1.unwrap_err();
        assert_eq!(error.kind, ErrorKind::Backend, "{error}");
        // The bytes of a picture that has started are no progress.
        let zeros = "cat 00; for i in $(seq 60); do printf '\\000'; sleep 0.2; done";
        let error = encode(zeros, PICTURES).1.unwrap_err();
        assert_eq!(error.kind, ErrorKind::Timeout, "{error}");
        std::fs::remove_dir_all(dir).unwrap();
    }

    /// Packets alone are no progress, however many the source has.
    #[cfg(feature = "h264-native")]
    #[test]
    fn an_ffv1_encode_without_frames_ends_at_the_limit() {
        let data = movie(25, 12);
        let output = std::env::temp_dir().join(format!("coreav-ffv1-{}.mkv", std::process::id()));
        let encode = |stuck| {
            let options = crate::ffv1::Options {
                progressive: true,
                time: Some(TimeLimit::progress(Duration::from_secs(2)).unwrap()),
                ..crate::ffv1::Options::default()
            };
            let each = Duration::from_millis(300);
            let source = coreav_isobmff::SliceSource::new(&data);
            let backend = Slow { each, stuck };
            crate::ffv1::transcode(source, &options, &[&backend], &output, Vec::new())
        };
        encode(None).unwrap();
        let ended = encode(Some(2)).unwrap_err();
        assert!(matches!(ended, crate::ffv1::Error::Timeout), "{ended:?}");
    }

    /// The native decoder's frames may need cutting, so every keyframe's header
    /// is read before the encode.
    #[cfg(feature = "h264-native")]
    #[test]
    fn a_look_for_several_sizes_ends_at_the_limit() {
        const PACKETS: u64 = 12;
        let patience = Duration::from_secs(1);
        let data = movie(25, 12);
        let output = std::env::temp_dir().join(format!("coreav-sizes-{}", std::process::id()));
        let encode = |ffv1, time| {
            let time = Some(time);
            let read = AtomicU64::new(0);
            let source = SlowPackets {
                file: coreav_isobmff::SliceSource::new(&data),
                packets: data.len() as u64 - 8 * PACKETS,
                // The first packet is read once before.
                slow: PACKETS + 1,
                each: Duration::from_millis(150),
                read: &read,
            };
            let backends: &[&dyn Backend] = &[&Slow {
                each: Duration::ZERO,
                stuck: None,
            }];
            let late = if ffv1 {
                let options = crate::ffv1::Options {
                    progressive: true,
                    time,
                    ..crate::ffv1::Options::default()
                };
                match crate::ffv1::transcode(source, &options, backends, &output, Vec::new()) {
                    Ok(_) => false,
                    Err(crate::ffv1::Error::Timeout) => true,
                    Err(error) => panic!("{error}"),
                }
            } else {
                let options = TranscodeOptions {
                    native_h264: Some(crate::native_h264::NativeH264::new(
                        crate::native_h264::RateMode::Crf(23),
                    )),
                    time,
                    ..TranscodeOptions::default()
                };
                let kind = SourceKind::Mp4;
                let mut file = Vec::new();
                match transcode(source, kind, &options, backends, None, &output, &mut file) {
                    Ok(done) => {
                        assert_eq!(done.video.frames, PACKETS);
                        false
                    }
                    Err(Error::Decode(e)) if e.kind == ErrorKind::Timeout => true,
                    Err(error) => panic!("{error}"),
                }
            };
            (late, read.into_inner())
        };
        for ffv1 in [false, true] {
            let (late, read) = encode(ffv1, TimeLimit::from(Instant::now() + patience));
            assert!(late && read < PACKETS, "{ffv1} {late} {read}");
            // Every keyframe looked at is progress.
            let (late, read) = encode(ffv1, TimeLimit::progress(patience).unwrap());
            assert!(!late && read > PACKETS, "{ffv1} {late} {read}");
        }
    }

    /// Takes `waits` as long as the clock lasts, each in one write.
    #[cfg(feature = "h264-native")]
    struct Stalled {
        time: TimeLimit,
        waits: std::ops::Range<usize>,
        writes: usize,
    }

    #[cfg(feature = "h264-native")]
    impl Write for Stalled {
        fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
            while self.waits.contains(&self.writes) && !self.time.reached() {
                std::thread::sleep(Duration::from_millis(10));
            }
            self.writes += 1;
            Ok(bytes.len())
        }

        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    /// A write that outlasts the clock ends the encode, unless it was the last:
    /// the output is complete then.
    #[cfg(feature = "h264-native")]
    #[test]
    fn the_clock_runs_until_the_output_is_complete() {
        let data = movie(25, 12);
        let output = std::env::temp_dir().join(format!("coreav-mux-{}.mp4", std::process::id()));
        let written = |waits: std::ops::Range<usize>| {
            let time = TimeLimit::progress(Duration::from_secs(2)).unwrap();
            let options = TranscodeOptions {
                native_h264: Some(crate::native_h264::NativeH264::new(
                    crate::native_h264::RateMode::Crf(23),
                )),
                time: Some(time.clone()),
                ..TranscodeOptions::default()
            };
            let mut out = Stalled {
                time: time.clone(),
                waits,
                writes: 0,
            };
            let backend = Slow {
                each: Duration::ZERO,
                stuck: None,
            };
            let source = coreav_isobmff::SliceSource::new(&data);
            let backends: [&dyn Backend; 1] = [&backend];
            let done = transcode(
                source,
                SourceKind::Mp4,
                &options,
                &backends,
                None,
                &output,
                &mut out,
            );
            (done.map(|_| out.writes), time.reached())
        };
        let writes = written(0..0).0.unwrap();
        assert!(writes > 2, "{writes}");
        for stalled in [0, writes - 2] {
            let Err(Error::Decode(error)) = written(stalled..stalled + 1).0 else {
                panic!("write {stalled} of {writes} was slow and the encode went on");
            };
            assert_eq!(error.kind, ErrorKind::Timeout);
        }
        let (done, late) = written(writes - 1..writes);
        assert_eq!((done.unwrap(), late), (writes, true));
    }

    #[cfg(feature = "h264-native")]
    #[test]
    fn native_matroska_cadence_is_refused_before_the_decoder_opens() {
        use coreav_decode::{BackendKind, Decoder, Limits, StreamConfig, StreamTraits, Support};
        use std::sync::atomic::AtomicUsize;
        struct Opens(AtomicUsize);
        impl Backend for Opens {
            fn kind(&self) -> BackendKind {
                BackendKind::Native
            }
            fn supports(&self, _: &StreamConfig, _: &StreamTraits) -> Support {
                Support::Yes
            }
            fn open(
                &self,
                _: &StreamConfig,
                _: &Limits,
            ) -> Result<Box<dyn Decoder>, coreav_decode::Error> {
                self.0.fetch_add(1, Ordering::SeqCst);
                Err(sink_error(ErrorKind::Unsupported, "counted"))
            }
        }
        let output =
            std::env::temp_dir().join(format!("coreav-native-cadence-{}.mkv", std::process::id()));
        for (timescale, doc_type, refused) in [
            (1001, Some(coreav_mkv::DocType::Matroska), true),
            (1000, Some(coreav_mkv::DocType::Matroska), false),
            (1001, None, false),
        ] {
            let data = movie(timescale, 4);
            let backend = Opens(AtomicUsize::new(0));
            let options = TranscodeOptions {
                native_h264: Some(crate::native_h264::NativeH264::new(
                    crate::native_h264::RateMode::Crf(23),
                )),
                matroska_output: doc_type,
                ..TranscodeOptions::default()
            };
            let result = transcode(
                coreav_isobmff::SliceSource::new(&data),
                SourceKind::Mp4,
                &options,
                &[&backend],
                None,
                &output,
                Vec::new(),
            );
            let opened = backend.0.load(Ordering::SeqCst);
            if refused {
                assert!(
                    matches!(result, Err(Error::NativeIneligible(_))),
                    "{timescale}: {result:?}"
                );
                assert_eq!(opened, 0, "{timescale}");
            } else {
                assert!(
                    matches!(result, Err(Error::Decode(_))),
                    "{timescale} {doc_type:?}: {result:?}"
                );
                assert_eq!(opened, 1, "{timescale} {doc_type:?}");
            }
        }
        for (keyint, taken) in [(10, false), (250, true)] {
            let backend = Opens(AtomicUsize::new(0));
            let options = TranscodeOptions {
                native_h264: Some(crate::native_h264::NativeH264::new(
                    crate::native_h264::RateMode::Crf(23),
                )),
                keyint: Some(keyint),
                ..TranscodeOptions::default()
            };
            let result = transcode(
                coreav_isobmff::SliceSource::new(&movie(1000, 4)),
                SourceKind::Mp4,
                &options,
                &[&backend],
                None,
                &output,
                Vec::new(),
            );
            assert_eq!(
                matches!(result, Err(Error::Unsupported(_))),
                !taken,
                "{keyint}: {result:?}"
            );
            assert_eq!(backend.0.load(Ordering::SeqCst), usize::from(taken));
        }
    }

    #[cfg(feature = "h264-native")]
    #[test]
    fn native_clock_uses_exact_positive_rationals_and_last_duration() {
        for (num, den) in [(25, 1), (24000, 1001), (30000, 1001), (1000, 33)] {
            let time_base = Rational::new(i128::from(den), u64::from(num)).unwrap();
            for times in [
                &[0, 1, 2][..],
                &[90, 91, 92][..],
                &[-3, -2, -1][..],
                &[17][..],
            ] {
                let found = native_rate(times, Some(1), time_base).unwrap();
                assert_eq!((found.num, found.den), (num, den));
                assert!(native_interval(1, time_base, found));
            }
            assert!(native_rate(&[0, 1, 2], None, time_base).is_ok());
        }
        let time_base = Rational::new(1, 30000).unwrap();
        for (times, duration) in [
            (&[][..], None),
            (&[0][..], None),
            (&[0][..], Some(0)),
            (&[0, 0, 1][..], Some(1)),
            (&[0, 1001, 2003][..], Some(1001)),
            (&[0, 1001, 2002][..], Some(1002)),
            (&[0, 1001][..], Some(0)),
            (&[i64::MIN, i64::MAX][..], None),
        ] {
            assert!(matches!(
                native_rate(times, duration, time_base),
                Err(Error::NativeIneligible(_))
            ));
        }
        assert!(native_rate(&[0, 33, 67, 100], Some(33), Rational::new(1, 1000).unwrap()).is_err());
        assert!(native_rate(&[0, 1], Some(1), Rational::new(-1, 1000).unwrap()).is_err());
        assert!(native_rate(&[0, 1], Some(1), Rational::new(1, u64::MAX).unwrap()).is_err());
        assert!(
            native_rate(
                &[0, 1],
                Some(1),
                Rational::new(1, u64::from(u32::MAX)).unwrap()
            )
            .is_err()
        );
        let wire_limit = native_rate(
            &[0, 2],
            Some(2),
            Rational::new(1, u64::from(u32::MAX)).unwrap(),
        )
        .unwrap();
        assert_eq!((wire_limit.num, wire_limit.den), (u32::MAX, 2));
        assert!(
            native_rate(
                &[i64::MIN, i64::MAX],
                Some(u64::MAX),
                Rational::new(i128::MAX, u64::MAX).unwrap()
            )
            .is_err()
        );
        let slow = native_rate(
            &[0, 3_000_000_000],
            Some(3_000_000_000),
            Rational::new(1, 1_000_000_000).unwrap(),
        )
        .unwrap();
        assert_eq!((slow.num, slow.den), (1, 3));
        assert!(
            native_rate(
                &[0, 5_000_000_000],
                Some(5_000_000_000),
                Rational::new(1, 1_000_000_000).unwrap()
            )
            .is_err()
        );
    }

    #[test]
    fn invalid_crop_options_refuse_before_source_access() {
        struct Unread;
        impl Source for Unread {
            fn len(&mut self) -> Result<u64, coreav_isobmff::Error> {
                panic!("source accessed")
            }
            fn read_exact_at(&mut self, _: u64, _: &mut [u8]) -> Result<(), coreav_isobmff::Error> {
                panic!("source accessed")
            }
        }
        let crop = Rect {
            x: 0,
            y: 0,
            width: 32,
            height: 24,
        };
        for (options, why) in [
            (
                TranscodeOptions {
                    crop: Some(crop),
                    one_size: true,
                    scale: crate::parse_scale("32:24"),
                    ..Default::default()
                },
                "a crop beside a scale",
            ),
            (
                TranscodeOptions {
                    crop: Some(crop),
                    ..Default::default()
                },
                "a crop of frames whose size may change",
            ),
            (
                TranscodeOptions {
                    crop: Some(Rect { width: 31, ..crop }),
                    one_size: true,
                    ..Default::default()
                },
                "a crop needs positive even dimensions and even offsets",
            ),
            (
                TranscodeOptions {
                    crop: Some(Rect { width: 0, ..crop }),
                    one_size: true,
                    ..Default::default()
                },
                "a crop needs positive even dimensions and even offsets",
            ),
        ] {
            let result = transcode(
                Unread,
                SourceKind::Mp4,
                &options,
                &[],
                None,
                Path::new("unused"),
                Vec::new(),
            );
            assert!(matches!(result, Err(Error::Unsupported(message)) if message == why));
        }
    }

    fn rate(num: u128, den: u128) -> (u32, u32) {
        let r = snap(num, den);
        (r.num, r.den)
    }

    #[test]
    fn rates_snap_to_integer_and_ntsc_rates() {
        assert_eq!(rate(25, 1), (25, 1));
        assert_eq!(rate(30_000, 1001), (30_000, 1001));
        assert_eq!(rate(24_000, 1001), (24_000, 1001));
        assert_eq!(rate(60_000, 1001), (60_000, 1001));
        // Within 0.1% of 30: 30.02.
        assert_eq!(rate(3002, 100), (30, 1));
        // 29.97 itself is nearer 30000/1001 than 30.
        assert_eq!(rate(2997, 100), (30_000, 1001));
        // The vfr.mp4 fixture: 33 frames over 1.8 s, 55/3.
        assert_eq!(rate(55, 3), (55, 3));
        // Far from both: the rate itself, reduced.
        assert_eq!(rate(1250, 100), (25, 2));
        // Terms over 32 bits: thousandths.
        assert_eq!(rate(12_345_678_901_234, 1_000_000_000_007), (12_346, 1000));
    }

    #[test]
    fn the_encoder_budget_grows_with_the_frame() {
        let budget = 8 << 30;
        let settings = |w, h, depth, threads| EncoderSettings {
            threads: Some(threads),
            ..EncoderSettings::new(
                w,
                h,
                PixelFormat::Yuv {
                    chroma: coreav_frame::Chroma::Cs420,
                    depth,
                },
                FrameRate { num: 25, den: 1 },
            )
        };
        let host = Some(128 << 30);
        // 1080p keeps the decode budget.
        assert_eq!(
            encoder_memory(&settings(1920, 1080, 8, 12), budget, host),
            budget
        );
        // 8K at 12 threads: 49,766,400 bytes a frame, 320 frames and 1 GiB.
        assert_eq!(
            encoder_memory(&settings(7680, 4320, 8, 12), budget, host),
            49_766_400 * 320 + (1 << 30)
        );
        // At 10 bits, two bytes a sample.
        assert_eq!(
            encoder_memory(&settings(7680, 4320, 10, 12), budget, host),
            2 * 49_766_400 * 320 + (1 << 30)
        );
        // At most four times the budget,
        assert_eq!(
            encoder_memory(&settings(16_384, 16_384, 8, 12), budget, host),
            4 * budget
        );
        // half the host's memory (never below the budget),
        assert_eq!(
            encoder_memory(&settings(7680, 4320, 8, 12), budget, Some(24 << 30)),
            12 << 30
        );
        assert_eq!(
            encoder_memory(&settings(7680, 4320, 8, 12), budget, Some(16 << 30)),
            budget
        );
        // or twice the budget where the host's memory is unknown.
        assert_eq!(
            encoder_memory(&settings(16_384, 16_384, 8, 12), budget, None),
            2 * budget
        );
    }

    #[test]
    fn pacing_waits_for_frames_and_clears_a_stall() {
        let full = |stall| {
            let mut pace = Pace {
                sizes: VecDeque::new(),
                bytes: 0,
                cap: 1000,
                stall,
            };
            for _ in 0..=PACE_PACKETS {
                pace.sent(100);
            }
            pace
        };
        let far = Instant::now() + Duration::from_secs(60);
        // A frame on the third poll, presented: one packet retired.
        let mut pace = full(PACE_STALL);
        let mut polls = 0;
        let mut taken = Vec::new();
        pace.wait(
            far,
            || {
                polls += 1;
                Ok((polls >= 3).then_some(polls))
            },
            |f| {
                taken.push(f);
                Ok(true)
            },
        )
        .unwrap();
        assert_eq!(taken, [3]);
        assert!(!pace.full());
        // Frames of packets not presented retire nothing; a decoder that
        // gives nothing more clears the count after the stall.
        let mut pace = full(Duration::from_millis(20));
        let mut polls = 0;
        pace.wait(
            far,
            || {
                polls += 1;
                Ok((polls <= 2).then_some(()))
            },
            |()| Ok(false),
        )
        .unwrap();
        assert!(pace.sizes.is_empty() && pace.bytes == 0);
        // The deadline ends the wait.
        let mut pace = full(PACE_STALL);
        let past = Instant::now();
        assert!(pace.wait(past, || Ok(None::<()>), |()| Ok(true)).is_err());
    }

    #[test]
    fn the_decoded_bytes_cap_follows_the_packets() {
        let limits = coreav_decode::Limits::default();
        let hd = Some((1920, 1080));
        // A short stream keeps the configured cap.
        assert_eq!(decoded_bytes_cap(&limits, 2, hd), 4 << 30);
        // 3000 frames of 1080p: 1920 x 1080 x 6 bytes each.
        assert_eq!(decoded_bytes_cap(&limits, 3000, hd), 3000 * 1920 * 1080 * 6);
        // An undeclared size: max_frame_bytes a packet.
        assert_eq!(decoded_bytes_cap(&limits, 3000, None), 3000 * (512 << 20));
        assert_eq!(decoded_bytes_cap(&limits, usize::MAX, hd), u64::MAX);
    }

    #[test]
    fn pacing_waits_past_both_caps() {
        let mut pace = Pace {
            sizes: VecDeque::new(),
            bytes: 0,
            cap: 1000,
            stall: PACE_STALL,
        };
        for _ in 0..PACE_PACKETS {
            pace.sent(100);
        }
        // Over the bytes, not over the packets.
        assert!(!pace.full());
        pace.sent(100);
        assert!(pace.full());
        pace.received();
        assert!(!pace.full());
        // Many small packets: under the bytes.
        let mut small = Pace {
            sizes: VecDeque::new(),
            bytes: 0,
            cap: 1 << 20,
            stall: PACE_STALL,
        };
        for _ in 0..1000 {
            small.sent(10);
        }
        assert!(!small.full());
    }

    fn presented(pts: &[i64], last: u64) -> Presented {
        let times = pts.to_vec();
        Presented {
            pts: pts.iter().copied().collect(),
            distinct: times.clone(),
            durations: times.last().map(|t| (*t, last)).into_iter().collect(),
            last: times.last().copied().unwrap_or(0),
            sources: times.clone(),
            times,
        }
    }

    #[test]
    fn frames_are_even_only_within_the_rounding_to_ticks() {
        let rate = FrameRate { num: 60, den: 1 };
        let milliseconds = Rational { num: 1, den: 1000 };
        for (times, even) in [
            ([0, 17, 33, 50], true),
            ([0, 16, 34, 50], true),
            ([0, 18, 33, 50], false),
            ([0, 17, 33, 51], false),
        ] {
            let presented = presented(&times, 17);
            assert_eq!(presented.is_even(rate, milliseconds), even, "{times:?}");
            assert!(presented.follows(rate, milliseconds), "{times:?}");
        }
    }

    #[cfg(feature = "h264-native")]
    #[test]
    fn legacy_native_clock_keeps_only_preexisting_timing_defaults() {
        let time_base = Rational::new(1, 30).unwrap();
        for times in [&[0][..], &[0, 1, 2][..]] {
            let mut clock = presented(times, 1);
            clock.durations.clear();
            for aspect in [None, Some((1, 1)), Some((0, 1)), Some((1, 0))] {
                for hint in [
                    None,
                    Some(FrameRate { num: 30, den: 1 }),
                    Some(FrameRate { num: 60, den: 2 }),
                ] {
                    assert_eq!(
                        legacy_native_rate(&clock, time_base, aspect, hint).map(|r| (r.num, r.den)),
                        Some((30, 1))
                    );
                }
            }
            for hint in [
                FrameRate { num: 25, den: 1 },
                FrameRate { num: 0, den: 0 },
                FrameRate {
                    num: 1,
                    den: u32::MAX,
                },
            ] {
                assert!(legacy_native_rate(&clock, time_base, None, Some(hint)).is_none());
            }
            assert!(legacy_native_rate(&clock, time_base, Some((4, 3)), None).is_none());
            assert!(
                legacy_native_rate(&clock, Rational::new(1, 25).unwrap(), None, None).is_none()
            );
        }
        assert!(legacy_native_rate(&presented(&[0, 1, 2], 2), time_base, None, None).is_none());
        assert!(legacy_native_rate(&presented(&[0], 2), time_base, None, None).is_none());
        let strict = native_rate(&[0], Some(2), time_base).unwrap();
        assert_eq!((strict.num, strict.den), (15, 1));
        let strict = native_rate(&[0], Some(1), Rational::new(1, 25).unwrap()).unwrap();
        assert_eq!((strict.num, strict.den), (25, 1));
        let mut repeated = presented(&[0, 1, 2], 1);
        repeated.pts = [0].into_iter().collect();
        repeated.distinct = vec![0];
        repeated.last = 0;
        repeated.durations = [(0, 1)].into_iter().collect();
        assert_eq!(
            legacy_native_rate(&repeated, time_base, None, None).map(|r| (r.num, r.den)),
            Some((30, 1))
        );
    }

    #[test]
    fn repeated_times_move_one_tick() {
        // WebM blocks whose millisecond times repeat: kept, each one tick
        // after the frame before, until a gap takes the moves up.
        let send = |times: &[i64], next: &dyn Fn(i64) -> Option<i64>| {
            let mut last = None;
            let mut sent = Vec::new();
            for &pts in times {
                if let Some(time) = frame_time(last, pts, next(pts)) {
                    sent.push(time);
                    last = Some((pts, time));
                }
            }
            sent
        };
        // A burst at 9580, then 9929: kept, one tick apart.
        let times = [7863, 9580, 9580, 9580, 9929];
        let next = |pts| times.iter().copied().find(|t| *t > pts);
        assert_eq!(send(&times, &next), [7863, 9580, 9581, 9582, 9929]);
        // More frames than ticks (1,500 a second in milliseconds): a repeat
        // never reaches the next frame's own time, so the times do not
        // drift from the source's.
        let times = [0, 1, 1, 2, 3, 3, 4];
        let next = |pts| times.iter().copied().find(|t| *t > pts);
        assert_eq!(send(&times, &next), [0, 1, 2, 3, 4]);
        // The last time's repeats: no later frame to pass.
        let next = |pts| (pts < 10).then_some(10);
        assert_eq!(send(&[0, 10, 10, 10], &next), [0, 10, 11, 12]);
        // A time below the last one's is dropped.
        assert_eq!(frame_time(Some((9580, 9582)), 9579, Some(9929)), None);
        assert_eq!(frame_time(Some((i64::MAX, i64::MAX)), i64::MAX, None), None);
    }

    #[test]
    fn the_average_rate() {
        let tb = Rational::new(1, 12_800).unwrap();
        let cfr: Vec<i64> = (0..50).map(|n| n * 512).collect();
        let r = presented(&cfr, 512).frame_rate(tb);
        assert_eq!((r.num, r.den), (25, 1));
        // The vfr.mp4 fixture's times: 24 frames 512 apart, then 1536.
        let mut vfr: Vec<i64> = (0..24).map(|n| n * 512).collect();
        vfr.extend((0..9).map(|n| 12_288 + n * 1536));
        let r = presented(&vfr, 1536).frame_rate(tb);
        assert_eq!((r.num, r.den), (275, 17));
        let ms: Vec<i64> = (0..300).map(|n| n * 1001 / 30).collect();
        let r = presented(&ms, 33).frame_rate(Rational::new(1, 1000).unwrap());
        assert_eq!((r.num, r.den), (30_000, 1001));
    }

    #[test]
    fn a_shape_shows_a_pixel_of_the_shorter_side() {
        assert!(shows((48, 1), (64, 48)));
        assert!(!shows((49, 1), (64, 48)));
        assert!(shows((1, 64), (64, 48)));
        assert!(!shows((1, 65), (64, 48)));
        assert!(!shows((1, 0), (64, 48)));
    }

    #[test]
    fn sample_aspect_keeps_the_display_aspect() {
        assert_eq!(sample_aspect(None, (320, 240), Some((320, 240))), None);
        assert_eq!(
            sample_aspect(None, (320, 240), Some((162, 121))),
            Some((242, 243))
        );
        assert_eq!(
            sample_aspect(None, (1280, 544), Some((848, 360))),
            Some((900, 901))
        );
        assert_eq!(
            sample_aspect(Some((2, 1)), (720, 480), Some((360, 240))),
            Some((2, 1))
        );
        assert_eq!(
            sample_aspect(Some((4, 3)), (720, 480), Some((960, 480))),
            None
        );
        assert_eq!(
            sample_aspect(None, (320, 240), Some((320, 120))),
            Some((1, 2))
        );
    }

    #[test]
    fn unscaled_video_retains_only_valid_declared_sample_aspect() {
        for (declared, expected) in [
            (Some((1, 1)), Some((1, 1))),
            (Some((3072, 3072)), Some((1, 1))),
            (Some((4, 3)), Some((4, 3))),
            (None, None),
            (Some((0, 1)), None),
            (Some((1, 0)), None),
            (Some((0, 0)), None),
        ] {
            assert_eq!(
                sample_aspect(declared, (96, 64), None),
                expected,
                "{declared:?}"
            );
        }
    }

    #[test]
    fn identity_scaling_retains_square_aspect_normalization() {
        for declared in [None, Some((1, 1)), Some((3072, 3072)), Some((0, 1))] {
            assert_eq!(sample_aspect(declared, (96, 64), Some((96, 64))), None);
        }
        assert_eq!(
            sample_aspect(Some((4, 3)), (96, 64), Some((96, 64))),
            Some((4, 3))
        );
    }

    #[test]
    fn spool_files_are_removed() {
        let dir = std::env::temp_dir().join(format!("coreav-spool-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let output = dir.join(format!("{}.mp4", "x".repeat(300)));
        let spool = Spool::create(&output, "spool").unwrap();
        let path = spool.path.clone();
        assert!(path.is_file());
        assert!(path.file_name().unwrap().len() <= 255);
        // A second one in the same place is refused, never shared.
        assert!(Spool::create(&output, "spool").is_err());
        assert!(Spool::create(&output, "timecodes").is_ok());
        drop(spool);
        assert!(!path.exists());
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
