//! Encoded audio of a transcode (`docs/design/transcode.md`, "Opus audio"
//! "AAC audio" and "MP3 audio"; policy record 0042): one audio stream of the source
//! decoded by `coreav-audio` to 32-bit float samples, encoded by an encoder
//! process and spooled for a container writer. The Opus encoder is libopus in a process of its own
//! (`coreav_worker::opus`, through the sandbox launcher), on samples
//! resampled to 48 kHz; the AAC encoder is the operator's `ffmpeg` program
//! (`crate::aac`), on samples at the stream's own rate. MP3 uses the
//! operator's `ffmpeg -c:a libmp3lame`, with checked MP3 readback and
//! an explicit EOF zero guard removed by the MP3 writer's gapless tag.
//!
//! The audio is encoded before the video, so that a stream CoreAV does not
//! decode, or one of more than two channels, is refused before the video
//! encoder starts.

mod live;

use core::ops::Range;
use std::borrow::Cow;
use std::fs::File;
use std::io::{BufWriter, Write};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use coreav_audio::{Gaps, LimitKind, OutputFormat, SampleFormat, Warning};
use coreav_decode::ErrorKind;
use coreav_isobmff::{BufferedSource, FileSource, FourCc, Rational, Source};
use coreav_isobmff_write::AudioSample;
use coreav_isobmff_write::mkv_output::SourceChapter;
use coreav_isobmff_write::mux::{
    RawBox, audio_sample_entry, esds, mpeg_audio_esds, pcm_s16_sample_entry,
};
use coreav_mkv::ReplacedTexts;
pub use coreav_worker::opus::{Application, Bandwidth, Vbr};
use coreav_worker::opus::{
    FRAME_SAMPLES, MAX_PRE_SKIP, MIN_BITRATE, PacketReader, ReadError, Settings, max_bitrate,
    packets_for,
};
use coreav_worker::{ExecLauncher, HugePages};
pub use live::LiveMp3;

use crate::aac::{self, AacAudio};
use crate::encoder::{EncoderLimits, Process, Sink, command, is_path};
use crate::mp3::{self, Mp3Audio};
use crate::ogg;
use crate::pcm::{PcmAudio, RUN_FRAMES};
use crate::pipeline::{Error, Spool, spool_read};
use crate::progress::TimeLimit;

/// The sample rate of every Opus stream (RFC 7845 section 5.1): the
/// decoded audio is resampled to it, and it is the track's timescale.
pub const SAMPLE_RATE: u32 = 48_000;

/// The pre-roll a decoder needs after a random access, in samples: 80 ms
/// (opus-codec.org "Encapsulation of Opus in ISO Base Media File Format",
/// 4.3.6.2). The track's roll distance is the packets that cover it.
pub const PRE_ROLL: u32 = 3_840;

/// The roll distance of an AAC track, in frames: a frame's overlap with the
/// one before it (ISO/IEC 14496-3 4.6.11, the MDCT's overlap and add).
pub const AAC_ROLL: u16 = 1;

/// The Opus encoder process's address space: libopus needs a few
/// megabytes; the rest is the `coreav` program's own mappings.
const ENCODER_MEMORY: u64 = 1 << 30;

/// The AAC encoder process's address space: the `ffmpeg` program and the
/// libraries it maps.
const AAC_ENCODER_MEMORY: u64 = 2 << 30;

/// The Opus encoders' names: libopus, and CoreAV's own.
const LIBOPUS: &str = "libopus";
const NATIVE_OPUS: &str = "coreav-opus";

/// Bytes of source tags a writer holds at once.
pub(crate) const MAX_TAG_BYTES: usize = 128 << 20;

/// Bytes retained from an encoder availability encode.
const PROBE_ANSWER: usize = 64 << 10;

/// How libopus encodes; the default is what `ffmpeg -c:a libopus` does
/// without options.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct OpusOptions {
    /// The rate to encode at, one of [`coreav_worker::opus::SAMPLE_RATES`];
    /// `None` for 48 kHz.
    pub sample_rate: Option<u32>,
    /// Mix to 1 or 2 channels; `None` keeps the source's.
    pub channels: Option<u16>,
    /// Encode more than two channels as surround; they are refused otherwise.
    pub surround: bool,
    /// How the bit rate varies.
    pub vbr: Vbr,
    /// What the encoder is tuned for.
    pub application: Application,
    /// Samples of a packet at 48 kHz, one of
    /// [`coreav_worker::opus::FRAME_SIZES`].
    pub frame_samples: u32,
    /// 0 (fastest) to 10 (best).
    pub complexity: u8,
    /// The widest audio bandwidth; `None` for the encoder's choice.
    pub bandwidth: Option<Bandwidth>,
    /// In-band forward error correction.
    pub fec: bool,
    /// The expected packet loss, 0 to 100 percent.
    pub packet_loss: u8,
    /// The source has 16-bit samples: a downmix stays within full scale and
    /// libopus is told their depth, as `ffmpeg` hands them over as integers.
    pub sixteen_bit: bool,
    /// Prefer CoreAV's own encoder, in this process, for the settings it
    /// takes (`docs/design/opus-encoder.md`, "Selection").
    #[cfg(feature = "opus-native")]
    pub native: bool,
}

impl Default for OpusOptions {
    fn default() -> Self {
        Self {
            sample_rate: None,
            channels: None,
            surround: false,
            vbr: Vbr::default(),
            application: Application::default(),
            frame_samples: FRAME_SAMPLES,
            complexity: 10,
            bandwidth: None,
            fec: false,
            packet_loss: 0,
            sixteen_bit: false,
            #[cfg(feature = "opus-native")]
            native: false,
        }
    }
}

/// One audio stream encoded to Opus ([`crate::AudioMode::Opus`]).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct OpusAudio {
    /// The source stream, by its position among all of the source's
    /// streams; `None` for the first audio stream that CoreAV decodes.
    pub stream: Option<usize>,
    /// Bits a second, from [`MIN_BITRATE`] to [`max_bitrate`]; `None`
    /// for the default of [`Settings::new`].
    pub bitrate: Option<u32>,
    /// How to encode.
    pub options: OpusOptions,
    /// The program that runs as the Opus encoder with
    /// `coreav_worker::opus::ENCODE_ARG` first: the `coreav` program, a
    /// path. It runs through the sandbox launcher when the transcode has
    /// one.
    pub program: PathBuf,
}

/// The encoder of one audio stream, and its settings.
pub enum Encode<'a> {
    /// libopus, in the encoder process [`OpusAudio::program`] runs.
    Opus(&'a OpusAudio),
    /// FFmpeg's `aac` encoder, by this `ffmpeg` program.
    Aac(&'a AacAudio, PathBuf),
    /// FFmpeg's libmp3lame encoder, run as a separate program.
    Mp3(&'a Mp3Audio, PathBuf),
}

impl Encode<'_> {
    fn codec(&self) -> &'static str {
        match self {
            Self::Opus(_) => "Opus",
            Self::Aac(..) => "AAC",
            Self::Mp3(..) => "MP3",
        }
    }

    fn name(&self) -> &'static str {
        match self {
            Self::Opus(_) => "the Opus encoder",
            Self::Aac(..) => "the AAC encoder",
            Self::Mp3(..) => "the MP3 encoder",
        }
    }

    fn program(&self) -> &Path {
        match self {
            Self::Opus(settings) => &settings.program,
            Self::Aac(_, program) => program,
            Self::Mp3(_, program) => program,
        }
    }
}

/// The part of a stream's presentation that is encoded.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct AudioRange {
    /// Seconds from the start of the presentation to the first sample
    /// encoded, the one nearest this time, halves rounded up.
    pub start: Rational,
    /// Where it ends; `None` for the stream's end.
    pub end: Option<AudioEnd>,
    /// The source's time, in nanoseconds, at which the presentation starts.
    pub origin_ns: u64,
}

/// Which samples of a stream are encoded, and where the output has them.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AudioPlacement {
    /// All of them, where the source has them. An MP4 source's leading empty
    /// edits are encoded as silence.
    Source {
        /// The source's time, in nanoseconds, before which no silence is
        /// encoded.
        origin_ns: u64,
    },
    /// All of them, from this time on, wherever the source has them. An MP4
    /// source's leading empty edits are not encoded as silence. Where they
    /// are all there is, they are refused, or encoded as silence if they are
    /// several and the media edits after them present none of the first
    /// packets, or one of them in part.
    At(Duration),
    /// As [`Self::At`], but as [`Self::Source`] where the source presents
    /// nothing after its leading empty edits. An empty edit behind a media
    /// edit counts as something: the encoder has its silence before the end
    /// of the source shows that there is no media.
    Late {
        /// The time they start at.
        start: Duration,
        /// As in [`Self::Source`].
        origin_ns: u64,
    },
    /// This part of them, from the output's start. A stream that does not
    /// start where the presentation does is refused.
    Range(AudioRange),
}

/// Where an encode's audio ends, in seconds from the range's start.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AudioEnd {
    /// At the sample nearest this time, halves rounded up.
    At(Rational),
    /// As [`Self::At`], but counted from the first sample when that comes
    /// after the range's start.
    After(Rational),
    /// At the stream's own end when it ends by this time; otherwise with
    /// the last whole AAC encoder frame that ends by it.
    FramesBy(Rational),
}

/// What an output container needs of an encode's times.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Timing {
    /// How gaps and overlaps of the source's packets are kept: in the times
    /// of the encoded packets ([`Gaps::Report`]), as silence and cuts, or
    /// not at all.
    pub gaps: Gaps,
    /// Encodes an Opus stream that starts late and fits in one packet with a
    /// packet of silence before it, which the pre-skip covers: Ogg states a
    /// start and an end on two pages (RFC 7845 sections 4.4 and 4.5).
    pub two_packets_if_late: bool,
    /// Does the same when that one packet ends in padding: FFmpeg does not
    /// apply a Matroska block's DiscardPadding when CodecDelay trims the same
    /// packet.
    pub two_packets_if_padded: bool,
}

/// The encoded audio stream.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AudioSummary {
    /// The source stream's position among all of its streams.
    pub stream_index: usize,
    /// The source stream's codec.
    pub codec: coreav_audio::Codec,
    /// The source stream's sample rate in Hz.
    pub sample_rate: u32,
    /// The source stream's channels.
    pub source_channels: u16,
    /// The encoder: `libopus`, `coreav-opus`, `aac`, `libmp3lame`, or
    /// `pcm_s16le`.
    pub encoder: &'static str,
    /// The output's channels: the source's, or those mixed to.
    pub channels: u8,
    /// The bit rate asked of the encoder, in bits a second; `None` for the
    /// external encoder's own default or MP3 quality mode.
    pub bitrate: Option<u32>,
    /// Samples per channel from the start of the presentation to its end, at
    /// the output's rate (48 kHz for Opus, the source's for AAC and MP3):
    /// the decoded stream's, with the gaps kept between packets.
    pub samples: u64,
    /// Audio packets written: Opus packets (20 ms by default), AAC frames of
    /// 1,024 samples, MP3 frames of 1,152 or 576 samples, or runs of 1,024
    /// PCM samples.
    pub packets: u64,
    /// The encoded stream's presentation delay in output samples,
    /// including the MP3 decoder delay, when applicable.
    pub pre_skip: u16,
    /// Completed actual-stdin capture; not a complete transcode receipt.
    #[cfg(feature = "input-capture")]
    pub input_capture: Option<EncoderInput>,
}

/// Encoder input identity, emitted only for an explicitly requested capture.
#[cfg(feature = "input-capture")]
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize)]
pub struct EncoderInput {
    /// Sample representation and byte order on the actual input pipe.
    pub format: &'static str,
    /// The actual bytes accepted by stdin.
    pub pcm: crate::capture::Receipt,
    /// SHA-256 of the encoder executable before and after execution.
    pub encoder_sha256: String,
    /// The encoder arguments actually supplied to the launcher.
    pub argv: Vec<String>,
    /// The final command's actual launcher arguments, including its limits.
    pub launcher_argv: Vec<String>,
    /// Input sample rate in Hz.
    pub sample_rate: u32,
    /// WAV speaker mask of the supplied channel order.
    pub channel_mask: u32,
    /// First presented sample in output sample-rate ticks.
    pub start_ticks: u64,
    /// Whether the normal sandbox launcher was used.
    pub sandboxed: bool,
    /// Address-space limit supplied to the normal launcher.
    pub address_space: Option<u64>,
    /// Open-file limit supplied to the normal launcher.
    pub open_files: Option<u64>,
}

/// What an MP4 file says about the source of its one encoded stream.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Mp4Tags {
    /// The tags to write.
    pub tags: coreav_isobmff_write::AudioTags,
    /// The track's ISO 639-2/T code.
    pub language: [u8; 3],
}

/// The tags of the source for an output of its one encoded stream.
#[derive(Clone, Copy, Debug)]
pub struct SourceTags<'a> {
    /// Those of the stream.
    pub stream: &'a [(String, String)],
    /// Those of the file.
    pub file: &'a [(String, String)],
    /// Which texts of the source replace bytes that are not UTF-8.
    pub replaced: &'a ReplacedTexts,
}

impl SourceTags<'_> {
    pub(crate) fn is_replaced(&self, name: &str, value: &str) -> bool {
        self.replaced.contains(name) || self.replaced.contains(value)
    }
}

/// The checked encoded audio, ready for a container writer.
pub struct EncodedAudio {
    pub(crate) summary: AudioSummary,
    description: Description,
    /// The media timescale: the output's sample rate.
    pub(crate) timescale: u32,
    /// The rate of the samples the encoder was given.
    pub(crate) input_rate: u32,
    /// Media ticks before the first presented sample: where the caller of
    /// [`encode`] placed it, or where a Matroska source's stream starts
    /// ([`matroska_start`]); otherwise 0 for an MP4 source, whose leading
    /// empty edit the decoder writes as silence. A jump before the first
    /// sample comes on top.
    pub(crate) start: u64,
    /// Samples of silence the decoder wrote for leading empty edits.
    pub(crate) leading_silence: u64,
    /// [`coreav_audio::Summary::uneven_times`].
    uneven_times: bool,
    /// The packets, back to back in `spool`. Each lasts to the start of the
    /// next one, which a gap or an overlap in the source moves.
    pub(crate) samples: Vec<AudioSample>,
    /// The samples a packet decodes to.
    pub(crate) packet_samples: u32,
    pub(crate) spool: Arc<Spool>,
}

enum Description {
    Mp4 { entry: Vec<u8>, roll: u16 },
    Mp3(mp3::Info),
}

impl EncodedAudio {
    /// Counts the start of a Matroska source's stream from the source's time
    /// `origin_ns` instead of 0.
    pub(crate) fn start_from(&mut self, origin_ns: i128) {
        let ticks = origin_ns * i128::from(self.timescale);
        let start = i128::from(self.start) - (ticks + 500_000_000).div_euclid(1_000_000_000);
        self.start = u64::try_from(start).unwrap_or(0);
    }

    /// PCM the caller decoded, as runs of [`RUN_FRAMES`] frames.
    pub(crate) fn pcm(audio: &PcmAudio) -> Result<Self, Error> {
        let frames = u32::try_from(audio.frames).map_err(|_| {
            Error::Unsupported("more than 2^32 - 1 PCM samples in MP4 output".into())
        })?;
        if frames == 0 {
            return Err(Error::Unsupported("the audio stream has no samples".into()));
        }
        let entry = pcm_s16_sample_entry(audio.channels, audio.sample_rate)
            .map_err(|e| Error::Unsupported(format!("PCM audio in MP4 output: {e}")))?;
        let run = |duration: u32| AudioSample {
            size: duration * 2 * u32::from(audio.channels),
            duration,
        };
        let last = frames % RUN_FRAMES;
        let samples: Vec<_> = std::iter::repeat_n(run(RUN_FRAMES), (frames / RUN_FRAMES) as usize)
            .chain((last > 0).then(|| run(last)))
            .collect();
        Ok(Self {
            summary: AudioSummary {
                stream_index: audio.stream_index,
                codec: audio.codec,
                sample_rate: audio.sample_rate,
                source_channels: u16::from(audio.channels),
                encoder: "pcm_s16le",
                channels: audio.channels,
                bitrate: None,
                samples: audio.frames,
                packets: u64::try_from(samples.len()).unwrap_or(u64::MAX),
                pre_skip: 0,
                #[cfg(feature = "input-capture")]
                input_capture: None,
            },
            description: Description::Mp4 { entry, roll: 0 },
            timescale: audio.sample_rate,
            input_rate: audio.sample_rate,
            start: 0,
            leading_silence: 0,
            uneven_times: false,
            samples,
            packet_samples: RUN_FRAMES,
            spool: Arc::clone(&audio.spool),
        })
    }

    /// Retains the checked MP3 frames for a bounded, per-frame container writer.
    pub fn mp3_packets(
        &self,
        limit: impl Into<TimeLimit>,
        max_bytes: usize,
    ) -> Result<mp3::Packets, Error> {
        let limit = limit.into();
        if !matches!(self.description, Description::Mp3(_)) {
            return Err(Error::Unsupported("non-MP3 audio in AVI output".into()));
        }
        let mut length = 0usize;
        let mut frames = Vec::with_capacity(self.samples.len());
        for sample in &self.samples {
            let end = length
                .checked_add(usize::try_from(sample.size).unwrap_or(usize::MAX))
                .filter(|&end| end <= max_bytes)
                .ok_or_else(|| {
                    Error::Encode(coreav_decode::Error::new(
                        ErrorKind::Limit,
                        "MP3 output exceeds its buffer limit",
                    ))
                })?;
            frames.push(length..end);
            length = end;
        }
        let frame_samples = self
            .samples
            .first()
            .map(|sample| sample.duration)
            .ok_or_else(|| encoder_error("MP3 output has no frames".into()))?;
        let decoded = u128::from(frame_samples) * frames.len() as u128;
        let bytes_per_second = u32::try_from(length as u128 * u128::from(self.timescale) / decoded)
            .map_err(|_| encoder_error("MP3 byte rate overflows".into()))?;
        let mut data = Vec::with_capacity(length);
        self.write_packets(&limit, &mut data)?;
        Ok(mp3::Packets {
            data,
            frames,
            frame_samples,
            bytes_per_second,
        })
    }

    pub(crate) fn is_opus(&self) -> bool {
        matches!(self.summary.encoder, LIBOPUS | NATIVE_OPUS)
    }

    /// The `encoder` tag of the stream.
    pub(crate) fn encoder_tag(&self) -> String {
        format!("CoreAV {}", self.summary.encoder)
    }

    pub(crate) fn mp4_description(&self) -> Result<(Cow<'_, [u8]>, u16), Error> {
        match &self.description {
            Description::Mp4 { entry, roll } => Ok((Cow::Borrowed(entry), *roll)),
            Description::Mp3(info) => {
                if self.leading_silence > 0 {
                    return Err(Error::Unsupported(
                        "MP3 in MP4 from an audio stream that does not start at time 0".into(),
                    ));
                }
                let sizes: Vec<u32> = self.samples.iter().map(|sample| sample.size).collect();
                let rates = mp3::decoder_rates(
                    &sizes,
                    self.packet_samples,
                    self.timescale,
                    info.constant_rate(),
                );
                mp3_sample_entry(self.timescale, self.summary.channels, rates)
                    .map(|entry| (Cow::Owned(entry), 0))
            }
        }
    }

    /// Writes ID3v2.4 metadata, a gapless Xing/Info frame and the checked
    /// Layer III frames. Returns how many tags are [`SourceTags::replaced`].
    /// Discard the output if writing fails.
    pub fn write_mp3<W: Write + ?Sized>(
        &self,
        tags: SourceTags<'_>,
        chapters: &[SourceChapter],
        limit: impl Into<TimeLimit>,
        out: &mut W,
    ) -> Result<usize, Error> {
        let limit = limit.into();
        let Description::Mp3(info) = &self.description else {
            return Err(Error::Unsupported("non-MP3 audio in MP3 output".into()));
        };
        let sizes: Vec<_> = self.samples.iter().map(|sample| sample.size).collect();
        let metadata =
            mp3::metadata(info, tags.file, chapters).map_err(|e| encoder_error(e.to_string()))?;
        let chaptered = chapters.iter().flat_map(|chapter| {
            let shared = chapter.shared_tags.iter().flat_map(|tags| tags.iter());
            chapter.tags.iter().chain(shared)
        });
        let kept = tags
            .file
            .iter()
            .filter(|(key, _)| !key.eq_ignore_ascii_case("encoder"));
        let replaced = kept.chain(chaptered);
        let replaced = replaced
            .filter(|(name, value)| tags.is_replaced(name, value))
            .count();
        let frame = mp3::info_frame(info, &sizes).map_err(|e| encoder_error(e.to_string()))?;
        out.write_all(&metadata)
            .and_then(|()| out.write_all(&frame))
            .map_err(|e| Error::Remux(coreav_isobmff_write::ExtractError::Write(e.kind())))?;
        self.write_packets(&limit, out)?;
        Ok(replaced)
    }

    /// Writes this checked Opus stream alone as Ogg (RFC 7845), with the
    /// source's stream and file tags as comments. The granule positions
    /// start at the audio's start, and the last one ends the presentation
    /// at the last submitted sample. Encode for it with [`Gaps::Fill`],
    /// since a page's position can only grow by the samples of its packets
    /// (RFC 7845 section 4.1), and
    /// [`Timing::two_packets_if_late`]. Returns how many comments are
    /// [`SourceTags::replaced`]. A partial output must be discarded if writing fails.
    pub fn write_ogg<W: Write + ?Sized>(
        &self,
        tags: SourceTags<'_>,
        limit: impl Into<TimeLimit>,
        out: &mut W,
    ) -> Result<usize, Error> {
        let limit = limit.into();
        if !self.is_opus() {
            return Err(Error::Unsupported("non-Opus audio in Ogg output".into()));
        }
        let failed =
            |e: std::io::Error| Error::Remux(coreav_isobmff_write::ExtractError::Write(e.kind()));
        let end = u64::from(self.summary.pre_skip)
            .checked_add(self.summary.samples)
            .and_then(|end| end.checked_add(self.start))
            .ok_or_else(|| encoder_error("Ogg granule position overflow".into()))?;
        let head = ogg::head(
            self.summary.channels,
            self.summary.pre_skip,
            self.input_rate,
        );
        let (tags, replaced) =
            ogg::tags(&self.encoder_tag(), tags).map_err(|e| Error::Unsupported(e.to_string()))?;
        let mut pages = ogg::Pages::new(out, self.start, &head, &tags).map_err(failed)?;
        let mut granule = self.start;
        let mut left = self.samples.len();
        self.each_packet(&limit, |sample, packet| {
            left = left.saturating_sub(1);
            granule = granule.saturating_add(u64::from(sample.duration)).min(end);
            pages.packet(packet, granule, left == 0).map_err(failed)
        })?;
        Ok(replaced)
    }

    /// Writes this checked stream alone as MP4 or M4A, without opening
    /// the source again. `file_type` selects the brands. The edit list
    /// presents exactly the submitted samples after any leading silence.
    /// `chapters`, on the output's timeline, become a track of their own.
    /// Returns how many texts replace bytes of the source. A partial output
    /// must be discarded if writing fails.
    pub fn write_mp4<W: Write + ?Sized>(
        &self,
        file_type: coreav_isobmff_write::mux::FileType,
        chapters: Vec<coreav_isobmff_write::Chapter>,
        tags: Mp4Tags,
        limits: &coreav_isobmff::Limits,
        limit: impl Into<TimeLimit>,
        out: &mut W,
    ) -> Result<usize, Error> {
        let limit = limit.into();
        let chapters = coreav_isobmff_write::Chapters::beside(chapters, [self.timescale]);
        let clock = self.timescale;
        let replaced = tags.tags.replaced_texts
            + self.write_mp4_head(file_type, clock, tags, &chapters, limits, &limit, out)?;
        self.write_packets(&limit, out)?;
        Ok(replaced)
    }

    /// The movie timescale of [`Self::into_mp4`]: `movie_timescale`, or the
    /// least common multiple of that and the media timescale where an edit
    /// would round. One above 2^31 - 1 is refused.
    pub fn mp4_timescale(&self, movie_timescale: u32) -> Result<u32, Error> {
        let end = self.start.saturating_add(self.summary.samples);
        let exact = [self.start, end].iter().all(|time| {
            u128::from(*time)
                .saturating_mul(u128::from(movie_timescale))
                .checked_rem(u128::from(self.timescale))
                == Some(0)
        });
        if exact {
            return Ok(movie_timescale);
        }
        least_common_multiple(movie_timescale, self.timescale)
            .filter(|timescale| i32::try_from(*timescale).is_ok())
            .ok_or_else(|| {
                Error::Unsupported("encoded audio with a movie timescale above 31 bits".into())
            })
    }

    /// This checked stream alone as an MP4 file to read, for a remux that
    /// copies it beside other streams, with the movie timescale of
    /// [`Self::mp4_timescale`].
    pub fn into_mp4(
        self,
        movie_timescale: u32,
        tags: Mp4Tags,
        limits: &coreav_isobmff::Limits,
        limit: impl Into<TimeLimit>,
    ) -> Result<EncodedMp4, Error> {
        let limit = limit.into();
        let file_type = coreav_isobmff_write::mux::FileType {
            major: FourCc(*b"isom"),
            minor: 512,
            compatible: vec![FourCc(*b"isom")],
        };
        let movie_timescale = self.mp4_timescale(movie_timescale)?;
        let mut head = Vec::new();
        self.write_mp4_head(
            file_type,
            movie_timescale,
            tags,
            &coreav_isobmff_write::Chapters::default(),
            limits,
            &limit,
            &mut head,
        )?;
        let packets = self.samples.iter().map(|s| u64::from(s.size)).sum();
        Ok(EncodedMp4 {
            movie_timescale,
            head,
            packets,
            data: BufferedSource::new(
                FileSource::from_file(self.spool.handle()?).map_err(spool_read)?,
            ),
            _spool: self.spool,
        })
    }

    #[allow(clippy::too_many_arguments)]
    fn write_mp4_head<W: Write + ?Sized>(
        &self,
        file_type: coreav_isobmff_write::mux::FileType,
        movie_timescale: u32,
        tags: Mp4Tags,
        chapters: &coreav_isobmff_write::Chapters,
        limits: &coreav_isobmff::Limits,
        limit: &TimeLimit,
        mut out: &mut W,
    ) -> Result<usize, Error> {
        use coreav_isobmff_write::mux::{
            Edit, MovieHeader, Muxer, Sample, TrackHeader, TrackMedia,
        };
        let (entry, roll) = self.mp4_description()?;
        let writer = |error: coreav_isobmff::Error| Error::Remux(error.into());
        let mut muxer = Muxer::new(
            file_type,
            MovieHeader {
                timescale: movie_timescale,
                creation_time: 0,
                boxes: tags.tags.movie,
            },
            limits,
        )
        .map_err(writer)?;
        let ticks = |samples: u64| {
            let scaled = i128::from(samples).saturating_mul(i128::from(movie_timescale));
            Rational::new(scaled, u64::from(self.timescale))
                .and_then(|time| u64::try_from(time.round()).ok())
                .ok_or_else(|| encoder_error("an audio time past 2^64 ticks".into()))
        };
        let start = ticks(self.start)?;
        let end = ticks(self.start.saturating_add(self.summary.samples))?;
        let mut edits = Vec::new();
        if start > 0 {
            edits.push(Edit {
                duration: start,
                media_time: -1,
                rate: Edit::UNIT_RATE,
            });
        }
        edits.push(Edit {
            duration: end.saturating_sub(start).max(1),
            media_time: i64::from(self.summary.pre_skip),
            rate: Edit::UNIT_RATE,
        });
        let count = u32::try_from(self.samples.len())
            .map_err(|_| encoder_error("more than 2^32 - 1 encoded audio packets".into()))?;
        let track = muxer
            .add_track(TrackHeader {
                media: TrackMedia::Audio { volume: 0x100 },
                timescale: self.timescale,
                language: tags.language,
                creation_time: 0,
                media_creation_time: 0,
                flags: 3,
                layer: 0,
                alternate_group: 1,
                edits,
                duration: None,
                media_duration: None,
                sample_entry: entry.to_vec(),
                sample_table_boxes: coreav_isobmff_write::roll_boxes(count, roll),
                boxes: tags.tags.track,
            })
            .map_err(writer)?;
        if let Some(name) = tags.tags.handler {
            muxer.set_handler_name(track, name).map_err(writer)?;
        }
        let mp4a_end = (entry.get(4..8) == Some(b"mp4a"))
            .then(|| u64::from(self.summary.pre_skip) + self.summary.samples);
        for sample in coreav_isobmff_write::mp4_audio_samples(&self.samples, mp4a_end) {
            if !limit.step() {
                return Err(Error::Decode(coreav_decode::Error::new(
                    ErrorKind::Timeout,
                    "the audio encode took longer than its timeout",
                )));
            }
            muxer
                .push_sample(
                    track,
                    Sample {
                        size: sample.size,
                        duration: sample.duration,
                        sync: true,
                        composition_offset: 0,
                    },
                )
                .map_err(writer)?;
        }
        let (chapters, replaced) = muxer.add_chapters(chapters).map_err(writer)?;
        muxer.write_head(&mut out).map_err(Error::Remux)?;
        out.write_all(&chapters)
            .map_err(|e| Error::Remux(coreav_isobmff_write::ExtractError::Write(e.kind())))?;
        Ok(replaced)
    }

    fn write_packets<W: Write + ?Sized>(
        &self,
        limit: &TimeLimit,
        out: &mut W,
    ) -> Result<(), Error> {
        self.each_packet(limit, |_, packet| {
            out.write_all(packet)
                .map_err(|e| Error::Remux(coreav_isobmff_write::ExtractError::Write(e.kind())))
        })
    }

    fn each_packet(
        &self,
        limit: &TimeLimit,
        mut take: impl FnMut(&AudioSample, &[u8]) -> Result<(), Error>,
    ) -> Result<(), Error> {
        let mut packets = self.packets(limit)?;
        while let Some((sample, packet)) = packets.read()? {
            take(sample, packet)?;
        }
        Ok(())
    }

    pub(crate) fn packets(&self, limit: &TimeLimit) -> Result<Spooled<'_>, Error> {
        Ok(Spooled {
            samples: self.samples.iter(),
            data: BufferedSource::new(
                FileSource::from_file(self.spool.handle()?).map_err(spool_read)?,
            ),
            offset: 0,
            bytes: Vec::new(),
            limit: limit.clone(),
        })
    }
}

/// The spooled packets in order, one held at a time.
pub(crate) struct Spooled<'a> {
    samples: std::slice::Iter<'a, AudioSample>,
    data: BufferedSource<FileSource>,
    offset: u64,
    bytes: Vec<u8>,
    limit: TimeLimit,
}

impl Spooled<'_> {
    pub(crate) fn read(&mut self) -> Result<Option<(&AudioSample, &[u8])>, Error> {
        let Some(sample) = self.samples.next() else {
            return Ok(None);
        };
        if !self.limit.step() {
            return Err(Error::Decode(coreav_decode::Error::new(
                ErrorKind::Timeout,
                "the audio encode took longer than its timeout",
            )));
        }
        self.bytes
            .resize(usize::try_from(sample.size).unwrap_or(usize::MAX), 0);
        self.data
            .read_exact_at(self.offset, &mut self.bytes)
            .map_err(spool_read)?;
        self.offset = self
            .offset
            .checked_add(u64::from(sample.size))
            .ok_or_else(|| encoder_error("encoded audio size overflow".into()))?;
        Ok(Some((sample, &self.bytes)))
    }
}

/// An encoded stream alone as an MP4 file ([`EncodedAudio::into_mp4`]): its
/// boxes in memory, then its packets in their spool file.
pub struct EncodedMp4 {
    movie_timescale: u32,
    head: Vec<u8>,
    packets: u64,
    data: BufferedSource<FileSource>,
    _spool: Arc<Spool>,
}

impl EncodedMp4 {
    /// The movie timescale, which holds the edits exactly.
    pub fn movie_timescale(&self) -> u32 {
        self.movie_timescale
    }
}

fn least_common_multiple(a: u32, b: u32) -> Option<u32> {
    a.checked_div(crate::encoder::gcd(a, b))?.checked_mul(b)
}

impl Source for EncodedMp4 {
    fn len(&mut self) -> Result<u64, coreav_isobmff::Error> {
        Ok((self.head.len() as u64).saturating_add(self.packets))
    }

    fn read_exact_at(&mut self, offset: u64, buf: &mut [u8]) -> Result<(), coreav_isobmff::Error> {
        let truncated = coreav_isobmff::Error::Truncated { offset };
        if offset
            .checked_add(buf.len() as u64)
            .is_none_or(|end| end > (self.head.len() as u64).saturating_add(self.packets))
        {
            return Err(truncated);
        }
        let head = usize::try_from(offset)
            .ok()
            .and_then(|at| self.head.get(at..))
            .unwrap_or_default();
        let (first, rest) = buf.split_at_mut(head.len().min(buf.len()));
        first.copy_from_slice(head.get(..first.len()).ok_or(truncated)?);
        if rest.is_empty() {
            return Ok(());
        }
        let at = offset
            .saturating_add(first.len() as u64)
            .saturating_sub(self.head.len() as u64);
        self.data.read_exact_at(at, rest)
    }
}

/// Decodes the stream `encode` names from `source` and encodes it. The
/// encoder runs through `launcher` (or directly when it is `None`; for
/// tests) and is killed at `limit`; its packets go to a spool file next
/// to `output`, at most `max_spool_bytes` of them.
#[allow(clippy::too_many_arguments)]
pub fn encode<S: Source>(
    mut source: S,
    encode: &Encode<'_>,
    placement: AudioPlacement,
    timing: Timing,
    limits: &coreav_audio::Limits,
    launcher: Option<&ExecLauncher>,
    limit: impl Into<TimeLimit>,
    output: &Path,
    max_spool_bytes: u64,
) -> Result<EncodedAudio, Error> {
    let limit = limit.into();
    let mut attempt = |lead: u16, gaps: Gaps| {
        encode_after(
            &mut source,
            encode,
            placement,
            lead,
            gaps,
            limits,
            launcher,
            &limit,
            output,
            max_spool_bytes,
        )
    };
    let mut gaps = timing.gaps;
    let started = Instant::now();
    let mut encoded = attempt(0, gaps);
    let join = match &encoded {
        // A second encode takes about as long.
        Ok(encoded) => encoded.uneven_times && limit.allows(started.elapsed()),
        // The silence in the gaps can be what passes a limit.
        Err(
            Error::Audio(coreav_audio::Error::LimitExceeded(LimitKind::OutputSamples))
            | Error::Encode(coreav_decode::Error {
                kind: ErrorKind::Limit,
                ..
            })
            | Error::NoAudioSamples,
        ) => true,
        Err(_) => false,
    };
    if join && gaps == Gaps::Fill {
        // The next encode takes this one's spool file.
        drop(encoded);
        gaps = Gaps::Join;
        encoded = attempt(0, gaps);
    }
    let encoded = encoded?;
    let lead = match (encode, encoded.samples.as_slice()) {
        (Encode::Opus(_), [only])
            if (timing.two_packets_if_late && encoded.start > 0)
                || (timing.two_packets_if_padded
                    && u64::from(encoded.summary.pre_skip) + encoded.summary.samples
                        < u64::from(only.duration)) =>
        {
            u16::try_from(only.duration)
                .map_err(|_| encoder_error("an Opus packet's duration".into()))?
        }
        _ => return Ok(encoded),
    };
    // The second encode takes the first one's spool file.
    drop(encoded);
    attempt(lead, gaps)
}

/// [`encode`] with `lead` samples at 48 kHz of silence before the audio, counted in the
/// pre-skip and not in the samples.
#[allow(clippy::too_many_arguments)]
fn encode_after<S: Source>(
    mut source: S,
    encode: &Encode<'_>,
    placement: AudioPlacement,
    lead: u16,
    gaps: Gaps,
    limits: &coreav_audio::Limits,
    launcher: Option<&ExecLauncher>,
    limit: &TimeLimit,
    output: &Path,
    max_spool_bytes: u64,
) -> Result<EncodedAudio, Error> {
    // The decoder reads and decodes samples `feed` never sees, so the reads
    // check the limit as well.
    let mut source = TimedSource {
        source: &mut source,
        limit: limit.clone(),
    };
    let audio_error = |error| {
        if limit.reached() {
            transcode_timeout()
        } else {
            Error::Audio(error)
        }
    };
    let range = match placement {
        AudioPlacement::Range(range) => Some(range),
        _ => None,
    };
    let mut encoded = encode_with(
        |requested, feed| {
            match encode {
                Encode::Aac(_, program) => probe_encoder(program, launcher, limit, "aac")?,
                Encode::Mp3(_, program) => probe_encoder(program, launcher, limit, "libmp3lame")?,
                Encode::Opus(_) => {}
            }
            let mut options = coreav_audio::Options {
                stream: requested,
                format: SampleFormat::F32,
                threads: 1,
                sample_rate: match encode {
                    Encode::Opus(s) => Some(s.options.sample_rate.unwrap_or(SAMPLE_RATE)),
                    Encode::Aac(..) | Encode::Mp3(..) => None,
                },
                channels: match encode {
                    Encode::Opus(s) => s.options.channels,
                    Encode::Aac(..) | Encode::Mp3(..) => None,
                },
                unscaled_mix: matches!(encode, Encode::Opus(s) if !s.options.sixteen_bit),
                skip_leading_silence: matches!(
                    placement,
                    AudioPlacement::At(_) | AudioPlacement::Late { .. }
                ),
                origin_ns: match placement {
                    AudioPlacement::Source { origin_ns }
                    | AudioPlacement::Late { origin_ns, .. } => origin_ns,
                    AudioPlacement::At(_) | AudioPlacement::Range(_) => 0,
                },
                trim_last_packet: true,
                strict: false,
                gaps,
            };
            // A range is asked of the decoder, which `LateStart` cannot do.
            if range.is_none() {
                let mut late = LateStart {
                    feed: &mut *feed,
                    format: None,
                    lead,
                };
                let summary = coreav_audio::decode(&mut source, &options, limits, &mut late)
                    .map_err(audio_error)?;
                if summary.samples > 0 {
                    let start = match placement {
                        AudioPlacement::At(start) | AudioPlacement::Late { start, .. } => {
                            u64::try_from(start.as_nanos()).map_err(|_| {
                                Error::Unsupported("an audio start past 2^64 ns".into())
                            })?
                        }
                        _ => matroska_start(&mut source, Some(summary.stream_index), limits)?,
                    };
                    return Ok((summary, start));
                }
                // Audio that presents nothing after its delay has only the
                // delay's silence to encode.
                if matches!(placement, AudioPlacement::At(_))
                    && starts_late(&mut source, summary.stream_index, limits)
                {
                    return Err(Error::Unsupported(
                        "audio that presents nothing after its delay".into(),
                    ));
                }
                options.skip_leading_silence = false;
                feed.leading = 0;
            }
            let summary =
                coreav_audio::decode(&mut source, &options, limits, feed).map_err(audio_error)?;
            let start = matroska_start(&mut source, Some(summary.stream_index), limits)?;
            Ok((summary, start))
        },
        encode,
        range,
        limits,
        launcher,
        limit,
        output,
        max_spool_bytes,
    )?;
    encoded.summary.samples = encoded.summary.samples.saturating_sub(u64::from(lead));
    encoded.summary.pre_skip = encoded
        .summary
        .pre_skip
        .checked_add(lead)
        .ok_or_else(|| encoder_error("Opus pre-skip overflow".into()))?;
    Ok(encoded)
}

/// Encodes already-decoded interleaved F32 PCM through the same feeder and audit.
pub fn encode_pcm(
    samples: &[u8],
    summary: &coreav_audio::Summary,
    encode: &Encode<'_>,
    launcher: Option<&ExecLauncher>,
    limit: impl Into<TimeLimit>,
    output: &Path,
    max_spool_bytes: u64,
) -> Result<EncodedAudio, Error> {
    let limit = limit.into();
    use coreav_audio::Sink as _;
    let frame = u64::from(summary.output.channels) * 4;
    if summary.output.format != SampleFormat::F32
        || frame == 0
        || u64::try_from(samples.len()).ok() != summary.samples.checked_mul(frame)
    {
        return Err(encoder_error(
            "PCM bytes do not match the decoded summary".into(),
        ));
    }
    encode_with(
        |_, feed| {
            feed.start(&summary.output).map_err(Error::Audio)?;
            for bytes in samples.chunks(32 << 10) {
                feed.write(bytes).map_err(Error::Audio)?;
            }
            Ok((summary.clone(), 0))
        },
        encode,
        None,
        &coreav_audio::Limits::default(),
        launcher,
        &limit,
        output,
        max_spool_bytes,
    )
}

/// Refuses a `bitrate` outside `range`, and a `program` that is only a name.
fn check_encoder(
    codec: &str,
    bitrate: Option<u32>,
    range: std::ops::RangeInclusive<u32>,
    program: &Path,
) -> Result<(), Error> {
    if bitrate.is_some_and(|b| !range.contains(&b)) {
        return Err(Error::Unsupported(format!(
            "an {codec} bit rate outside {} to {} bits a second",
            range.start(),
            range.end()
        )));
    }
    if !is_path(program) {
        return Err(encoder_error(format!(
            "the {codec} encoder program must be a path, not a name: {}",
            program.display()
        )));
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn encode_with(
    decode: impl FnOnce(Option<usize>, &mut Feed<'_>) -> Result<(coreav_audio::Summary, u64), Error>,
    encode: &Encode<'_>,
    part: Option<AudioRange>,
    limits: &coreav_audio::Limits,
    launcher: Option<&ExecLauncher>,
    limit: impl Into<TimeLimit>,
    output: &Path,
    max_spool_bytes: u64,
) -> Result<EncodedAudio, Error> {
    let limit = limit.into();
    let (requested, bitrate, range) = match encode {
        Encode::Opus(s) => (s.stream, s.bitrate, MIN_BITRATE..=max_bitrate(8)),
        Encode::Aac(s, _) => (s.stream, s.bitrate, aac::MIN_BITRATE..=aac::MAX_BITRATE),
        Encode::Mp3(s, _) => {
            let bitrate = s.mode.bitrate()?;
            (s.stream, bitrate, mp3::MIN_BITRATE..=mp3::MAX_BITRATE)
        }
    };
    check_encoder(encode.codec(), bitrate, range, encode.program())?;
    let spool = Spool::create(
        output,
        match encode {
            Encode::Opus(_) => "opus",
            Encode::Aac(..) => "aac",
            Encode::Mp3(..) => "mp3",
        },
    )?;
    let raw = match encode {
        Encode::Opus(_) => None,
        Encode::Aac(..) => Some(Spool::create(output, "mkv")?),
        Encode::Mp3(..) => Some(Spool::create(output, "mp3-raw")?),
    };
    let mut feed = Feed {
        encode,
        launcher,
        limit: limit.clone(),
        spool: raw.as_ref().unwrap_or(&spool),
        max_spool_bytes,
        range: part,
        wanted: 0..u64::MAX,
        bounds: None,
        received: 0,
        held: Vec::new(),
        past: false,
        leading: 0,
        jumps: Vec::new(),
        started: None,
        error: None,
    };
    let decoded = decode(requested, &mut feed);
    let Feed {
        mut started,
        error,
        held,
        past,
        leading,
        jumps,
        ..
    } = feed;
    let (summary, start_ns) = match (decoded, error) {
        (_, Some(e)) => return Err(e),
        (Err(Error::Audio(coreav_audio::Error::NoSuchStream)), None) if requested.is_none() => {
            return Err(Error::Unsupported(
                "the source has no audio stream CoreAV decodes".into(),
            ));
        }
        (Err(e), None) => return Err(e),
        (Ok(summary), None) => summary,
    };
    if let Some(warning) = summary
        .warnings
        .iter()
        .find(|w| matches!(w, Warning::EditListIgnored | Warning::DemuxStopped { .. }))
    {
        // The decoded samples would not be the stream's presentation.
        return Err(Error::Unsupported(format!("the audio stream: {warning}")));
    }
    if part.is_some_and(|part| {
        start_ns != part.origin_ns
            || summary.timeline.start != 0
            || !summary.timeline.silence.is_empty()
    }) {
        return Err(Error::Unsupported(
            "a seek or an output limit beside audio with empty edits or a later start".into(),
        ));
    }
    if let Some(started) = started.as_mut().filter(|_| !past && !held.is_empty()) {
        started.send(&held, encode).map_err(Error::Encode)?;
    }
    let Some(started) = started.filter(|s| s.sent.load(Ordering::SeqCst) > 0) else {
        return Err(Error::NoAudioSamples);
    };
    let encoder = started.process.encoder(encode);
    let Started {
        mut process,
        channels,
        rate,
        bitrate,
        sent,
        order: _,
        #[cfg(feature = "input-capture")]
        capture,
    } = started;
    let samples = sent.load(Ordering::SeqCst);
    // Opus counts at 48 kHz whatever rate its encoder was given.
    let input_rate = rate;
    let (rate, samples) = match encode {
        Encode::Opus(_) => (
            SAMPLE_RATE,
            samples.saturating_mul(u64::from(SAMPLE_RATE / rate.max(1))),
        ),
        Encode::Aac(..) | Encode::Mp3(..) => (rate, samples),
    };
    let guard = if matches!(encode, Encode::Mp3(..)) {
        let frame = if rate >= 32_000 { 1152u64 } else { 576 };
        let guard = (frame - samples % frame) % frame;
        if guard > 0 {
            sent.fetch_add(guard, Ordering::SeqCst);
            let bytes = usize::try_from(guard * 4 * u64::from(channels))
                .map_err(|_| encoder_error("MP3 EOF guard size overflow".into()))?;
            process.enqueue(vec![0; bytes]).map_err(Error::Encode)?;
        }
        u16::try_from(guard).map_err(|_| encoder_error("MP3 EOF guard sample overflow".into()))?
    } else {
        0
    };
    let (output, stderr) = process
        .finish(matches!(encode, Encode::Mp3(..)))
        .map_err(Error::Encode)?;
    let (sizes, pre_skip, description, duration) = match output {
        Output::Opus(Packets {
            reader,
            settings,
            mut file,
            sizes,
            ..
        }) => {
            let pre_skip = reader.finish().map_err(|e| encoder_error(e.to_string()))?;
            file.flush().map_err(|e| Error::Spool(e.kind()))?;
            drop(file);
            let count = u64::try_from(sizes.len()).unwrap_or(u64::MAX);
            if count != packets_for(pre_skip, samples, settings.frame_samples) {
                return Err(encoder_error(format!(
                    "the Opus encoder wrote {count} packets for {samples} samples"
                )));
            }
            let source_rate = match encode {
                Encode::Opus(s) => s.options.sample_rate,
                Encode::Aac(..) | Encode::Mp3(..) => None,
            }
            .unwrap_or(summary.stream.sample_rate);
            let entry = sample_entry(channels, pre_skip, source_rate)?;
            let roll =
                u16::try_from(PRE_ROLL.div_ceil(settings.frame_samples.max(1))).unwrap_or(u16::MAX);
            (
                sizes,
                pre_skip,
                Description::Mp4 { entry, roll },
                settings.frame_samples,
            )
        }
        Output::External(Stdout {
            mut file, codec, ..
        }) => {
            file.flush().map_err(|e| Error::Spool(e.kind()))?;
            drop(file);
            let raw = raw.ok_or_else(|| encoder_error("no external audio spool file".into()))?;
            let mut written = TimedSource {
                source: BufferedSource::new(
                    FileSource::from_file(raw.handle()?).map_err(spool_read)?,
                ),
                limit: limit.clone(),
            };
            let (frames, pre_skip, description, duration) = match codec {
                External::Aac => {
                    let expected = aac::Expected {
                        sample_rate: rate,
                        channels,
                        samples,
                    };
                    let read = checked_readback(
                        aac::read_output(&mut written, &expected, &limits.matroska),
                        &limit,
                    )?;
                    let entry = aac_sample_entry(&read.config, rate, channels)?;
                    (
                        read.frames
                            .iter()
                            .map(|f| (f.offset, f.size))
                            .collect::<Vec<_>>(),
                        read.priming,
                        Description::Mp4 {
                            entry,
                            roll: AAC_ROLL,
                        },
                        aac::FRAME_SAMPLES,
                    )
                }
                External::Mp3 => {
                    let expected = mp3::Expected {
                        sample_rate: rate,
                        channels,
                        samples: sent.load(Ordering::SeqCst),
                        guard,
                        variable: matches!(
                            encode,
                            Encode::Mp3(
                                Mp3Audio {
                                    mode: mp3::Mode::Quality(_),
                                    ..
                                },
                                _
                            )
                        ),
                    };
                    let mut read = checked_readback(
                        mp3::read_output(&mut written, &expected, &limits.matroska),
                        &limit,
                    )?;
                    read.info.encoder =
                        mp3::encoder_identity(&stderr).map_err(|e| encoder_error(e.to_string()))?;
                    (
                        read.frames
                            .iter()
                            .map(|f| (f.offset, f.size))
                            .collect::<Vec<_>>(),
                        read.priming,
                        Description::Mp3(read.info),
                        read.frame_samples,
                    )
                }
            };
            let mut file = BufWriter::with_capacity(1 << 16, spool.handle()?);
            let mut frame = Vec::new();
            for &(offset, size) in &frames {
                if !limit.step() {
                    return Err(Error::Decode(coreav_decode::Error::new(
                        ErrorKind::Timeout,
                        "the audio encode took longer than its timeout",
                    )));
                }
                frame.resize(usize::try_from(size).unwrap_or(usize::MAX), 0);
                written
                    .read_exact_at(offset, &mut frame)
                    .map_err(spool_read)?;
                file.write_all(&frame).map_err(|e| Error::Spool(e.kind()))?;
            }
            file.flush().map_err(|e| Error::Spool(e.kind()))?;
            let pre_skip = u16::try_from(pre_skip)
                .map_err(|_| encoder_error("an audio delay above 65535 samples".into()))?;
            (
                frames.iter().map(|f| f.1).collect(),
                pre_skip,
                description,
                duration,
            )
        }
    };
    #[cfg(feature = "input-capture")]
    let input_capture = capture
        .map(|capture| {
            let sha256 = crate::capture::file_sha256(encode.program())
                .map_err(|e| Error::Spool(e.kind()))?;
            if sha256 != capture.encoder_sha256 {
                return Err(encoder_error(
                    "the captured encoder executable changed".into(),
                ));
            }
            Ok(EncoderInput {
                format: "f32le",
                pcm: capture
                    .pending
                    .finish(samples, channels)
                    .map_err(|e| encoder_error(e.to_string()))?,
                encoder_sha256: sha256,
                argv: capture.argv,
                launcher_argv: capture.launcher_argv,
                sample_rate: rate,
                channel_mask: capture.channel_mask,
                start_ticks: ticks(start_ns, rate),
                sandboxed: launcher.is_some(),
                address_space: launcher.map(|_| AAC_ENCODER_MEMORY),
                open_files: launcher
                    .and_then(|_| EncoderLimits::new(AAC_ENCODER_MEMORY).open_files),
            })
        })
        .transpose()?;
    let count = sizes.len();
    let scale = u64::from(rate / input_rate.max(1));
    let times = times(count, duration, pre_skip, samples, &jumps, scale);
    Ok(EncodedAudio {
        summary: AudioSummary {
            stream_index: summary.stream_index,
            codec: summary.stream.codec,
            sample_rate: summary.stream.sample_rate,
            source_channels: summary.stream.channels,
            encoder,
            channels,
            bitrate,
            samples: times.presented,
            packets: u64::try_from(count).unwrap_or(u64::MAX),
            pre_skip,
            #[cfg(feature = "input-capture")]
            input_capture,
        },
        description,
        timescale: rate,
        input_rate,
        start: ticks(start_ns, rate).saturating_add(leading.saturating_mul(scale)),
        samples: sizes
            .into_iter()
            .zip(times.durations)
            .map(|(size, duration)| AudioSample { size, duration })
            .collect(),
        packet_samples: duration,
        leading_silence: summary.timeline.start,
        uneven_times: summary.uneven_times,
        spool: Arc::new(spool),
    })
}

/// When the encoded packets start and the presentation ends.
struct Times {
    /// From each packet's start to the next one's, and the last one's own.
    durations: Vec<u32>,
    /// From the first presented sample to the end of the last.
    presented: u64,
}

/// The times of `count` packets of `frame` samples that hold `pre_skip`
/// samples and the `samples` sent: each starts when its first sample does,
/// but at least a tick after the one before it, as `ffmpeg` writes them.
/// `jumps` are the places among the samples sent where the time of the
/// next one moves, in `scale` ticks each. A gap past 32 bits is closed.
fn times(
    count: usize,
    frame: u32,
    pre_skip: u16,
    samples: u64,
    jumps: &[(u64, i64)],
    scale: u64,
) -> Times {
    let (step, skip) = (u64::from(frame), u64::from(pre_skip));
    let end = skip.saturating_add(samples);
    let mut jumps = jumps.iter().peekable();
    let mut durations = vec![frame; count];
    let (mut first, mut time, mut shift, mut last) = (0u64, 0u64, 0i64, end);
    for index in 0..count {
        while let Some((_, jump)) =
            jumps.next_if(|(at, _)| at.saturating_mul(scale).saturating_add(skip) <= first)
        {
            shift = shift.saturating_add(jump.saturating_mul(scale as i64));
        }
        if let Some(before) = index.checked_sub(1).and_then(|i| durations.get_mut(i)) {
            let start = first.saturating_add_signed(shift).max(time + 1);
            *before = u32::try_from(start - time).unwrap_or_else(|_| {
                shift = shift.saturating_sub_unsigned(start - time - step);
                frame
            });
            time += u64::from(*before);
        }
        if first < end {
            last = time.saturating_add((end - first).min(step));
        }
        first = first.saturating_add(step);
    }
    Times {
        durations,
        presented: last.saturating_sub(skip).max(1),
    }
}

/// Checks the requested encoder with an empty raw-PCM encode through
/// `launcher`, killed at `limit`, before decoding the source.
fn probe_encoder(
    program: &Path,
    launcher: Option<&ExecLauncher>,
    limit: impl Into<TimeLimit>,
    codec: &str,
) -> Result<(), Error> {
    let limit = limit.into();
    struct Answer(Vec<u8>);
    impl Sink for Answer {
        fn write(&mut self, bytes: &[u8]) -> Result<bool, coreav_decode::Error> {
            let room = PROBE_ANSWER.saturating_sub(self.0.len());
            if bytes.len() > room {
                return Err(coreav_decode::Error::new(
                    ErrorKind::Limit,
                    "the audio encoder probe exceeded its output limit",
                ));
            }
            self.0
                .extend_from_slice(bytes.get(..room.min(bytes.len())).unwrap_or_default());
            Ok(false)
        }
    }
    let args = if codec == "libmp3lame" {
        mp3::encode_args(48000, 1, mp3::Mode::Constant(None))
    } else {
        aac::encode_args(48000, 1, None)
    };
    let name = if codec == "aac" {
        "the AAC encoder"
    } else {
        "the MP3 encoder"
    };
    let command = command(
        program,
        &args,
        HugePages::Kept,
        launcher,
        &EncoderLimits::new(AAC_ENCODER_MEMORY),
        &limit,
    );
    let Answer(answer) = Process::spawn(
        name,
        "sample blocks",
        command,
        program,
        &limit,
        Answer(Vec::new()),
    )
    .and_then(Process::finish)
    .map_err(|error| {
        if error.kind == ErrorKind::Backend
            && error
                .message
                .starts_with(&format!("{name} failed (exit status: "))
            && error
                .message
                .contains(&format!("Unknown encoder '{codec}'"))
        {
            Error::Unsupported(format!("the ffmpeg program has no {codec} encoder"))
        } else {
            Error::Encode(error)
        }
    })?;
    if answer.is_empty() {
        return Err(Error::Unsupported(format!(
            "the ffmpeg program {} has no {codec} encoder; install FFmpeg with that encoder",
            program.display()
        )));
    }
    let signature: &[u8] = if codec == "aac" {
        b"\x1a\x45\xdf\xa3"
    } else {
        b"ID3\x04\0\0"
    };
    if !answer.starts_with(signature) {
        return Err(encoder_error(format!(
            "invalid {codec} encoder probe output"
        )));
    }
    Ok(())
}

/// How many packets [`starts_late`] reads.
const START_PACKETS: usize = 64;

/// Whether the stream `index` of an MP4 source has a single media edit after
/// at most one empty edit, or presents one of its first packets after time 0,
/// with none of them before it.
fn starts_late<S: Source>(source: &mut S, index: usize, limits: &coreav_audio::Limits) -> bool {
    use coreav_isobmff as mp4;
    let audio = mp4::Allowlist::new(&[
        mp4::Codec::Aac,
        mp4::Codec::Mp3,
        mp4::Codec::Opus,
        mp4::Codec::Flac,
        mp4::Codec::Pcm,
    ]);
    mp4::probe(&mut *source, &limits.isobmff, &audio).is_ok_and(|movie| {
        let mut budget = mp4::Budget::new(&limits.isobmff);
        movie
            .tracks
            .iter()
            .find(|track| track.stream_index == index)
            .is_some_and(|track| {
                matches!(track.edit_list, mp4::EditList::Simple { .. })
                    || movie
                        .packets(track.index, source, &limits.isobmff, &mut budget)
                        .is_ok_and(|packets| {
                            let mut times = packets
                                .take(START_PACKETS)
                                .map_while(Result::ok)
                                .filter_map(|p| Some((p.pts?.round(), p.presented)))
                                .peekable();
                            times.peek().is_some_and(|(first, _)| *first >= 0)
                                && times.any(|(time, presented)| presented && time > 0)
                        })
            })
    })
}

/// Where the stream `index` of a Matroska source starts on the segment's
/// timeline, in nanoseconds: its first frame's presentation time
/// (`coreav_mkv::Packet::pts_ns`) plus `CodecDelay`, the samples the
/// decoder drops from its start (RFC 9559 5.1.4.1.24), as the remux
/// presents a copied stream (`docs/design/mkv-remux.md`, "Edit lists").
/// The decoder writes the frames from the first one on, so the encode would
/// otherwise start the stream at time 0. 0 for an MP4 source, whose leading
/// empty edit the decoder writes as silence, and for no stream named. A
/// start before 0, or one not known, is refused.
fn matroska_start<S: Source>(
    source: &mut S,
    index: Option<usize>,
    limits: &coreav_audio::Limits,
) -> Result<u64, Error> {
    use coreav_mkv as mkv;
    let audio_error = |e: coreav_audio::Error| Error::Audio(e);
    let mut prefix = [0u8; 4];
    if source.len().map_err(|e| audio_error(e.into()))? >= 4 {
        source
            .read_exact_at(0, &mut prefix)
            .map_err(|e| audio_error(e.into()))?;
    }
    let Some(index) = index.filter(|_| mkv::sniff(&prefix)) else {
        return Ok(0);
    };
    let segment = mkv::probe(&mut *source, &limits.matroska, &mkv::Allowlist::all())
        .map_err(|e| audio_error(e.into()))?;
    let Some(track) = segment.tracks.iter().position(|t| t.stream_index == index) else {
        return Ok(0);
    };
    for packet in segment.packets(&mut *source, &limits.matroska) {
        let packet = packet.map_err(|e| audio_error(e.into()))?;
        if packet.track != track {
            continue;
        }
        let delay = segment.tracks.get(track).map_or(0, |t| t.codec_delay);
        let start = packet
            .pts_ns(&segment)
            .and_then(|ns| ns.checked_add(i128::from(delay)));
        return match start.map(u64::try_from) {
            Some(Ok(ns)) => Ok(ns),
            Some(Err(_)) => Err(Error::Unsupported(
                "an audio stream that starts before time 0 (the audio encode does not trim it)"
                    .into(),
            )),
            None => Err(Error::Unsupported(
                "an audio stream whose start time is not known".into(),
            )),
        };
    }
    Ok(0)
}

/// `ns` nanoseconds in ticks of `rate` per second, to the nearest tick.
fn ticks(ns: u64, rate: u32) -> u64 {
    let ticks = (u128::from(ns) * u128::from(rate) + 500_000_000) / 1_000_000_000;
    u64::try_from(ticks).unwrap_or(u64::MAX)
}

/// The `Opus` sample entry with its `dOps` box (opus-codec.org
/// "Encapsulation of Opus in ISO Base Media File Format", 4.3.1 and 4.3.2):
/// `channels` output channels, channel mapping family 0 (mono or stereo) or
/// 1 (more), the pre-skip, the source's sample rate as the input rate and no gain.
pub fn sample_entry(channels: u8, pre_skip: u16, input_rate: u32) -> Result<Vec<u8>, Error> {
    let mut payload = vec![0, channels];
    payload.extend_from_slice(&pre_skip.to_be_bytes());
    payload.extend_from_slice(&input_rate.to_be_bytes());
    payload.extend_from_slice(&0i16.to_be_bytes());
    payload.extend_from_slice(&ogg::mapping(channels));
    audio_sample_entry(
        FourCc(*b"Opus"),
        u16::from(channels),
        16,
        SAMPLE_RATE,
        &[RawBox {
            kind: FourCc(*b"dOps"),
            payload,
        }],
    )
    .map_err(|e| encoder_error(format!("the Opus sample entry: {e}")))
}

/// The `mp4a` sample entry of AAC (ISO/IEC 14496-14 5.6): `channels`
/// channels at `rate` Hz, with an `esds` box holding `config`, the
/// stream's `AudioSpecificConfig`.
pub fn aac_sample_entry(config: &[u8], rate: u32, channels: u8) -> Result<Vec<u8>, Error> {
    audio_sample_entry(
        FourCc(*b"mp4a"),
        u16::from(channels),
        16,
        rate,
        &[RawBox {
            kind: FourCc(*b"esds"),
            payload: esds(config),
        }],
    )
    .map_err(|e| encoder_error(format!("the AAC sample entry: {e}")))
}

/// The `mp4a` sample entry of MP3 at `rate` Hz (ISO/IEC 14496-14 5.6), at
/// the sampling frequencies ISO/IEC 14496-1 has an object type for: not
/// the 8, 11.025 and 12 kHz of MPEG-2.5.
///
/// `rates` are its decoding buffer in bytes, and its maximum and average bit
/// rates.
pub fn mp3_sample_entry(rate: u32, channels: u8, rates: [u32; 3]) -> Result<Vec<u8>, Error> {
    let payload = mpeg_audio_esds(rate, rates)
        .ok_or_else(|| Error::Unsupported(format!("MP3 audio at {rate} Hz in MP4 output")))?;
    audio_sample_entry(
        FourCc(*b"mp4a"),
        u16::from(channels),
        16,
        rate,
        &[RawBox {
            kind: FourCc(*b"esds"),
            payload,
        }],
    )
    .map_err(|e| encoder_error(format!("the MP3 sample entry: {e}")))
}

fn encoder_error(message: String) -> Error {
    Error::Encode(coreav_decode::Error::new(ErrorKind::Backend, message))
}

fn transcode_timeout() -> Error {
    Error::Decode(coreav_decode::Error::new(
        ErrorKind::Timeout,
        "the transcode took longer than its timeout",
    ))
}

struct TimedSource<S> {
    source: S,
    limit: TimeLimit,
}

impl<S> TimedSource<S> {
    fn check(&self) -> Result<(), coreav_isobmff::Error> {
        if !self.limit.step() {
            return Err(coreav_isobmff::Error::Io(std::io::ErrorKind::TimedOut));
        }
        Ok(())
    }
}

impl<S: Source> Source for TimedSource<S> {
    fn len(&mut self) -> Result<u64, coreav_isobmff::Error> {
        self.check()?;
        let len = self.source.len()?;
        self.check()?;
        Ok(len)
    }

    fn read_exact_at(
        &mut self,
        offset: u64,
        bytes: &mut [u8],
    ) -> Result<(), coreav_isobmff::Error> {
        self.check()?;
        self.source.read_exact_at(offset, bytes)?;
        self.check()
    }
}

fn checked_readback<T, E: std::fmt::Display>(
    result: Result<T, E>,
    limit: impl Into<TimeLimit>,
) -> Result<T, Error> {
    let limit = limit.into();
    if limit.reached() {
        return Err(Error::Decode(coreav_decode::Error::new(
            ErrorKind::Timeout,
            "the audio encode took longer than its timeout",
        )));
    }
    result.map_err(|error| encoder_error(error.to_string()))
}

/// The decoded samples' way to the encoder: it starts the encoder once the
/// decoder names the output's channels and rate.
struct Feed<'a> {
    encode: &'a Encode<'a>,
    launcher: Option<&'a ExecLauncher>,
    limit: TimeLimit,
    /// Where the encoder's output goes: the Opus packets, or the AAC
    /// encoder's Matroska.
    spool: &'a Spool,
    max_spool_bytes: u64,
    /// The part encoded.
    range: Option<AudioRange>,
    /// The decoded samples to encode, and the one after them, which tells
    /// that the stream goes on.
    wanted: Range<u64>,
    /// The range's end in samples at the decoded rate, once the format is known:
    /// the samples sent at once, and those held back until the stream
    /// turns out to end by them.
    bounds: Option<(u64, u64)>,
    /// Samples written by the decoder from the first one encoded.
    received: u64,
    /// The held-back samples.
    held: Vec<u8>,
    /// Whether the stream went past the held-back samples.
    past: bool,
    /// Samples between the start and the first one sent.
    leading: u64,
    /// Where the time of the next sample moves: the samples sent or held back
    /// before it, and by how many.
    jumps: Vec<(u64, i64)>,
    started: Option<Started>,
    /// The error that stopped the decode, which the decoder reports only
    /// as an output error.
    error: Option<Error>,
}

/// The encoder at work.
enum Running {
    Process(Process<Output>),
    #[cfg(feature = "opus-native")]
    Native(Box<crate::native_opus::NativeOpus<Output>>),
}

impl Running {
    fn encoder(&self, encode: &Encode<'_>) -> &'static str {
        match (self, encode) {
            #[cfg(feature = "opus-native")]
            (Self::Native(_), _) => NATIVE_OPUS,
            (Self::Process(_), Encode::Opus(_)) => LIBOPUS,
            (Self::Process(_), Encode::Aac(..)) => "aac",
            (Self::Process(_), Encode::Mp3(..)) => "libmp3lame",
        }
    }

    fn enqueue(&mut self, samples: Vec<u8>) -> Result<(), coreav_decode::Error> {
        match self {
            Self::Process(process) => process.enqueue(samples),
            #[cfg(feature = "opus-native")]
            Self::Native(encoder) => encoder.enqueue(&samples),
        }
    }

    /// Ends the encode; returns its output and, with `diagnostics`, what a
    /// process wrote to its standard error.
    fn finish(self, diagnostics: bool) -> Result<(Output, String), coreav_decode::Error> {
        match self {
            Self::Process(process) if diagnostics => process.finish_with_stderr(),
            Self::Process(process) => process.finish().map(|output| (output, String::new())),
            #[cfg(feature = "opus-native")]
            Self::Native(encoder) => encoder.finish().map(|output| (output, String::new())),
        }
    }
}

struct Started {
    process: Running,
    channels: u8,
    /// The samples' rate in Hz.
    rate: u32,
    bitrate: Option<u32>,
    /// Samples per channel sent to the encoder.
    sent: Arc<AtomicU64>,
    /// The encoder's channel order, when it is not the decoder's.
    order: Option<&'static [usize]>,
    #[cfg(feature = "input-capture")]
    capture: Option<CaptureStarted>,
}

impl Started {
    /// Sends decoded samples, whole for every channel, to the encoder.
    fn send(&mut self, samples: &[u8], encode: &Encode<'_>) -> Result<(), coreav_decode::Error> {
        let frame = 4 * u64::from(self.channels);
        let count = u64::try_from(samples.len()).unwrap_or(u64::MAX) / frame;
        // Counted before the encoder can answer: its output is checked
        // against the samples sent.
        self.sent.fetch_add(count, Ordering::SeqCst);
        let samples = match self.order {
            Some(order) => reordered(samples, order),
            None => samples.to_vec(),
        };
        self.process.enqueue(match encode {
            Encode::Aac(..) => bounded(samples),
            Encode::Mp3(..) | Encode::Opus(_) => samples,
        })
    }
}

#[cfg(feature = "input-capture")]
struct CaptureStarted {
    pending: crate::capture::Pending,
    encoder_sha256: String,
    argv: Vec<String>,
    launcher_argv: Vec<String>,
    channel_mask: u32,
}

impl Feed<'_> {
    /// Records `error` and returns what stops the decoder.
    fn stop(&mut self, error: Error) -> coreav_audio::Error {
        self.error.get_or_insert(error);
        coreav_audio::Error::Output(std::io::Error::other(format!(
            "the {} encode stopped",
            self.encode.codec()
        )))
    }

    fn start_encoder(&mut self, format: &OutputFormat) -> Result<Started, Error> {
        let codec = self.encode.codec();
        let order = matches!(self.encode, Encode::Opus(s) if s.options.surround)
            .then(|| surround_order(format.channel_mask))
            .flatten()
            .filter(|order| order.len() == usize::from(format.channels));
        let channels = u8::try_from(format.channels)
            .ok()
            .filter(|c| matches!(c, 1 | 2) || order.is_some())
            .ok_or_else(|| {
                Error::Unsupported(format!(
                    "{codec} encoding of {} channels in this layout",
                    format.channels
                ))
            })?;
        if format.format != SampleFormat::F32 {
            return Err(encoder_error("the decoder's output is not float".into()));
        }
        let rate = format.sample_rate;
        let sent = Arc::new(AtomicU64::new(0));
        let file = BufWriter::with_capacity(1 << 16, self.spool.handle()?);
        let (bitrate, args, memory, output) = match self.encode {
            Encode::Opus(settings) => {
                let options = &settings.options;
                let default = Settings::new(channels, rate);
                let settings = Settings {
                    bitrate: settings.bitrate.unwrap_or(default.bitrate),
                    vbr: options.vbr,
                    application: options.application,
                    frame_samples: options.frame_samples,
                    complexity: options.complexity,
                    bandwidth: options.bandwidth,
                    fec: options.fec,
                    packet_loss: options.packet_loss,
                    sixteen_bit: options.sixteen_bit,
                    ..default
                };
                settings
                    .check()
                    .map_err(|why| Error::Unsupported(format!("Opus encoding: {why}")))?;
                let packets = Packets {
                    reader: PacketReader::new(&settings),
                    settings,
                    sent: Arc::clone(&sent),
                    file,
                    bytes: 0,
                    max_bytes: self.max_spool_bytes,
                    sizes: Vec::new(),
                };
                let output = Output::Opus(packets);
                #[cfg(feature = "opus-native")]
                let output = if options.native {
                    match crate::native_opus::NativeOpus::new(&settings, &self.limit, output) {
                        Ok(encoder) => {
                            return Ok(Started {
                                process: Running::Native(Box::new(encoder)),
                                channels,
                                rate,
                                bitrate: Some(settings.bitrate),
                                sent,
                                order,
                                #[cfg(feature = "input-capture")]
                                capture: None,
                            });
                        }
                        Err(output) => output,
                    }
                } else {
                    output
                };
                (
                    Some(settings.bitrate),
                    settings.args(),
                    ENCODER_MEMORY,
                    output,
                )
            }
            Encode::Aac(settings, _) => {
                if !aac::takes_rate(rate) {
                    return Err(Error::Unsupported(format!(
                        "AAC encoding at {rate} Hz: CoreAV encodes AAC-LC at the rates of 8 to \
                         64 kHz that AAC defines, and does not resample"
                    )));
                }
                let stdout = Stdout {
                    codec: External::Aac,
                    sent: Arc::clone(&sent),
                    file,
                    bytes: 0,
                    max_bytes: self.max_spool_bytes,
                };
                (
                    settings.bitrate,
                    aac::encode_args(rate, channels, settings.bitrate),
                    AAC_ENCODER_MEMORY,
                    Output::External(stdout),
                )
            }
            Encode::Mp3(settings, _) => {
                if !mp3::takes_rate(rate) {
                    return Err(Error::Unsupported(format!(
                        "MP3 encoding at {rate} Hz without resampling"
                    )));
                }
                let bitrate = match settings.mode {
                    mp3::Mode::Constant(rate) => rate,
                    mp3::Mode::Quality(_) => None,
                };
                (
                    bitrate,
                    mp3::encode_args(rate, channels, settings.mode),
                    AAC_ENCODER_MEMORY,
                    Output::External(Stdout {
                        codec: External::Mp3,
                        sent: Arc::clone(&sent),
                        file,
                        bytes: 0,
                        max_bytes: self.max_spool_bytes,
                    }),
                )
            }
        };
        let program = self.encode.program();
        #[cfg(feature = "input-capture")]
        let (mut capture, recording) = match self.encode {
            Encode::Aac(settings, _) if settings.input_capture.is_some() => {
                let target = settings
                    .input_capture
                    .as_ref()
                    .ok_or_else(|| encoder_error("no capture target".into()))?;
                let encoder_sha256 =
                    crate::capture::file_sha256(program).map_err(|e| Error::Spool(e.kind()))?;
                let argv = args
                    .iter()
                    .map(|arg| {
                        arg.to_str()
                            .map(str::to_owned)
                            .ok_or_else(|| encoder_error("non-UTF-8 encoder arguments".into()))
                    })
                    .collect::<Result<Vec<_>, _>>()?;
                let (recording, pending) = target.create().map_err(|e| Error::Spool(e.kind()))?;
                (
                    Some(CaptureStarted {
                        pending,
                        encoder_sha256,
                        argv,
                        launcher_argv: Vec::new(),
                        channel_mask: format.channel_mask,
                    }),
                    Some(recording),
                )
            }
            _ => (None, None),
        };
        let command = command(
            program,
            &args,
            HugePages::Kept,
            self.launcher,
            &EncoderLimits::new(memory),
            &self.limit,
        );
        #[cfg(feature = "input-capture")]
        if let Some(capture) = capture.as_mut() {
            capture.launcher_argv = command
                .get_args()
                .map(|arg| {
                    arg.to_str()
                        .map(str::to_owned)
                        .ok_or_else(|| encoder_error("non-UTF-8 launcher arguments".into()))
                })
                .collect::<Result<Vec<_>, _>>()?;
        }
        #[cfg(not(feature = "input-capture"))]
        let process = Process::spawn(
            self.encode.name(),
            "sample blocks",
            command,
            program,
            &self.limit,
            output,
        )
        .map_err(Error::Encode)?;
        #[cfg(feature = "input-capture")]
        let process = match recording {
            Some(recording) => Process::spawn_captured(
                self.encode.name(),
                command,
                program,
                &self.limit,
                output,
                recording,
            ),
            None => Process::spawn(
                self.encode.name(),
                "sample blocks",
                command,
                program,
                &self.limit,
                output,
            ),
        }
        .map_err(Error::Encode)?;
        Ok(Started {
            process: Running::Process(process),
            channels,
            rate,
            bitrate,
            sent,
            order,
            #[cfg(feature = "input-capture")]
            capture,
        })
    }
}

/// For each channel of an Opus surround stream (RFC 7845 section 5.1.1.2),
/// its place among the channels of the speakers `mask`, which WAV orders by
/// their bits. These are the layouts mapping family 1 defines.
fn surround_order(mask: u32) -> Option<&'static [usize]> {
    Some(match mask {
        0x7 => &[0, 2, 1],
        0x33 => &[0, 1, 2, 3],
        0x37 => &[0, 2, 1, 3, 4],
        0x3F => &[0, 2, 1, 4, 5, 3],
        0x70F => &[0, 2, 1, 5, 6, 4, 3],
        0x63F => &[0, 2, 1, 6, 7, 4, 5, 3],
        _ => return None,
    })
}

/// `samples`, interleaved frames of 4-byte samples, with each frame's
/// channels taken in `order`.
fn reordered(samples: &[u8], order: &[usize]) -> Vec<u8> {
    let mut out = Vec::with_capacity(samples.len());
    for frame in samples.chunks_exact(4 * order.len()) {
        for &channel in order {
            out.extend_from_slice(frame.get(4 * channel..4 * channel + 4).unwrap_or(&[0; 4]));
        }
    }
    out
}

/// The largest sample sent to FFmpeg's `aac`, 72 dB above full scale. From
/// about 30,000 it can loop without end.
const MAX_AAC_SAMPLE: f32 = 4096.0;

/// `samples`, 32-bit floats, within [`MAX_AAC_SAMPLE`]. A NaN stays: the
/// encoder fails on it.
fn bounded(mut samples: Vec<u8>) -> Vec<u8> {
    for bytes in samples.chunks_exact_mut(4) {
        let sample = <[u8; 4]>::try_from(&*bytes).map_or(0.0, f32::from_le_bytes);
        if sample.abs() > MAX_AAC_SAMPLE {
            bytes.copy_from_slice(&MAX_AAC_SAMPLE.copysign(sample).to_le_bytes());
        }
    }
    samples
}

/// Starts the encoder with the first samples, so that a decode without any
/// leaves the feed unused.
struct LateStart<'a, 'b> {
    feed: &'a mut Feed<'b>,
    format: Option<OutputFormat>,
    /// Samples at 48 kHz of silence to encode before the first.
    lead: u16,
}

impl coreav_audio::Sink for LateStart<'_, '_> {
    fn start(&mut self, format: &OutputFormat) -> Result<(), coreav_audio::Error> {
        self.format = Some(*format);
        Ok(())
    }

    fn write(&mut self, samples: &[u8]) -> Result<(), coreav_audio::Error> {
        if let Some(format) = self.format.take() {
            self.feed.start(&format)?;
            let frames =
                u64::from(self.lead) * u64::from(format.sample_rate) / u64::from(SAMPLE_RATE);
            let silence = usize::try_from(frames).unwrap_or(0) * usize::from(format.channels) * 4;
            if silence > 0 {
                self.feed.write(&vec![0; silence])?;
            }
        }
        self.feed.write(samples)
    }

    fn jump(&mut self, samples: i64) -> Result<(), coreav_audio::Error> {
        self.feed.jump(samples)
    }
}

impl coreav_audio::Sink for Feed<'_> {
    fn start(&mut self, format: &OutputFormat) -> Result<(), coreav_audio::Error> {
        if let Some(range) = self.range {
            let rate = format.sample_rate;
            let bounds = range
                .end
                .map(|end| end_samples(end, rate, self.encode))
                .transpose();
            match (samples_in(range.start, rate).and_then(rounded), bounds) {
                (Ok(start), Ok(bounds)) => {
                    let end = bounds.map_or(u64::MAX, |(_, hold)| {
                        start.saturating_add(hold).saturating_add(1)
                    });
                    self.wanted = start..end;
                    self.bounds = bounds;
                }
                (Err(e), _) | (_, Err(e)) => return Err(self.stop(e)),
            }
        }
        match self.start_encoder(format) {
            Ok(started) => {
                self.started = Some(started);
                Ok(())
            }
            Err(e) => Err(self.stop(e)),
        }
    }

    fn write(&mut self, samples: &[u8]) -> Result<(), coreav_audio::Error> {
        if !self.limit.step() {
            return Err(self.stop(transcode_timeout()));
        }
        let Some(started) = self.started.as_mut() else {
            return Err(self.stop(encoder_error("samples before the format".into())));
        };
        let frame = 4 * u64::from(started.channels);
        let mut count = u64::try_from(samples.len()).unwrap_or(u64::MAX) / frame;
        if let Some((send, hold)) = self.bounds {
            let first = self.received;
            self.received = first.saturating_add(count);
            let sent = send.saturating_sub(first).min(count);
            if self.received > hold {
                self.past = true;
                self.held.clear();
            } else {
                let byte = |n: u64| usize::try_from(n * frame).unwrap_or(usize::MAX);
                self.held
                    .extend_from_slice(samples.get(byte(sent)..byte(count)).unwrap_or_default());
            }
            count = sent;
            if count == 0 {
                return Ok(());
            }
        }
        let bytes = usize::try_from(count * frame).unwrap_or(usize::MAX);
        let samples = samples.get(..bytes).unwrap_or(samples);
        match started.send(samples, self.encode) {
            Ok(()) => Ok(()),
            Err(e) => Err(self.stop(Error::Encode(e))),
        }
    }

    fn jump(&mut self, mut samples: i64) -> Result<(), coreav_audio::Error> {
        let at = self.started.as_ref().map_or(0, |started| {
            let held = self.held.len() / (4 * usize::from(started.channels));
            started.sent.load(Ordering::SeqCst) + held as u64
        });
        let end = self.range.and_then(|range| range.end);
        if let (0, Some(AudioEnd::After(_)), Some((send, hold))) = (at, end, &mut self.bounds) {
            for sample in [send, hold, &mut self.wanted.end] {
                *sample = sample.saturating_add_signed(samples);
            }
        }
        if let Some((send, hold)) = &mut self.bounds {
            let next = self.received.saturating_add_signed(samples);
            // The encoder's frames count the samples it gets, so behind a gap
            // they start at other times, and one begun before it goes on.
            let framed = matches!(end, Some(AudioEnd::FramesBy(_))) && self.held.is_empty();
            let frame = u64::from(aac::FRAME_SAMPLES);
            let rest = at.next_multiple_of(frame) - at;
            if framed && next <= *hold {
                let whole = (at + (*hold - next)) / frame * frame;
                *send = next + rest.max(whole.saturating_sub(at));
            } else if framed && rest > 0 {
                *send = next.saturating_add(rest);
                self.wanted.end = self.wanted.start.saturating_add(*send);
            } else if next > *hold {
                let last = hold.saturating_add(1).saturating_sub(self.received);
                samples = samples.min(i64::try_from(last).unwrap_or(i64::MAX));
            }
            if next > *hold {
                self.past = true;
                self.held.clear();
            }
        }
        self.received = self.received.saturating_add_signed(samples);
        match self.jumps.last_mut() {
            _ if at == 0 => self.leading = self.leading.saturating_add_signed(samples),
            Some((last, sum)) if *last == at => *sum = sum.saturating_add(samples),
            _ => self.jumps.push((at, samples)),
        }
        Ok(())
    }

    fn wanted(&self) -> Range<u64> {
        self.wanted.clone()
    }
}

fn range_overflow() -> Error {
    Error::Unsupported("an audio range that overflows".into())
}

/// `seconds` in samples at `rate`, not below 0.
fn samples_in(seconds: Rational, rate: u32) -> Result<Rational, Error> {
    seconds
        .num
        .checked_mul(i128::from(rate))
        .and_then(|num| Rational::new(num.max(0), seconds.den))
        .ok_or_else(range_overflow)
}

/// The nearest whole count of `samples`, halves rounded up.
fn rounded(samples: Rational) -> Result<u64, Error> {
    u64::try_from(samples.round()).map_err(|_| range_overflow())
}

/// `end` in samples at `rate`: the samples to send, and the samples to
/// hold back and send only when the stream ends by them.
fn end_samples(end: AudioEnd, rate: u32, encode: &Encode<'_>) -> Result<(u64, u64), Error> {
    let count = |n: i128| u64::try_from(n).map_err(|_| range_overflow());
    let (AudioEnd::At(seconds) | AudioEnd::After(seconds) | AudioEnd::FramesBy(seconds)) = end;
    let samples = samples_in(seconds, rate)?;
    match end {
        AudioEnd::At(_) | AudioEnd::After(_) => {
            let at = rounded(samples)?;
            Ok((at, at))
        }
        AudioEnd::FramesBy(_) => {
            let Encode::Aac(..) = encode else {
                return Err(Error::Unsupported(
                    "an audio end at whole encoder frames other than AAC".into(),
                ));
            };
            let whole = samples.num / i128::from(samples.den);
            let frame = i128::from(aac::FRAME_SAMPLES);
            Ok((count(whole / frame * frame)?, count(whole)?))
        }
    }
}

/// The encoder's output on its reader thread.
enum Output {
    Opus(Packets),
    External(Stdout),
}

impl Sink for Output {
    fn write(&mut self, bytes: &[u8]) -> Result<bool, coreav_decode::Error> {
        match self {
            Self::Opus(packets) => packets.write(bytes),
            Self::External(stdout) => stdout.write(bytes),
        }
    }
}

#[derive(Clone, Copy)]
enum External {
    Aac,
    Mp3,
}

struct Stdout {
    codec: External,
    sent: Arc<AtomicU64>,
    file: BufWriter<File>,
    bytes: u64,
    max_bytes: u64,
}

/// More than any AAC or Layer III frame, so that this much output has
/// completed one. The frames themselves are read once the encoder has ended.
const WHOLE_FRAME: u64 = 8 << 10;

impl Sink for Stdout {
    fn write(&mut self, bytes: &[u8]) -> Result<bool, coreav_decode::Error> {
        let before = self.bytes / WHOLE_FRAME;
        self.bytes = self
            .bytes
            .saturating_add(u64::try_from(bytes.len()).unwrap_or(u64::MAX));
        if self.bytes > self.max_bytes {
            return Err(coreav_decode::Error::new(
                ErrorKind::Limit,
                "the encoded audio is larger than the spool file limit",
            ));
        }
        // At most what the samples sent so far make: an encoder that
        // writes more is refused before it fills the disk.
        let most = match self.codec {
            External::Aac => aac::most_bytes(self.sent.load(Ordering::SeqCst)),
            External::Mp3 => mp3::most_bytes(self.sent.load(Ordering::SeqCst)),
        };
        if self.bytes > most {
            return Err(coreav_decode::Error::new(
                ErrorKind::Backend,
                "the audio encoder wrote more than its samples make",
            ));
        }
        self.file.write_all(bytes).map_err(|e| {
            coreav_decode::Error::new(ErrorKind::Io, format!("spool file: {}", e.kind()))
        })?;
        Ok(self.bytes / WHOLE_FRAME > before)
    }
}

/// The Opus encoder's output on its reader thread: checked by the packet
/// reader, each packet into the spool file.
struct Packets {
    reader: PacketReader,
    settings: Settings,
    sent: Arc<AtomicU64>,
    file: BufWriter<File>,
    bytes: u64,
    max_bytes: u64,
    sizes: Vec<u32>,
}

/// An error of the packet reader or of the spool file.
struct Refused(coreav_decode::Error);

impl From<ReadError> for Refused {
    fn from(e: ReadError) -> Self {
        Self(coreav_decode::Error::new(ErrorKind::Backend, e.to_string()))
    }
}

impl Sink for Packets {
    fn write(&mut self, bytes: &[u8]) -> Result<bool, coreav_decode::Error> {
        let before = self.sizes.len();
        let Self {
            reader,
            settings,
            sent,
            file,
            bytes: written,
            max_bytes,
            sizes,
        } = self;
        // At most the packets of the samples sent so far: an encoder that
        // writes more is refused before it fills the disk.
        let scale = u64::from(SAMPLE_RATE / settings.sample_rate.max(1));
        let samples = sent.load(Ordering::SeqCst).saturating_mul(scale);
        let most = packets_for(MAX_PRE_SKIP, samples, settings.frame_samples);
        reader
            .push::<Refused>(bytes, &mut |packet| {
                let refuse =
                    |kind, message: &str| Refused(coreav_decode::Error::new(kind, message));
                if u64::try_from(sizes.len()).unwrap_or(u64::MAX) >= most {
                    return Err(refuse(
                        ErrorKind::Backend,
                        "the Opus encoder wrote more packets than its samples make",
                    ));
                }
                let size = u32::try_from(packet.len()).unwrap_or(u32::MAX);
                *written = written.saturating_add(u64::from(size));
                if *written > *max_bytes {
                    return Err(refuse(
                        ErrorKind::Limit,
                        "the encoded audio is larger than the spool file limit",
                    ));
                }
                file.write_all(packet)
                    .map_err(|e| refuse(ErrorKind::Io, &format!("spool file: {}", e.kind())))?;
                sizes.push(size);
                Ok(())
            })
            .map_err(|Refused(e)| e)?;
        Ok(self.sizes.len() > before)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[cfg(unix)]
    use std::time::Duration;

    #[test]
    fn an_id3_text_counts_up_to_its_first_nul() {
        for (value, counts) in [("a\u{fffd}", true), ("a\0\u{fffd}", false), ("a", false)] {
            let mut replaced = ReplacedTexts::default();
            for literal in [true, false] {
                let tags = SourceTags {
                    stream: &[],
                    file: &[],
                    replaced: &replaced,
                };
                let counted = tags.is_replaced("title", value);
                assert_eq!(counted, counts && !literal, "{value:?}");
                replaced.insert(value);
            }
        }
    }

    /// Counts the reads from offset `from` on; the first of them lasts until
    /// `until`.
    struct Slow<'a> {
        source: coreav_isobmff::SliceSource<'a>,
        from: u64,
        until: Instant,
        reads: &'a std::cell::Cell<usize>,
    }

    impl Source for Slow<'_> {
        fn len(&mut self) -> Result<u64, coreav_isobmff::Error> {
            self.source.len()
        }
        fn read_exact_at(
            &mut self,
            offset: u64,
            bytes: &mut [u8],
        ) -> Result<(), coreav_isobmff::Error> {
            if offset >= self.from {
                self.reads.set(self.reads.get() + 1);
                std::thread::sleep(self.until.saturating_duration_since(Instant::now()));
            }
            self.source.read_exact_at(offset, bytes)
        }
    }

    /// An MP4 file of 500 silent mono MP3 frames at 48 kHz, and where its
    /// samples start.
    #[cfg(unix)]
    fn mp3_movie(gap: u32) -> (Vec<u8>, u64) {
        use coreav_isobmff_write::mux::{
            FileType, MovieHeader, Muxer, Sample, TrackHeader, TrackMedia,
        };
        let limits = coreav_isobmff::Limits::default();
        let header = MovieHeader {
            timescale: 48_000,
            creation_time: 0,
            boxes: Vec::new(),
        };
        let brand = FileType {
            major: FourCc(*b"isom"),
            minor: 0,
            compatible: Vec::new(),
        };
        let mut muxer = Muxer::new(brand, header, &limits).unwrap();
        let track = muxer
            .add_track(TrackHeader {
                media: TrackMedia::Audio { volume: 0x100 },
                timescale: 48_000,
                language: *b"und",
                creation_time: 0,
                media_creation_time: 0,
                flags: 3,
                layer: 0,
                alternate_group: 1,
                edits: Vec::new(),
                duration: None,
                media_duration: None,
                sample_entry: mp3_sample_entry(48_000, 1, [0; 3]).unwrap(),
                sample_table_boxes: Vec::new(),
                boxes: Vec::new(),
            })
            .unwrap();
        let mut frame = vec![0xff, 0xfb, 0x54, 0xc4];
        frame.resize(192, 0);
        let sample = Sample {
            size: 192,
            duration: 1152,
            sync: true,
            composition_offset: 0,
        };
        for index in 0..500 {
            let mut sample = sample;
            if index == 99 {
                sample.duration += gap;
            }
            muxer.push_sample(track, sample).unwrap();
        }
        let mut file = Vec::new();
        muxer.write_head(&mut file).unwrap();
        let samples = file.len() as u64;
        file.extend(frame.repeat(500));
        (file, samples)
    }

    /// The samples before the part encoded are decoded, and the time limit
    /// ends that too.
    #[cfg(unix)]
    #[test]
    fn the_deadline_ends_the_decode_before_a_late_start() {
        let (dir, script) =
            ffmpeg_stand_in("late", "cat >/dev/null; printf '\\032\\105\\337\\243'");
        let (file, samples) = mp3_movie(0);
        let reads = std::cell::Cell::new(0);
        let deadline = Instant::now() + Duration::from_secs(2);
        let source = Slow {
            source: coreav_isobmff::SliceSource::new(&file),
            from: samples + 192,
            until: deadline,
            reads: &reads,
        };
        let settings = AacAudio {
            stream: None,
            bitrate: None,
            #[cfg(feature = "input-capture")]
            input_capture: None,
        };
        let range = AudioRange {
            start: Rational::from_int(11),
            end: None,
            origin_ns: 0,
        };
        let result = encode(
            source,
            &Encode::Aac(&settings, script),
            AudioPlacement::Range(range),
            Timing::default(),
            &coreav_audio::Limits::default(),
            None,
            deadline,
            &dir.join("out.mp4"),
            1 << 20,
        );
        std::fs::remove_dir_all(&dir).unwrap();
        assert!(
            matches!(&result, Err(Error::Decode(e)) if e.kind == ErrorKind::Timeout),
            "{:?}",
            result.err()
        );
        assert_eq!(reads.get(), 1, "reads from the deadline on");
    }

    /// Where the silence in a gap makes the audio pass a limit, it is encoded
    /// without the silence.
    #[cfg(unix)]
    #[test]
    fn a_limit_passed_with_silence_is_kept_without_it() {
        let (dir, script) =
            ffmpeg_stand_in("silence", "cat >/dev/null; printf '\\032\\105\\337\\243'");
        let (file, _) = mp3_movie(100_000);
        let settings = AacAudio {
            stream: None,
            bitrate: None,
            #[cfg(feature = "input-capture")]
            input_capture: None,
        };
        // The packets hold 576,000 samples.
        for (max_output_samples, passed) in [(600_000, false), (500_000, true)] {
            let result = encode(
                coreav_isobmff::SliceSource::new(&file),
                &Encode::Aac(&settings, script.clone()),
                AudioPlacement::Source { origin_ns: 0 },
                Timing {
                    gaps: Gaps::Fill,
                    ..Timing::default()
                },
                &coreav_audio::Limits {
                    max_output_samples,
                    ..coreav_audio::Limits::default()
                },
                None,
                Instant::now() + Duration::from_secs(60),
                &dir.join("out.mp4"),
                1 << 20,
            );
            // The stand-in's output holds no packets.
            let error = result.err().unwrap();
            let limit = coreav_audio::Error::LimitExceeded(LimitKind::OutputSamples);
            let limited = matches!(&error, Error::Audio(e) if e.to_string() == limit.to_string());
            assert_eq!(limited, passed, "{error:?}");
        }
        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// Four or five packets of 960 samples after 312 of pre-skip. A packet
    /// moves when the first sample it plays comes at or after the jump.
    #[test]
    fn packets_last_to_the_time_of_the_next_one() {
        let times = |count, samples, jumps: &[(u64, i64)]| {
            let times = super::times(count, 960, 312, samples, jumps, 1);
            (times.durations, times.presented)
        };
        assert_eq!(times(4, 3000, &[]), (vec![960; 4], 3000));
        let gap = (vec![960, 960, 1440, 960], 3480);
        assert_eq!(times(4, 3000, &[(1700, 480)]), gap);
        // The packets after an overlap start a sample apart until the time
        // has caught up.
        let overlap = (vec![960, 1, 1, 878, 960], 2000);
        assert_eq!(times(5, 4000, &[(1000, -2000)]), overlap);
        // A gap too long for a sample's duration is closed.
        let closed = (vec![960; 4], 3000);
        assert_eq!(times(4, 3000, &[(1700, 1 << 33)]), closed);
    }

    #[test]
    fn readback_checks_the_deadline_inside_parser_reads() {
        let mut frame = vec![0xff, 0xfb, 0x54, 0xc4];
        frame.resize(192, 0);
        let bytes = crate::mp3::tests::fixture(&[frame.clone(), frame]);
        let reads = std::cell::Cell::new(0);
        let deadline = Instant::now() + std::time::Duration::from_millis(20);
        let source = TimedSource {
            source: Slow {
                source: coreav_isobmff::SliceSource::new(&bytes),
                from: 0,
                until: deadline + std::time::Duration::from_millis(80),
                reads: &reads,
            },
            limit: deadline.into(),
        };
        let expected = mp3::Expected {
            sample_rate: 48000,
            channels: 1,
            samples: 1152,
            guard: 0,
            variable: false,
        };
        let result = checked_readback(
            mp3::read_output(source, &expected, &coreav_mkv::Limits::default()),
            deadline,
        );
        assert!(matches!(result, Err(Error::Decode(ref e)) if e.kind == ErrorKind::Timeout));
        assert!(
            reads.get() <= 1,
            "readback continued after the deadline: {} reads",
            reads.get()
        );
    }

    /// Writes `body` at `path` as an executable `/bin/sh` script. A child
    /// process writes it, so this process never holds it open for writing:
    /// a child another test forks would inherit that descriptor until its
    /// exec, and running the script meanwhile fails with ETXTBSY.
    #[cfg(unix)]
    fn write_script(path: &Path, body: &str) {
        let mut sh = std::process::Command::new("/bin/sh")
            .args(["-c", "cat > \"$1\" && chmod 755 \"$1\"", "sh"])
            .arg(path)
            .env("PATH", "/usr/bin:/bin")
            .stdin(std::process::Stdio::piped())
            .spawn()
            .unwrap();
        sh.stdin
            .take()
            .unwrap()
            .write_all(format!("#!/bin/sh\nPATH=/usr/bin:/bin\n{body}\n").as_bytes())
            .unwrap();
        assert!(sh.wait().unwrap().success());
    }

    /// Runs the Opus encoder process's reading side on `body`, a `/bin/sh`
    /// script that stands in for the encoder, sending it `samples` stereo
    /// samples of silence. Returns the packet sizes, or the error, and how
    /// long it took.
    #[cfg(unix)]
    fn stand_in(
        name: &str,
        body: &str,
        samples: usize,
    ) -> (Result<Vec<u32>, coreav_decode::Error>, Duration) {
        let dir = std::env::temp_dir().join(format!("coreav-opus-{}-{name}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let script = dir.join("encoder.sh");
        write_script(&script, body);
        let spool = Spool::create(&dir.join("out.mp4"), "opus").unwrap();
        let start = Instant::now();
        let deadline = start + Duration::from_secs(5);
        let sent = Arc::new(AtomicU64::new(0));
        let packets = Packets {
            reader: PacketReader::new(&Settings::new(2, SAMPLE_RATE)),
            settings: Settings::new(2, SAMPLE_RATE),
            sent: Arc::clone(&sent),
            file: BufWriter::new(spool.handle().unwrap()),
            bytes: 0,
            max_bytes: 1 << 20,
            sizes: Vec::new(),
        };
        let command = command(
            &script,
            &Settings::new(2, SAMPLE_RATE).args(),
            HugePages::Kept,
            None,
            &EncoderLimits::new(1 << 30),
            deadline,
        );
        let result = Process::spawn(
            "the Opus encoder",
            "sample blocks",
            command,
            &script,
            deadline,
            packets,
        )
        .and_then(|mut process| {
            sent.fetch_add(u64::try_from(samples).unwrap(), Ordering::SeqCst);
            process.enqueue(vec![0; samples * 8])?;
            process.finish()
        })
        .and_then(|Packets { reader, sizes, .. }| {
            reader
                .finish()
                .map(|_| sizes)
                .map_err(|e| coreav_decode::Error::new(ErrorKind::Backend, e.to_string()))
        });
        drop(spool);
        std::fs::remove_dir_all(&dir).unwrap();
        (result, start.elapsed())
    }

    /// The header: `Opus`, then a pre-skip of 312 (`printf` octal).
    #[cfg(unix)]
    const HEADER: &str = r"printf 'Opus\070\001'";

    /// One record: a 3-byte packet of one 20 ms SILK frame (configuration
    /// 1, code 0).
    #[cfg(unix)]
    const RECORD: &str = r"printf '\003\000\010\000\000'";

    #[cfg(unix)]
    #[test]
    fn an_encoder_that_writes_packets_for_its_samples_is_read() {
        let body = format!("cat > /dev/null; {HEADER}; {RECORD}; {RECORD}");
        let (result, _) = stand_in("valid", &body, 960);
        assert_eq!(result.unwrap(), vec![3, 3]);
    }

    #[cfg(unix)]
    #[test]
    fn an_encoder_that_floods_packets_is_stopped_at_once() {
        let body = format!("{HEADER}; while :; do {RECORD}; done");
        let (result, took) = stand_in("flood", &body, 960);
        let e = result.unwrap_err();
        assert!(
            e.message.contains("more packets than its samples make"),
            "{e:?}"
        );
        assert!(took < Duration::from_secs(4), "{took:?}");
    }

    #[cfg(unix)]
    #[test]
    fn invalid_output_is_refused() {
        for (name, body, says) in [
            (
                "header",
                "cat > /dev/null; printf 'OggS\\000\\000'".to_owned(),
                "header",
            ),
            (
                "empty",
                format!("cat > /dev/null; {HEADER}; printf '\\000\\000'"),
                "of 0 bytes",
            ),
            (
                "short",
                format!("cat > /dev/null; {HEADER}; printf '\\003\\000\\000\\000\\000'"),
                "not 960",
            ),
            (
                "cut",
                format!("cat > /dev/null; {HEADER}; printf '\\003\\000\\010'"),
                "ends inside",
            ),
            ("silent", "cat > /dev/null".to_owned(), "ends inside"),
        ] {
            let (result, _) = stand_in(name, &body, 960);
            let e = result.unwrap_err();
            assert!(e.message.contains(says), "{name}: {e:?}");
        }
    }

    /// One second of silence through a stand-in that writes as many packets
    /// as asked and exits 0.
    #[cfg(unix)]
    #[test]
    fn another_packet_count_than_the_samples_make_is_refused() {
        let dir = std::env::temp_dir().join(format!("coreav-opus-{}-count", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let script = dir.join("encoder.sh");
        // The configuration that codes each duration in one frame or, for
        // 120 ms, two; the packets of 312 + 48,000 samples; and the packets
        // that cover the pre-roll.
        for (sample_rate, frame_samples, packet, whole, roll) in [
            (48_000, 960, r"\002\000\010\000", 51, 4),
            (8_000, 2_880, r"\002\000\030\000", 17, 2),
            (16_000, 120, r"\002\000\340\000", 403, 32),
            (48_000, 5_760, r"\003\000\031\000\000", 9, 1),
        ] {
            let opus = OpusAudio {
                stream: None,
                bitrate: None,
                options: OpusOptions {
                    frame_samples,
                    ..OpusOptions::default()
                },
                program: script.clone(),
            };
            let output = OutputFormat {
                sample_rate,
                channels: 1,
                channel_mask: 0x4,
                format: SampleFormat::F32,
            };
            let summary = coreav_audio::Summary {
                stream_index: 0,
                stream: coreav_audio::StreamFormat {
                    codec: coreav_audio::Codec::Flac,
                    sample_rate,
                    channels: 1,
                    bits_per_sample: Some(16),
                },
                output,
                packets: 1,
                samples: u64::from(sample_rate),
                uneven_times: false,
                timeline: coreav_audio::Timeline::default(),
                warnings: Vec::new(),
            };
            let run = |packets: u32| {
                let body = format!(
                    "cat > /dev/null; {HEADER}; i=0; \
                     while [ $i -lt {packets} ]; do printf '{packet}'; i=$((i+1)); done"
                );
                write_script(&script, &body);
                encode_pcm(
                    &vec![0; sample_rate as usize * 4],
                    &summary,
                    &Encode::Opus(&opus),
                    None,
                    Instant::now() + Duration::from_secs(20),
                    &dir.join("out.mp4"),
                    1 << 20,
                )
            };
            let encoded = run(whole).unwrap();
            assert!(
                matches!(encoded.description, Description::Mp4 { roll: r, .. } if r == roll),
                "{frame_samples}"
            );
            drop(encoded);
            for packets in [0, whole - 1, whole + 1] {
                let error = run(packets).err().unwrap().to_string();
                let wrote = format!("wrote {packets} packets for");
                assert!(
                    error.contains(&wrote) || error.contains("more packets than"),
                    "{frame_samples} {packets}: {error}"
                );
            }
            // More than any pre-skip explains: refused as it is written.
            let error = run(whole + 40).err().unwrap().to_string();
            assert!(
                error.contains("more packets than"),
                "{frame_samples}: {error}"
            );
        }
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn the_sample_entry_is_opus_with_its_dops() {
        let entry = sample_entry(2, 312, 44_100).unwrap();
        assert_eq!(&entry[4..8], b"Opus");
        // The audio sample entry's channel count and rate.
        assert_eq!(&entry[24..26], &[0, 2]);
        assert_eq!(&entry[32..36], &(48_000u32 << 16).to_be_bytes());
        let dops = &entry[36..];
        assert_eq!(&dops[4..8], b"dOps");
        assert_eq!(&dops[8..], &[0, 2, 0x01, 0x38, 0, 0, 0xac, 0x44, 0, 0, 0]);
        assert_eq!(
            usize::try_from(u32::from_be_bytes(dops[..4].try_into().unwrap())).unwrap(),
            dops.len()
        );
    }

    /// A directory of its own for `name`, with `body` in it as a `/bin/sh`
    /// script that stands in for the `ffmpeg` program.
    #[cfg(unix)]
    pub(super) fn ffmpeg_stand_in(name: &str, body: &str) -> (PathBuf, PathBuf) {
        let dir = std::env::temp_dir().join(format!("coreav-aac-{}-{name}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let script = dir.join("ffmpeg");
        write_script(&script, body);
        (dir, script)
    }

    #[cfg(unix)]
    #[test]
    fn an_ffmpeg_without_the_aac_encoder_is_refused() {
        let deadline = Instant::now() + Duration::from_secs(5);
        for (name, body, says) in [
            (
                "with",
                "cat >/dev/null; printf '\\032\\105\\337\\243'",
                None,
            ),
            (
                "without",
                "printf \"Unknown encoder 'aac'\\n\" >&2; exit 1",
                Some("has no aac encoder"),
            ),
            ("silent", "true", Some("has no aac encoder")),
            ("failing", "echo 'Encoder aac ['; exit 1", Some("exit")),
        ] {
            let (dir, script) = ffmpeg_stand_in(name, body);
            let result = probe_encoder(&script, None, deadline, "aac");
            std::fs::remove_dir_all(&dir).unwrap();
            match (result, says) {
                (Ok(()), None) => {}
                (Err(e), Some(says)) => assert!(e.to_string().contains(says), "{name}: {e}"),
                (result, _) => panic!("{name}: {result:?}"),
            }
        }
    }

    #[cfg(unix)]
    #[test]
    fn aac_availability_errors_keep_their_classification_and_output_bound() {
        for (name, body, unsupported) in [
            ("aac-silent", "true", true),
            (
                "aac-unavailable-status-eight",
                "printf \"Unknown encoder 'aac'\\n\" >&2; exit 8",
                true,
            ),
            (
                "aac-unknown-before-flood",
                "printf \"Unknown encoder 'aac'\\n\" >&2; exec yes",
                false,
            ),
            (
                "aac-unknown-before-signal",
                "printf \"Unknown encoder 'aac'\\n\" >&2; kill -TERM $$",
                false,
            ),
            ("aac-invalid", "printf bad", false),
            ("aac-flood", "exec yes", false),
            ("aac-failure", "echo 'other failure' >&2; exit 1", false),
        ] {
            let (dir, script) = ffmpeg_stand_in(name, body);
            let result = probe_encoder(
                &script,
                None,
                Instant::now() + Duration::from_secs(5),
                "aac",
            );
            assert!(result.is_err(), "{name}");
            assert_eq!(
                matches!(result, Err(Error::Unsupported(_))),
                unsupported,
                "{name}"
            );
            if name.contains("flood") {
                assert!(
                    matches!(result, Err(Error::Encode(ref error)) if error.kind == ErrorKind::Limit),
                    "{name}: {result:?}"
                );
            }
            std::fs::remove_dir_all(dir).unwrap();
        }
    }

    #[cfg(unix)]
    #[test]
    fn mp3_availability_errors_keep_their_classification_and_output_bound() {
        for (name, body, unsupported) in [
            ("mp3-silent", "true", true),
            (
                "mp3-unavailable",
                "printf \"Unknown encoder 'libmp3lame'\\n\" >&2; exit 1",
                true,
            ),
            (
                "mp3-unavailable-status-eight",
                "printf \"Unknown encoder 'libmp3lame'\\n\" >&2; exit 8",
                true,
            ),
            (
                "mp3-unknown-before-flood",
                "printf \"Unknown encoder 'libmp3lame'\\n\" >&2; exec yes",
                false,
            ),
            (
                "mp3-unknown-before-signal",
                "printf \"Unknown encoder 'libmp3lame'\\n\" >&2; kill -TERM $$",
                false,
            ),
            ("mp3-invalid", "printf bad", false),
            ("mp3-flood", "exec yes", false),
            ("mp3-failure", "echo 'other failure' >&2; exit 1", false),
        ] {
            let (dir, script) = ffmpeg_stand_in(name, body);
            let result = probe_encoder(
                &script,
                None,
                Instant::now() + Duration::from_secs(5),
                "libmp3lame",
            );
            assert!(result.is_err(), "{name}");
            assert_eq!(
                matches!(result, Err(Error::Unsupported(_))),
                unsupported,
                "{name}"
            );
            std::fs::remove_dir_all(dir).unwrap();
        }
    }

    #[cfg(unix)]
    #[test]
    fn an_aac_encoder_that_floods_its_output_is_stopped_at_once() {
        let (dir, script) = ffmpeg_stand_in("flood", "exec yes");
        let spool = Spool::create(&dir.join("out.mp4"), "mkv").unwrap();
        let start = Instant::now();
        let deadline = start + Duration::from_secs(5);
        let output = Output::External(Stdout {
            codec: External::Aac,
            sent: Arc::new(AtomicU64::new(1024)),
            file: BufWriter::new(spool.handle().unwrap()),
            bytes: 0,
            max_bytes: 1 << 30,
        });
        let command = command(
            &script,
            &aac::encode_args(48_000, 2, None),
            HugePages::Kept,
            None,
            &EncoderLimits::new(1 << 30),
            deadline,
        );
        let result = Process::spawn(
            "the AAC encoder",
            "sample blocks",
            command,
            &script,
            deadline,
            output,
        )
        .and_then(|mut process| {
            process.enqueue(vec![0; 8192])?;
            process.finish()
        })
        .map(|_| ());
        drop(spool);
        std::fs::remove_dir_all(&dir).unwrap();
        let e = result.unwrap_err();
        assert!(e.message.contains("more than its samples make"), "{e:?}");
        assert!(start.elapsed() < Duration::from_secs(4));
    }

    #[test]
    fn the_mp3_sample_entry_names_its_mpeg_audio_part_without_a_configuration() {
        for (rate, object_type) in [
            (48_000u32, 0x6B),
            (44_100, 0x6B),
            (32_000, 0x6B),
            (24_000, 0x69),
            (22_050, 0x69),
            (16_000, 0x69),
        ] {
            let entry = mp3_sample_entry(rate, 1, [0x12_0345, 0x2_0001, 0x1_f400]).unwrap();
            assert_eq!(&entry[4..8], b"mp4a");
            assert_eq!(&entry[24..26], &[0, 1]);
            assert_eq!(&entry[32..36], &(rate << 16).to_be_bytes());
            let mut esds = vec![0, 0, 0, 39];
            esds.extend(b"esds");
            esds.extend([0, 0, 0, 0, 3, 0x80, 0x80, 0x80, 27, 0, 0, 0]);
            esds.extend([4, 0x80, 0x80, 0x80, 13, object_type, 0x15]);
            esds.extend([0x12, 3, 0x45, 0, 2, 0, 1, 0, 1, 0xf4, 0]);
            esds.extend([6, 0x80, 0x80, 0x80, 1, 2]);
            esds[3] = u8::try_from(esds.len()).unwrap();
            assert_eq!(&entry[36..], esds);
        }
        for rate in [8_000, 11_025, 12_000, 88_200] {
            assert!(matches!(
                mp3_sample_entry(rate, 2, [0; 3]),
                Err(Error::Unsupported(_))
            ));
        }
    }

    #[test]
    fn samples_for_the_aac_encoder_stay_within_its_limit() {
        let floats = |values: &[f32]| -> Vec<u8> {
            values
                .iter()
                .flat_map(|value| value.to_le_bytes())
                .collect()
        };
        let kept = [0.0, -0.0, 1.0, -1.5, 4096.0, -4096.0, f32::NAN];
        assert_eq!(bounded(floats(&kept)), floats(&kept));
        let loud = [4096.5, -1e9, f32::INFINITY, f32::NEG_INFINITY];
        assert_eq!(
            bounded(floats(&loud)),
            floats(&[4096.0, -4096.0, 4096.0, -4096.0])
        );
    }

    #[cfg(unix)]
    #[test]
    fn only_the_aac_encoder_gets_limited_samples() {
        use coreav_audio::Sink as _;
        let (dir, script) = ffmpeg_stand_in("limit", r#"cat > "$(dirname "$0")/stdin.f32""#);
        let aac = AacAudio {
            stream: None,
            bitrate: None,
            #[cfg(feature = "input-capture")]
            input_capture: None,
        };
        let mp3 = Mp3Audio {
            stream: None,
            mode: mp3::Mode::Constant(None),
        };
        let opus = OpusAudio {
            stream: None,
            bitrate: None,
            options: OpusOptions::default(),
            program: script.clone(),
        };
        let output = OutputFormat {
            sample_rate: 48_000,
            channels: 1,
            channel_mask: 4,
            format: SampleFormat::F32,
        };
        let samples = 65_536.0f32.to_le_bytes().repeat(1100);
        // With a frame limit, the samples after the first frame are held to
        // the end.
        let frames = AudioRange {
            start: Rational::from_int(0),
            end: Some(AudioEnd::FramesBy(Rational::new(1, 40).unwrap())),
            origin_ns: 0,
        };
        // An MP3 encode ends with zeros up to a whole frame of 1152 samples.
        for (encode, range, sent, zeros) in [
            (Encode::Aac(&aac, script.clone()), None, 4096.0f32, 0),
            (Encode::Aac(&aac, script.clone()), Some(frames), 4096.0, 0),
            (Encode::Mp3(&mp3, script.clone()), None, 65_536.0, 52),
            (Encode::Opus(&opus), None, 65_536.0, 0),
        ] {
            let _ = encode_with(
                |_, feed| {
                    feed.start(&output).map_err(Error::Audio)?;
                    feed.write(&samples).map_err(Error::Audio)?;
                    Ok((
                        coreav_audio::Summary {
                            stream_index: 0,
                            stream: coreav_audio::StreamFormat {
                                codec: coreav_audio::Codec::Flac,
                                sample_rate: 48_000,
                                channels: 1,
                                bits_per_sample: None,
                            },
                            output,
                            packets: 1,
                            samples: 1100,
                            uneven_times: false,
                            timeline: coreav_audio::Timeline::default(),
                            warnings: Vec::new(),
                        },
                        0,
                    ))
                },
                &encode,
                range,
                &coreav_audio::Limits::default(),
                None,
                Instant::now() + Duration::from_secs(5),
                &dir.join("out.mp4"),
                1 << 20,
            );
            let captured = std::fs::read(dir.join("stdin.f32")).unwrap();
            std::fs::remove_file(dir.join("stdin.f32")).unwrap();
            let codec = encode.codec();
            let expected = [vec![sent; 1100], vec![0.0; zeros]].concat();
            let expected: Vec<u8> = expected.iter().flat_map(|v| v.to_le_bytes()).collect();
            assert!(captured == expected, "{codec}: {} bytes", captured.len());
        }
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn the_aac_sample_entry_is_mp4a_with_its_esds() {
        let entry = aac_sample_entry(&[0x12, 0x10], 44_100, 2).unwrap();
        assert_eq!(&entry[4..8], b"mp4a");
        assert_eq!(&entry[24..26], &[0, 2]);
        assert_eq!(&entry[32..36], &(44_100u32 << 16).to_be_bytes());
        let esds = &entry[36..];
        assert_eq!(&esds[4..8], b"esds");
        assert!(
            esds.windows(7)
                .any(|w| w == [0x05, 0x80, 0x80, 0x80, 0x02, 0x12, 0x10])
        );
        assert_eq!(
            usize::try_from(u32::from_be_bytes(esds[..4].try_into().unwrap())).unwrap(),
            esds.len()
        );
    }
}
