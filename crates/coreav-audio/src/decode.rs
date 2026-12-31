//! Decoding one audio track of an MP4/MOV or Matroska/WebM file to
//! interleaved PCM (`docs/design/audio-decode.md`, "Pipeline").
//!
//! [`decode`] detects the container, picks the track, reads its packets
//! through the existing demuxers, decodes them, applies the container's
//! trimming (an MP4 edit list's first media time, Matroska's `CodecDelay`
//! and `DiscardPadding`) and hands interleaved little-endian samples in the
//! asked [`SampleFormat`] to a [`Sink`], such as [`crate::WavSink`].

use crate::conversion::Converter;
use crate::stream::{Declared, Duration, Piece, Stream, Time, Trim};
use crate::{Error, LimitKind, Limits, Warning};
use core::ops::Range;
use coreav_isobmff::{self as mp4, Source};
use coreav_mkv as mkv;
use std::collections::VecDeque;
use std::thread::Scope;

/// A codec this crate decodes.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Codec {
    /// FLAC (RFC 9639).
    Flac,
    /// MPEG audio Layer III (ISO/IEC 11172-3, 13818-3).
    Mp3,
    /// Opus (RFC 6716, RFC 7845), decoded to 48 kHz.
    Opus,
    /// AAC LC (ISO/IEC 14496-3, 13818-7), with the opt-in feature `aac`.
    #[cfg(feature = "aac")]
    Aac,
}

impl Codec {
    /// Whether the codec preserves its encoded sample values without loss.
    pub fn is_lossless(self) -> bool {
        match self {
            Self::Flac => true,
            Self::Mp3 | Self::Opus => false,
            #[cfg(feature = "aac")]
            Self::Aac => false,
        }
    }

    /// The codec decoded by this build for its probe name.
    pub fn from_name(name: &str) -> Option<Self> {
        match name {
            "flac" => Some(Self::Flac),
            "mp3" => Some(Self::Mp3),
            "opus" => Some(Self::Opus),
            #[cfg(feature = "aac")]
            "aac" => Some(Self::Aac),
            _ => None,
        }
    }

    /// The codec's name, as `coreav probe` and `ffprobe` print it.
    pub fn name(self) -> &'static str {
        match self {
            Self::Flac => "flac",
            Self::Mp3 => "mp3",
            Self::Opus => "opus",
            #[cfg(feature = "aac")]
            Self::Aac => "aac",
        }
    }
}

/// The sample format of the output, interleaved and little-endian.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum SampleFormat {
    /// Signed 16-bit integers, the default of `ffmpeg`'s WAV output.
    S16,
    /// Signed 24-bit integers in three bytes.
    S24,
    /// Signed 32-bit integers.
    S32,
    /// 32-bit IEEE floating point, full scale ±1.0.
    F32,
}

impl SampleFormat {
    /// Bits per sample.
    pub fn bits(self) -> u16 {
        match self {
            Self::S16 => 16,
            Self::S24 => 24,
            Self::S32 | Self::F32 => 32,
        }
    }

    /// Bytes per sample.
    pub fn bytes(self) -> usize {
        usize::from(self.bits() / 8)
    }

    /// The name `--format` takes.
    pub fn name(self) -> &'static str {
        match self {
            Self::S16 => "s16",
            Self::S24 => "s24",
            Self::S32 => "s32",
            Self::F32 => "f32",
        }
    }

    /// The format a name means.
    pub fn from_name(name: &str) -> Option<Self> {
        Some(match name {
            "s16" => Self::S16,
            "s24" => Self::S24,
            "s32" => Self::S32,
            "f32" => Self::F32,
            _ => return None,
        })
    }
}

/// What to decode, and into what.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Options {
    /// The stream to decode, by its position among all tracks of the file
    /// (`ffprobe`'s `index`); `None` for the first audio stream with a codec
    /// this crate decodes.
    pub stream: Option<usize>,
    /// The output sample format.
    pub format: SampleFormat,
    /// Threads that decode packets in parallel (FLAC, and MP3 with each
    /// job primed by the frames before it): 1 decodes on the caller's
    /// thread, 0 uses one per CPU, at most 16. Default 1. Opus always
    /// decodes on the caller's thread: its frames carry the decoder's state
    /// forward, and no priming reproduces it exactly.
    pub threads: usize,
    /// The output's sample rate in Hz, 1,000 to 768,000; `None` keeps the
    /// stream's. Another rate is resampled
    /// (`docs/design/audio-decode.md`, "Resampling and downmixing").
    pub sample_rate: Option<u32>,
    /// The output's channels; `None` keeps the stream's. Other than the
    /// stream's, 1 or 2: downmixed (or mono spread to stereo) by ITU-R
    /// BS.775.
    pub channels: Option<u16>,
    /// Keeps the downmix's gains as ITU-R BS.775 gives them. Samples can
    /// then pass full scale, which only a 32-bit float output holds.
    /// Default `false`: the gains are scaled so that none does.
    pub unscaled_mix: bool,
    /// Leaves out the silence of an MP4 edit list's leading empty edits:
    /// the output begins with the first presented media sample, for a
    /// caller that places the stream itself. Default `false`.
    pub skip_leading_silence: bool,
    /// The time of an MP4 stream's presentation at which the output begins,
    /// in nanoseconds: the silence of the leading empty edits before it is
    /// left out, and never a media sample. Default 0.
    pub origin_ns: u64,
    /// Ends an MP4 stream's last packet after the samples its duration
    /// declares (ISO/IEC 14496-12 8.6.1.2), when it decodes to more. A last
    /// packet of several MP3 frames is ended only when it starts where its
    /// time says. A FLAC frame is never ended: its own header gives its
    /// length, and FLAC has no padding (FLAC in ISOBMFF section 3.3.4).
    /// Default `false`: the packet's every sample.
    pub trim_last_packet: bool,
    /// Refuses an AAC packet with anything that decoding leaves out or that
    /// its configuration does not declare (`coreav_aac::Frame::irregular`).
    /// Default `false`: it is decoded as far as it goes.
    pub strict: bool,
    /// What happens where a packet does not start at the end of the one
    /// before it. Default [`Gaps::Join`].
    pub gaps: Gaps,
}

/// What a decode does where the packets' times leave a gap between them or
/// overlap, by more than a tick of the container's clock. MP3 frames cut from
/// packets of other sizes have no times of their own and are always joined.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Gaps {
    /// Joins the packets' samples, whatever their times.
    #[default]
    Join,
    /// Joins them and tells the sink with [`Sink::jump`].
    Report,
    /// Keeps the output within 20 ms of the packets' times: a longer gap is
    /// filled with silence, and samples whose time has passed are left out.
    /// Packets off their place for less than a second are joined.
    Fill,
}

impl Default for Options {
    fn default() -> Self {
        Self {
            stream: None,
            format: SampleFormat::S16,
            threads: 1,
            sample_rate: None,
            channels: None,
            unscaled_mix: false,
            skip_leading_silence: false,
            origin_ns: 0,
            trim_last_packet: false,
            strict: false,
            gaps: Gaps::Join,
        }
    }
}

/// The format of the output, known before its first sample.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct OutputFormat {
    /// Sample rate in Hz.
    pub sample_rate: u32,
    /// Channels.
    pub channels: u16,
    /// Speaker positions, as WAV's `dwChannelMask` (0 when unknown).
    pub channel_mask: u32,
    /// Sample format.
    pub format: SampleFormat,
}

/// The decoded stream as its codec configuration describes it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct StreamFormat {
    /// The codec.
    pub codec: Codec,
    /// Sample rate in Hz.
    pub sample_rate: u32,
    /// Channels.
    pub channels: u16,
    /// Bits per sample of a lossless codec.
    pub bits_per_sample: Option<u32>,
}

/// Where the output goes.
pub trait Sink {
    /// Called once, before the first samples.
    fn start(&mut self, format: &OutputFormat) -> Result<(), Error>;
    /// Interleaved little-endian samples of the output format: whole sample
    /// frames (one sample of every channel). At the stream's own rate and
    /// channels, the samples of one call all come from one packet.
    fn write(&mut self, samples: &[u8]) -> Result<(), Error>;
    /// With [`Gaps::Report`]: the samples written next start `samples` per
    /// channel after the end of those before, or that many before it. A gap
    /// that begins in what the sink takes is reported whole.
    ///
    /// With every [`Gaps`], a jump before the first samples tells how much of
    /// Opus's pre-skip was left out of an MP4 stream without an edit list to
    /// apply: the media after it keeps its time.
    fn jump(&mut self, samples: i64) -> Result<(), Error> {
        let _ = samples;
        Ok(())
    }
    /// The samples per channel of the output the sink takes, asked after
    /// [`Sink::start`] and each [`Sink::jump`]: the others are not written,
    /// and are not decoded where that cannot change the ones that are
    /// (`docs/design/audio-decode.md`, "Part of a stream").
    fn wanted(&self) -> Range<u64> {
        0..u64::MAX
    }
}

/// What a request decoded.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Summary {
    /// The stream's position among all tracks of the file.
    pub stream_index: usize,
    /// The stream as decoded.
    pub stream: StreamFormat,
    /// The output.
    pub output: OutputFormat,
    /// Packets read.
    pub packets: u64,
    /// Samples written per channel, without the ones the sink did not want.
    pub samples: u64,
    /// With [`Gaps::Fill`]: whether the packets' times say little about when
    /// their samples play, so that joined packets lose less: more samples
    /// were left out for overlaps than written, or a second of sound, or
    /// 1,024 packets, came at times that grow by less than half of it, at
    /// the start of the stream or within ten seconds of a gap or an overlap
    /// that makes up for it.
    pub uneven_times: bool,
    /// Where the presented media sits in the output: the silence written
    /// for empty edits (`docs/design/audio-decode.md`, "Edit lists").
    pub timeline: Timeline,
    /// Recoverable problems.
    pub warnings: Vec<Warning>,
}

/// The output's presentation timeline: sample n of the output is the
/// sound at presentation time n / rate, and empty edits are silence.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Timeline {
    /// Samples per channel before the first presented media sample: the
    /// silence of the leading empty edits, 0 without one (all the samples
    /// when no media sample was written).
    pub start: u64,
    /// Every span of silence an empty edit wrote, in output order.
    pub silence: Vec<SilenceSpan>,
}

/// A span of silence an empty edit wrote.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SilenceSpan {
    /// Its first sample per channel in the output.
    pub at: u64,
    /// Its length in samples per channel.
    pub samples: u64,
}

/// Decodes the stream `options` names from `source` into `sink`.
pub fn decode<S: Source>(
    source: S,
    options: &Options,
    limits: &Limits,
    sink: &mut dyn Sink,
) -> Result<Summary, Error> {
    let mut source = source;
    let len = source.len()?;
    let mut prefix = [0u8; 4];
    if len >= 4 {
        source.read_exact_at(0, &mut prefix)?;
    }
    // The decoding threads, if any, live inside this scope, which ends
    // only once every one of them has.
    std::thread::scope(|scope| {
        if mkv::sniff(&prefix) {
            decode_matroska(source, options, limits, sink, scope)
        } else {
            match decode_mp4(source, options, limits, sink, scope) {
                Err(Error::Isobmff(mp4::Error::NotIsobmff)) => Err(Error::UnknownContainer),
                other => other,
            }
        }
    })
}

/// An I/O error of the source, as opposed to a malformed file.
pub(crate) fn is_io(error: &Error) -> bool {
    matches!(
        error,
        Error::Isobmff(mp4::Error::Io(_)) | Error::Matroska(mkv::Error::Io(_))
    )
}

/// The codec this crate decodes for an MP4 codec.
fn mp4_codec(codec: mp4::Codec) -> Option<Codec> {
    match codec {
        mp4::Codec::Flac => Some(Codec::Flac),
        mp4::Codec::Mp3 => Some(Codec::Mp3),
        mp4::Codec::Opus => Some(Codec::Opus),
        #[cfg(feature = "aac")]
        mp4::Codec::Aac => Some(Codec::Aac),
        _ => None,
    }
}

/// The codec this crate decodes for a Matroska codec.
fn mkv_codec(codec: mkv::Codec) -> Option<Codec> {
    match codec {
        mkv::Codec::Flac => Some(Codec::Flac),
        mkv::Codec::Mp3 => Some(Codec::Mp3),
        mkv::Codec::Opus => Some(Codec::Opus),
        #[cfg(feature = "aac")]
        mkv::Codec::Aac => Some(Codec::Aac),
        _ => None,
    }
}

fn not_decoded(name: &str) -> Error {
    Error::CodecNotDecoded(name.to_owned())
}

fn decode_mp4<'scope, 'env, S: Source>(
    mut source: S,
    options: &Options,
    limits: &Limits,
    sink: &mut dyn Sink,
    scope: &'scope Scope<'scope, 'env>,
) -> Result<Summary, Error> {
    // Every audio codec the demuxer names, so that a stream this crate does
    // not decode is reported by name rather than as missing.
    let allowlist = mp4::Allowlist::new(&[
        mp4::Codec::Aac,
        mp4::Codec::Mp3,
        mp4::Codec::Opus,
        mp4::Codec::Flac,
        mp4::Codec::Pcm,
    ]);
    let movie = mp4::probe(&mut source, &limits.isobmff, &allowlist)?;
    let track = match options.stream {
        Some(index) => {
            if let Some(track) = movie.tracks.iter().find(|t| t.stream_index == index) {
                if track.kind != mp4::TrackKind::Audio {
                    return Err(Error::NoSuchStream);
                }
                if mp4_codec(track.description.codec).is_none() {
                    return Err(not_decoded(
                        &format!("{:?}", track.description.codec).to_lowercase(),
                    ));
                }
                track
            } else if let Some(dropped) = movie.dropped.iter().find(|d| d.stream_index == index) {
                return Err(not_decoded(&dropped.fourcc.to_string()));
            } else {
                return Err(Error::NoSuchStream);
            }
        }
        None => {
            let audio: Vec<_> = movie
                .tracks
                .iter()
                .filter(|t| t.kind == mp4::TrackKind::Audio)
                .collect();
            match audio
                .iter()
                .copied()
                .find(|t| mp4_codec(t.description.codec).is_some())
            {
                Some(track) => track,
                None => {
                    return Err(match audio.first() {
                        Some(t) => {
                            not_decoded(&format!("{:?}", t.description.codec).to_lowercase())
                        }
                        None => match movie
                            .dropped
                            .iter()
                            .find(|d| d.kind == mp4::TrackKind::Audio)
                        {
                            Some(d) => not_decoded(&d.fourcc.to_string()),
                            None => Error::NoSuchStream,
                        },
                    });
                }
            }
        }
    };
    let codec = mp4_codec(track.description.codec).ok_or(Error::NoSuchStream)?;
    let config = track
        .description
        .codec_config
        .as_ref()
        .map(|c| c.data.as_slice())
        .unwrap_or_default();
    // AAC's configuration is the `DecoderSpecificInfo` inside `esds`;
    // MP4 has no fallback without it.
    #[cfg(feature = "aac")]
    let config = if codec == Codec::Aac {
        match mp4::esds_decoder_specific_info(config) {
            Some((0x66, _)) => return Err(not_decoded("AAC Main")),
            Some((0x68, _)) => return Err(not_decoded("AAC SSR")),
            Some((_, Some(specific))) if !specific.is_empty() => specific,
            _ => return Err(Error::Invalid("an AAC track without a DecoderSpecificInfo")),
        }
    } else {
        config
    };
    let timescale = u64::from(track.timescale.max(1));
    let gapless = movie.gapless_edit(track, &mut source)?;
    let mut budget = mp4::Budget::new(&limits.isobmff);
    let mut packets = movie.packets(track.index, &mut source, &limits.isobmff, &mut budget)?;
    let mut data = Vec::new();
    // The first packet is read before the stream is set up: an MP3
    // stream's format is its first frame's.
    let first = next_mp4(&mut packets, &mut data, limits)?;
    let mut stream = Stream::new(
        codec,
        config,
        first.as_ref().map(|_| data.as_slice()),
        Declared {
            sample_rate: track.description.sample_rate,
            channels: track.description.channels,
        },
        options,
        limits,
        scope,
    )?;
    let mut converter = None;
    let sink: &mut dyn Sink = match stream.plan.take() {
        Some(plan) => converter.insert(Converter::new(plan, sink)),
        None => sink,
    };
    // The edit list's presentation timeline (ISO/IEC 14496-12 8.6.6;
    // docs/design/audio-decode.md, "Edit lists"): empty edits as silence,
    // media edits as their windows, sample-exact.
    let rate = u64::from(stream.out.format.sample_rate);
    let first_dts = first.as_ref().map_or(0, |p| p.dts);
    let mut pre_skip = 0;
    match track.edit_list {
        // Without an edit list to present, the codec's priming samples are
        // still dropped: Opus's pre-skip, which the Opus-in-ISOBMFF mapping
        // leaves to the edit list, and the priming and padding that Apple's
        // encoders state in the iTunes gapless item alone. Beside video that
        // priming stays, unless the caller places the audio itself: without
        // it the sound would come early.
        mp4::EditList::None => {
            let window = gapless.map(|item| {
                let at = |ticks| samples(ticks, u128::from(rate), u128::from(timescale));
                let start = u128::from(item.encoder_delay);
                let kept = movie.tracks.iter().map(|t| t.kind);
                let mut kinds = kept.chain(movie.dropped.iter().map(|d| d.kind));
                let placed = !options.skip_leading_silence
                    && kinds.any(|kind| kind == mp4::TrackKind::Video);
                let end = at(start + u128::from(item.original_samples));
                (if placed { 0 } else { at(start) }, end)
            });
            stream.end = window.map(|(_, to)| to);
            if window.is_none() {
                pre_skip = stream.pre_skip;
            }
            let (from, to) = window.unwrap_or((pre_skip, u64::MAX));
            stream.out.plan = VecDeque::from([Piece::Media { from, to }]);
        }
        mp4::EditList::Simple { .. } | mp4::EditList::Multiple => {
            let edits = track
                .edits
                .iter()
                .map(|e| (e.segment_duration, e.media_time));
            stream.out.plan = plan(
                edits,
                first_dts,
                rate,
                timescale,
                u64::from(movie.timescale),
            );
            let mut ahead = samples(
                u128::from(options.origin_ns),
                u128::from(rate),
                1_000_000_000,
            );
            while let Some(Piece::Silence(silence)) = stream.out.plan.front_mut() {
                let left_out = ahead.min(*silence);
                ahead -= left_out;
                *silence -= left_out;
                if *silence > 0 || ahead == 0 {
                    break;
                }
                stream.out.plan.pop_front();
            }
            if options.skip_leading_silence {
                let mut skipped = 0u64;
                while let Some(Piece::Silence(samples)) = stream.out.plan.front() {
                    skipped = skipped.saturating_add(*samples);
                    stream.out.plan.pop_front();
                }
                // The edits after it saturate too, and would present nothing.
                if skipped == u64::MAX {
                    return Err(Error::Unsupported(
                        "leading empty edits longer than 2^64 samples",
                    ));
                }
            }
            // Past the last media edit nothing is presented: packets that
            // start at or after its end are not decoded, by their
            // timestamps, nor frames cut from packets, by their own
            // positions, so where decoding stops is known before it starts
            // and never depends on the threads.
            // A last window that runs to the media's end (its end
            // saturated) sets no stop.
            stream.end = stream
                .out
                .plan
                .iter()
                .rev()
                .find_map(|piece| match piece {
                    Piece::Media { to, .. } => Some(*to),
                    _ => None,
                })
                .filter(|to| *to != u64::MAX);
        }
        mp4::EditList::Unsupported => {
            stream.out.warnings.push(Warning::EditListIgnored);
            pre_skip = stream.pre_skip;
            stream.out.plan = VecDeque::from([Piece::Media {
                from: pre_skip,
                to: u64::MAX,
            }]);
        }
    }
    let presented = stream
        .out
        .plan
        .iter()
        .filter_map(|piece| match piece {
            Piece::Media { from, to } if from < to => Some(*from),
            _ => None,
        })
        .min()
        .unwrap_or(0);
    stream.sink_started(sink)?;
    // The media keeps its times without an edit list (ISO/IEC 14496-12
    // 8.6.5).
    if pre_skip > 0 {
        let samples = i64::try_from(pre_skip).unwrap_or(i64::MAX);
        stream.out.jump(samples, sink)?;
    }
    let mut next = first;
    let end = stream.end;
    // The packet's start in samples from the first packet, compared exactly:
    // (dts - first) × rate ≥ end × timescale.
    let since = |packet: &mp4::Packet| {
        u128::try_from(i128::from(packet.dts) - i128::from(first_dts)).unwrap_or(0)
    };
    let past_end = |packet: &mp4::Packet| {
        end.is_some_and(|end| {
            since(packet).saturating_mul(u128::from(rate))
                >= u128::from(end).saturating_mul(u128::from(timescale))
        })
    };
    let duration = |packet: &mp4::Packet| scale(u64::from(packet.duration), rate, timescale);
    if let Some((count, frame)) = stream.skippable() {
        next = skip_mp4(
            count,
            |packet| duration(packet) == frame && !past_end(packet),
            next,
            &mut packets,
            &mut data,
            limits,
            &mut stream,
            sink,
        )?;
    }
    let trims = options.trim_last_packet && codec != Codec::Flac;
    let mut after = Vec::new();
    while let Some(packet) = next {
        if stream.done() {
            break;
        }
        if !stream.reframed() && past_end(&packet) {
            break;
        }
        let duration = duration(&packet);
        let following = next_mp4(&mut packets, &mut after, limits);
        let mut trim = Trim {
            time: Some(Time {
                at: samples(since(&packet), u128::from(rate), u128::from(timescale)),
                tick: rate.div_ceil(timescale),
            }),
            next: following
                .as_ref()
                .ok()
                .and_then(Option::as_ref)
                .map(|next| samples(since(next), u128::from(rate), u128::from(timescale))),
            ..Trim::default()
        };
        if trims && matches!(following, Ok(None)) && packet.duration != 0 {
            trim.declared = Some(Duration {
                start: u64::try_from(since(&packet)).unwrap_or(u64::MAX),
                ticks: packet.duration,
                timescale,
                presented,
            });
        }
        stream.packet(&data, Some(duration), trim, sink)?;
        if stream.lacks_history() {
            let mut budget = mp4::Budget::new(&limits.isobmff);
            let source = packets.source_mut();
            let mut before = movie.packets(track.index, source, &limits.isobmff, &mut budget)?;
            stream.restore(|data| Ok(next_mp4(&mut before, data, limits)?.is_some()))?;
            stream.packet(&data, Some(duration), trim, sink)?;
        }
        core::mem::swap(&mut data, &mut after);
        next = match following {
            Ok(next) => next,
            Err(error) => {
                stream.demux_error(error)?;
                None
            }
        };
    }
    let summary = stream.finish(track.stream_index, sink)?;
    match converter {
        Some(converter) => converter.finish(summary),
        None => Ok(summary),
    }
}

fn decode_matroska<'scope, 'env, S: Source>(
    mut source: S,
    options: &Options,
    limits: &Limits,
    sink: &mut dyn Sink,
    scope: &'scope Scope<'scope, 'env>,
) -> Result<Summary, Error> {
    let segment = mkv::probe(&mut source, &limits.matroska, &mkv::Allowlist::all())?;
    let track = match options.stream {
        Some(index) => {
            if let Some(track) = segment.tracks.iter().find(|t| t.stream_index == index) {
                if track.kind != mkv::TrackKind::Audio {
                    return Err(Error::NoSuchStream);
                }
                if mkv_codec(track.codec).is_none() {
                    return Err(not_decoded(codec_label(track)));
                }
                track
            } else if let Some(dropped) = segment.dropped.iter().find(|d| d.stream_index == index) {
                return Err(not_decoded(&dropped.codec_id));
            } else {
                return Err(Error::NoSuchStream);
            }
        }
        None => {
            let audio: Vec<_> = segment
                .tracks
                .iter()
                .filter(|t| t.kind == mkv::TrackKind::Audio)
                .collect();
            match audio.iter().copied().find(|t| mkv_codec(t.codec).is_some()) {
                Some(track) => track,
                None => {
                    return Err(match audio.first() {
                        Some(t) => not_decoded(codec_label(t)),
                        None => match segment
                            .dropped
                            .iter()
                            .find(|d| d.kind == mkv::TrackKind::Audio)
                        {
                            Some(d) => not_decoded(&d.codec_id),
                            None => Error::NoSuchStream,
                        },
                    });
                }
            }
        }
    };
    let codec = mkv_codec(track.codec).ok_or(Error::NoSuchStream)?;
    if !track.packets_available() {
        return Err(Error::Unsupported(
            "the track's frames cannot be read (content encoding)",
        ));
    }
    let prefix: &[u8] = match &track.encoding {
        mkv::Encoding::None => &[],
        mkv::Encoding::HeaderStripping(bytes) => bytes,
        mkv::Encoding::Encrypted => return Err(Error::Unsupported("encrypted frames")),
        mkv::Encoding::Zlib => return Err(Error::Unsupported("zlib-compressed frames")),
        mkv::Encoding::Unsupported => {
            return Err(Error::Unsupported("the track's content encoding"));
        }
    };
    // A legacy AAC codec ID without `CodecPrivate` names its object type
    // and SBR (the configuration then comes from the rate and channels).
    #[cfg(feature = "aac")]
    if codec == Codec::Aac && track.codec_private.is_none() {
        let refused = match track.profile {
            Some(mkv::Profile::Aac { sbr: true, .. }) => Some("HE-AAC (SBR)"),
            Some(mkv::Profile::Aac { object_type: 1, .. }) => Some("AAC Main"),
            Some(mkv::Profile::Aac { object_type: 3, .. }) => Some("AAC SSR"),
            Some(mkv::Profile::Aac { object_type: 4, .. }) => Some("AAC LTP"),
            _ => None,
        };
        if let Some(name) = refused {
            return Err(not_decoded(name));
        }
    }
    let audio = track.audio.as_ref();
    let ns_per_tick = segment.timestamp_scale.max(1);
    let mut data = Vec::new();
    let mut packets = segment.packets(&mut source, &limits.matroska);
    // The first packet is read before the stream is set up: an MP3
    // stream's format is its first frame's.
    let first = next_mkv(&mut packets, track.index, prefix, &mut data, limits)?;
    let mut stream = Stream::new(
        codec,
        track.codec_private.as_deref().unwrap_or_default(),
        first.as_ref().map(|_| data.as_slice()),
        Declared {
            sample_rate: audio.and_then(mkv::Audio::sample_rate),
            channels: audio.and_then(|a| u32::try_from(a.channels).ok()),
        },
        options,
        limits,
        scope,
    )?;
    let mut converter = None;
    let sink: &mut dyn Sink = match stream.plan.take() {
        Some(plan) => converter.insert(Converter::new(plan, sink)),
        None => sink,
    };
    let rate = u64::from(stream.out.format.sample_rate);
    // `CodecDelay` (RFC 9559 5.1.4.1.25): samples to drop from the start;
    // without one, the codec's own priming samples (Opus's pre-skip).
    let delay = match track.codec_delay {
        0 => stream.pre_skip,
        ns => scale(ns, rate, 1_000_000_000),
    };
    stream.out.plan = VecDeque::from([Piece::Media {
        from: delay,
        to: u64::MAX,
    }]);
    stream.sink_started(sink)?;
    let mut next = first;
    let mut first_pts = None;
    while let Some(packet) = next {
        let duration = packet
            .block_duration
            .map(|ticks| scale(ticks.saturating_mul(ns_per_tick), rate, 1_000_000_000))
            .or_else(|| {
                track
                    .default_duration
                    .map(|ns| scale(ns, rate, 1_000_000_000))
            });
        let padding = packet.discard_padding.unwrap_or(0);
        if padding != 0 && packet.frames_in_block != 1 {
            return Err(Error::Unsupported("audio padding on laced blocks"));
        }
        let samples = scale(padding.unsigned_abs(), rate, 1_000_000_000);
        let pts = packet.pts_ns(&segment);
        first_pts = first_pts.or(pts);
        let time = pts.zip(first_pts).map(|(pts, first)| Time {
            at: self::samples(
                u128::try_from(pts.saturating_sub(first)).unwrap_or(0),
                u128::from(rate),
                1_000_000_000,
            ),
            tick: scale(ns_per_tick, rate, 1_000_000_000).max(1),
        });
        let trim = if padding < 0 {
            Trim {
                start: samples,
                time,
                ..Trim::default()
            }
        } else {
            Trim {
                end: samples,
                time,
                ..Trim::default()
            }
        };
        stream.packet(&data, duration, trim, sink)?;
        next = match next_mkv(&mut packets, track.index, prefix, &mut data, limits) {
            Ok(next) => next,
            Err(error) => {
                stream.demux_error(error)?;
                None
            }
        };
    }
    let summary = stream.finish(track.stream_index, sink)?;
    match converter {
        Some(converter) => converter.finish(summary),
        None => Ok(summary),
    }
}

/// How much of a jump of `samples` from `at` lies in `wanted`, or behind its
/// start when it begins before its end.
pub(crate) fn jump_in(at: u64, samples: i64, wanted: &Range<u64>) -> i64 {
    let count = samples.unsigned_abs();
    let first = if samples < 0 {
        at.saturating_sub(count)
    } else {
        at
    };
    let end = if samples > 0 && at < wanted.end {
        u64::MAX
    } else {
        wanted.end
    };
    let (_, inside) = part(first, count, &(wanted.start..end));
    i64::try_from(inside).unwrap_or(i64::MAX) * samples.signum()
}

/// What `wanted` holds of the `count` samples from sample `at` of the
/// output: the samples to pass over, then the samples to write.
pub(crate) fn part(at: u64, count: u64, wanted: &Range<u64>) -> (u64, u64) {
    let first = at.max(wanted.start);
    let last = at.saturating_add(count).min(wanted.end);
    (first - at, last.saturating_sub(first))
}

/// Skips up to `count` packets, which end before the first sample the sink
/// wants: `next`, whose bytes are in `data`, and the ones after it, up to the
/// first that is not `whole`. Only the last of them is read, for what the
/// packet after it takes from it. Returns that packet, its bytes in `data`.
#[allow(clippy::too_many_arguments)]
fn skip_mp4<S: Source>(
    count: u64,
    whole: impl Fn(&mp4::Packet) -> bool,
    mut next: Option<mp4::Packet>,
    packets: &mut mp4::Packets<'_, S>,
    data: &mut Vec<u8>,
    limits: &Limits,
    stream: &mut Stream<'_>,
    sink: &mut dyn Sink,
) -> Result<Option<mp4::Packet>, Error> {
    let mut last = None;
    let mut passed = 0;
    while let Some(packet) = next.filter(|packet| passed < count && whole(packet)) {
        last = Some(packet);
        passed += 1;
        next = match packets.next().transpose() {
            Ok(next) => next,
            Err(error) => {
                stream.skip(passed, None, sink)?;
                stream.demux_error(error.into())?;
                return Ok(None);
            }
        };
    }
    let (Some(last), Some(packet)) = (last, next) else {
        stream.skip(passed, None, sink)?;
        return Ok(next);
    };
    if passed > 1
        && let Err(error) = read_mp4(packets, &last, data, limits)
    {
        stream.skip(passed - 1, None, sink)?;
        stream.demux_error(error)?;
        return Ok(None);
    }
    stream.skip(passed, Some(data), sink)?;
    if let Err(error) = read_mp4(packets, &packet, data, limits) {
        stream.demux_error(error)?;
        return Ok(None);
    }
    Ok(Some(packet))
}

/// Reads the next packet of the track into `data`.
fn next_mp4<S: Source>(
    packets: &mut mp4::Packets<'_, S>,
    data: &mut Vec<u8>,
    limits: &Limits,
) -> Result<Option<mp4::Packet>, Error> {
    let Some(packet) = packets.next() else {
        return Ok(None);
    };
    let packet = packet?;
    read_mp4(packets, &packet, data, limits)?;
    Ok(Some(packet))
}

/// Reads `packet`'s bytes into `data`.
fn read_mp4<S: Source>(
    packets: &mut mp4::Packets<'_, S>,
    packet: &mp4::Packet,
    data: &mut Vec<u8>,
    limits: &Limits,
) -> Result<(), Error> {
    if u64::from(packet.size) > limits.max_packet_bytes {
        return Err(Error::LimitExceeded(LimitKind::PacketBytes));
    }
    data.clear();
    data.resize(packet.size as usize, 0);
    packets.source_mut().read_exact_at(packet.offset, data)?;
    Ok(())
}

/// Reads the next packet of track `track` into `data`, the stripped header
/// bytes `prefix` first.
fn next_mkv<S: Source>(
    packets: &mut mkv::Packets<'_, S>,
    track: usize,
    prefix: &[u8],
    data: &mut Vec<u8>,
    limits: &Limits,
) -> Result<Option<mkv::Packet>, Error> {
    loop {
        let Some(packet) = packets.next() else {
            return Ok(None);
        };
        let packet = packet?;
        if packet.track != track {
            continue;
        }
        if packet.size() > limits.max_packet_bytes {
            return Err(Error::LimitExceeded(LimitKind::PacketBytes));
        }
        data.clear();
        data.extend_from_slice(prefix);
        let start = data.len();
        data.resize(start.saturating_add(packet.stored_size as usize), 0);
        let stored = data.get_mut(start..).unwrap_or_default();
        packets.source_mut().read_exact_at(packet.offset, stored)?;
        return Ok(Some(packet));
    }
}

fn codec_label(track: &mkv::Track) -> &str {
    if track.codec == mkv::Codec::Other {
        &track.codec_id
    } else {
        track.codec.name()
    }
}

/// The presentation timeline of an edit list, its entries' `(segment_duration,
/// media_time)` in `edits`, in samples at `rate`
/// from the first packet (decode time `first_dts`, media ticks at
/// `timescale`): entry k starts at the exact sum of the durations before it
/// (movie ticks at `movie_timescale`), each boundary rounded to the nearest
/// sample, halves up, and each span the difference of its boundaries. A
/// media edit of duration 0 (the simple model's open one) lasts to the end.
/// 128-bit arithmetic, saturating: no entry overflows it.
fn plan(
    edits: impl IntoIterator<Item = (u64, i64)>,
    first_dts: i64,
    rate: u64,
    timescale: u64,
    movie_timescale: u64,
) -> VecDeque<Piece> {
    let (rate, timescale, movie_timescale) = (
        u128::from(rate),
        u128::from(timescale.max(1)),
        u128::from(movie_timescale.max(1)),
    );
    let samples = |numerator, denominator| samples(numerator, rate, denominator);
    let mut pieces = VecDeque::new();
    let mut elapsed = 0u128;
    for (segment_duration, media_time) in edits {
        let begin = samples(elapsed, movie_timescale);
        elapsed = elapsed.saturating_add(u128::from(segment_duration));
        let length = samples(elapsed, movie_timescale).saturating_sub(begin);
        if media_time < 0 {
            pieces.push_back(Piece::Silence(length));
            continue;
        }
        // The window's start in samples from the first packet, rounded
        // halves up. A media time before the first packet (a fragment's
        // decode time above 0) starts the window before the media: it ends
        // where the edit ends, and the decoded samples begin at 0.
        let since = i128::from(media_time) - i128::from(first_dts);
        let (from, before) = match u128::try_from(since) {
            Ok(since) => (samples(since, timescale), 0),
            Err(_) => {
                let ahead = since.unsigned_abs();
                let rounded = ahead
                    .saturating_mul(rate)
                    .saturating_mul(2)
                    .saturating_add(timescale - 1)
                    / timescale.saturating_mul(2);
                (0, u64::try_from(rounded).unwrap_or(u64::MAX))
            }
        };
        let to = if segment_duration == 0 {
            u64::MAX
        } else {
            from.saturating_add(length).saturating_sub(before)
        };
        pieces.push_back(Piece::Media { from, to });
    }
    pieces
}

/// `numerator / denominator` seconds in samples at `rate`, to the nearest,
/// halves up, saturating.
fn samples(numerator: u128, rate: u128, denominator: u128) -> u64 {
    let rounded = numerator
        .saturating_mul(rate)
        .saturating_mul(2)
        .saturating_add(denominator)
        / denominator.max(1).saturating_mul(2);
    u64::try_from(rounded).unwrap_or(u64::MAX)
}

/// `value * num / den`, rounded to the nearest integer, saturating.
pub(crate) fn scale(value: u64, num: u64, den: u64) -> u64 {
    if den == 0 {
        return 0;
    }
    let product = u128::from(value) * u128::from(num);
    let rounded = (product + u128::from(den) / 2) / u128::from(den);
    u64::try_from(rounded).unwrap_or(u64::MAX)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn decoded_codecs_distinguish_lossless_from_lossy_sources() {
        assert!(Codec::Flac.is_lossless());
        assert!(!Codec::Mp3.is_lossless());
        assert!(!Codec::Opus.is_lossless());
        #[cfg(feature = "aac")]
        assert!(!Codec::Aac.is_lossless());
        assert_eq!(Codec::from_name("pcm_s16le"), None);
        assert_eq!(Codec::from_name("alac"), None);
    }

    fn pieces(edits: &[(u64, i64)], first_dts: i64) -> Vec<Piece> {
        plan(edits.iter().copied(), first_dts, 1000, 1000, 1000).into()
    }

    #[test]
    fn a_window_ends_where_its_edit_ends() {
        assert_eq!(
            pieces(&[(300, 200)], 0),
            [Piece::Media { from: 200, to: 500 }]
        );
        // A media time 100 ticks before the first packet: the window's
        // first 100 samples are before the media.
        assert_eq!(
            pieces(&[(300, 200)], 300),
            [Piece::Media { from: 0, to: 200 }]
        );
        assert_eq!(pieces(&[(50, 200)], 300), [Piece::Media { from: 0, to: 0 }]);
        assert_eq!(
            pieces(&[(10, -1), (0, 5)], 0),
            [
                Piece::Silence(10),
                Piece::Media {
                    from: 5,
                    to: u64::MAX
                }
            ]
        );
    }
}
