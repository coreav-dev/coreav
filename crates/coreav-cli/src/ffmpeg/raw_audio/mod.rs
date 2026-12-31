#[cfg(feature = "aac")]
mod aac;
mod exact;
mod flac;
#[cfg(feature = "transcode")]
mod mp3;
mod mp4;
#[cfg(feature = "transcode")]
pub(crate) use mp4::encoder_metadata;
mod record;
#[cfg(test)]
mod tests;
mod wav;

#[cfg(feature = "transcode")]
pub(super) use mp3::write as write_mp3;

use super::args::{self, AviAudio, Codec, Command, Encoding, MapMetadata, Muxer};
use super::{Refusal, Stop};
use crate::ffprobe::model::{Unit, Value};
use crate::ffprobe::{Report, Stream, StreamKind};
use crate::output::{self, Placement, WriteFailure};
use coreav_audio::raw::{RawF32Format, RawF32Output, RawF32Stream};
use coreav_audio::raw::{RawS16Format, RawS16Output, RawS16Stream};
use coreav_audio::{Error, Limits, Options, OutputFormat, SampleFormat, Sink, Summary};
use coreav_isobmff::{BufferedSource, Source};
use std::io::{Read, Write};
use std::path::Path;

/// The agreement contract of an admitted decoder representation.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DecoderEligibilityKind {
    /// Complete raw decoded samples agree with the pinned reference.
    Exact,
    /// A separately registered decoder conformance contract applies.
    Conformance,
    /// Per-sample numerical bounds apply; this is never exact-output evidence.
    DecodeTolerance,
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum DecoderPlan {
    Builtin(usize),
    Recorded(record::Admission),
    Pcm(crate::ffprobe::audio::wav::PcmEncoding),
    Flac(usize),
}

/// The exact stages resolved before decoding or opening output.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Plan {
    /// The registered decoder contract, independent of exact conversion stages.
    pub eligibility: DecoderEligibilityKind,
    options: Options,
    decoder: DecoderPlan,
    rate: exact::Implementation,
    input_rate: u32,
    channels: exact::ChannelPlan,
    output_rate: u32,
    output_format: SampleFormat,
    wav_metadata: bool,
    /// What MP4 output of the sound alone keeps of the source's tags, and the
    /// language of its track.
    mp4_tags: (coreav_isobmff_write::AudioTags, [u8; 3]),
    /// Whether the source may have more such tags, which were not read.
    mp4_tags_unread: bool,
}

#[cfg(feature = "transcode")]
impl Plan {
    /// The source stream's codec; `None` for a WAVE source's PCM.
    fn source_codec(&self) -> Option<coreav_audio::Codec> {
        match &self.decoder {
            DecoderPlan::Builtin(index) | DecoderPlan::Flac(index) => {
                exact::DECODERS.get(*index).map(|row| row.codec)
            }
            DecoderPlan::Recorded(admission) => Some(admission.codec),
            DecoderPlan::Pcm(_) => None,
        }
    }
}

pub(super) fn legacy(command: &Command, report: &Report, selected: &[usize]) -> bool {
    command.muxer == Muxer::S16le
        && !args::stdout(&command.output)
        && (timed(command)
            || selected.iter().any(|i| {
                report
                    .streams
                    .get(*i)
                    .is_some_and(|stream| super::int(stream, "channels") > 2)
            }))
}

fn timed(command: &Command) -> bool {
    [
        command.input_seek,
        command.input_duration,
        command.input_until,
        command.seek,
        command.duration,
        command.until,
    ]
    .iter()
    .any(Option::is_some)
}

fn command_shape(command: &Command) -> Result<(), Refusal> {
    if !command.more_inputs.is_empty()
        || command.frames != Default::default()
        || timed(command)
        || matches!(command.map_metadata, MapMetadata::Stream(_))
        || (Encoding {
            threads: None,
            ..command.encoding.clone()
        }) != Encoding::default()
    {
        return Err(Refusal::not_native(
            "raw audio with mapping metadata, timing or encoder options",
        ));
    }
    Ok(())
}

fn packing(command: &Command) -> (Codec, SampleFormat) {
    if command.muxer == Muxer::F32le {
        (Codec::PcmF32, SampleFormat::F32)
    } else {
        (Codec::AviAudio(AviAudio::PcmS16), SampleFormat::S16)
    }
}

pub(super) fn plan(
    command: &Command,
    report: &Report,
    selected: &[usize],
    concat: bool,
) -> Result<Plan, Refusal> {
    command_shape(command)?;
    if concat {
        return Err(Refusal::not_native("raw audio from a concat list"));
    }
    let [index] = selected else {
        return Err(Refusal::not_native(
            "raw audio requires exactly one audio stream",
        ));
    };
    let stream = report
        .streams
        .get(*index)
        .filter(|stream| stream.kind == StreamKind::Audio)
        .ok_or_else(|| Refusal::not_native("raw audio requires an audio stream"))?;
    let (codec, output_format) = if command.muxer == Muxer::Wav
        && super::codecs(command, &[(*index, stream)]) == [Some(Codec::PcmF32)]
    {
        (Codec::PcmF32, SampleFormat::F32)
    } else {
        packing(command)
    };
    if super::codecs(command, &[(*index, stream)]) != [Some(codec)] {
        return Err(Refusal::not_native(
            "raw audio with another effective output codec",
        ));
    }
    admit(command, report, *index, stream, output_format, false)
}

/// The decode of the audio `stream` at `index` to the 16-bit PCM written in
/// MP4 beside an encoded video, at the source's rate and channels.
pub(super) fn plan_beside_video(
    command: &Command,
    report: &Report,
    index: usize,
    stream: &Stream,
) -> Result<Plan, Refusal> {
    if super::int(stream, "start_pts") != 0 {
        return Err(Refusal::not_native(
            "PCM beside video from an audio stream that does not start at time 0",
        ));
    }
    let changed = |asked: Option<i64>, name: &str| {
        asked.is_some_and(|asked| {
            !stream.entries.iter().any(|(key, value)| {
                *key == name
                    && matches!(value, Value::Int(n) | Value::Unit(n, Unit::Hertz) if *n == asked)
            })
        })
    };
    if changed(command.sample_rate.map(i64::from), "sample_rate")
        || changed(command.channels.map(i64::from), "channels")
    {
        return Err(Refusal::not_native(
            "PCM beside video with a changed sample rate or channel count",
        ));
    }
    let plan = admit(command, report, index, stream, SampleFormat::S16, true)?;
    if u16::try_from(plan.output_rate).is_err() {
        return Err(Refusal::not_native(
            "PCM in MP4 above 65,535 Hz (its sample entry holds the rate in 16 bits)",
        ));
    }
    Ok(plan)
}

/// Resolves the decoder and the conversions of `stream` to `output_format`,
/// for an output of its own or `beside_video`.
fn admit(
    command: &Command,
    report: &Report,
    index: usize,
    stream: &Stream,
    output_format: SampleFormat,
    beside_video: bool,
) -> Result<Plan, Refusal> {
    let codec_name = stream.entries.iter().find_map(|(key, value)| match value {
        Value::Str(name) if *key == "codec_name" => Some(name.as_str()),
        _ => None,
    });
    let wave = super::format_name(report) == Some("wav");
    if wave && command.muxer == Muxer::Wav && args::stdout(&command.output) {
        return Err(Refusal::not_native("WAVE to WAV stdout is not registered"));
    }
    let pcm = if wave {
        Some(
            codec_name
                .and_then(exact::wav_decoder)
                .ok_or_else(|| Refusal::not_native("an unregistered WAVE PCM representation"))?,
        )
    } else {
        None
    };
    let codec = codec_name.and_then(coreav_audio::Codec::from_name);
    let bits = pcm
        .map(|encoding| u32::from(encoding.bytes()) * 8)
        .or_else(|| {
            stream.entries.iter().find_map(|(key, value)| match value {
                Value::Str(bits) if *key == "bits_per_raw_sample" => bits.parse::<u32>().ok(),
                _ => None,
            })
        });
    let channels = u16::try_from(super::int(stream, "channels"))
        .map_err(|_| Refusal::not_native("raw audio with unknown channels"))?;
    let layout = stream.entries.iter().find_map(|(key, value)| match value {
        Value::Str(layout) if *key == "channel_layout" => Some(layout.as_str()),
        _ => None,
    });
    if !matches!((channels, layout), (1, Some("mono")) | (2, Some("stereo")))
        && !(wave && matches!((channels, layout), (1 | 2, None)))
    {
        return Err(Refusal::not_native(
            "an unregistered raw audio speaker layout",
        ));
    }
    let output_channels = command.channels.unwrap_or(channels);
    let channel_plan = exact::channels(channels, output_channels, bits, output_format)
        .ok_or_else(|| Refusal::not_native("an unregistered raw audio channel conversion"))?;
    let input_rate = stream
        .entries
        .iter()
        .find_map(|(key, value)| match value {
            Value::Unit(rate, Unit::Hertz) if *key == "sample_rate" => u32::try_from(*rate).ok(),
            _ => None,
        })
        .ok_or_else(|| Refusal::not_native("raw audio with unknown sample rate"))?;
    let output_rate = command.sample_rate.unwrap_or(input_rate);
    let standalone_flac = super::format_name(report) == Some("flac");
    if command.muxer == Muxer::Mp4
        && !beside_video
        && (args::stdout(&command.output)
            || standalone_flac
            || output_format != SampleFormat::S16
            || channels != 1
            || output_channels != 1
            || input_rate != 48_000
            || output_rate != 48_000
            || !report.chapters.is_empty()
            || super::has_disposition(report, stream)
            || command.map_metadata == MapMetadata::Default
                && super::audio::cut_handler_name(report, stream))
    {
        return Err(Refusal::not_native(
            "PCM in MP4 requires a regular output, unchanged mono 48 kHz audio and supported metadata",
        ));
    }
    if standalone_flac && (input_rate != output_rate || channels != output_channels) {
        return Err(Refusal::not_native(
            "standalone FLAC with changed rate or channels",
        ));
    }
    if command.muxer == Muxer::Wav
        && wave
        && (output_format != SampleFormat::S16
            || output_rate != input_rate
            || output_channels != channels
            || !report.chapters.is_empty()
            || command.map_metadata == MapMetadata::Default
                && report
                    .format_tags
                    .iter()
                    .any(|(key, _)| !key.eq_ignore_ascii_case("encoder")))
    {
        return Err(Refusal::not_native(
            "WAVE to WAV output with unregistered packing, rate, channels or metadata",
        ));
    }
    if pcm == Some(crate::ffprobe::audio::wav::PcmEncoding::F32)
        && (output_format != SampleFormat::F32 || output_rate != input_rate)
        || pcm == Some(crate::ffprobe::audio::wav::PcmEncoding::U8)
            && output_format == SampleFormat::S16
            && output_rate != input_rate
    {
        return Err(Refusal::not_native(
            "an unregistered WAVE PCM source, packing or rate composition",
        ));
    }
    if channels != output_channels && input_rate != output_rate {
        return Err(Refusal::not_native(
            "combined channel and rate conversion is not registered",
        ));
    }
    let decoded_format = if pcm == Some(crate::ffprobe::audio::wav::PcmEncoding::F32) {
        SampleFormat::F32
    } else if output_rate != input_rate && bits == Some(16) && output_format == SampleFormat::S16 {
        SampleFormat::S16
    } else if output_rate != input_rate {
        SampleFormat::F32
    } else {
        output_format
    };
    let builtin = exact::DECODERS.iter().position(|row| {
        Some(row.codec) == codec
            && Some(row.bits) == bits
            && row.packing == decoded_format
            && !row.evidence.is_empty()
    });
    let container = match super::format_name(report) {
        Some("wav") => "wav",
        Some("flac") => "flac",
        Some("mov,mp4,m4a,3gp,3g2,mj2") => "mp4",
        Some("matroska,webm") => "matroska",
        _ => {
            return Err(Refusal::not_native(
                "an unregistered raw audio input container",
            ));
        }
    };
    let (decoder, eligibility) = if let Some(encoding) = pcm {
        (DecoderPlan::Pcm(encoding), DecoderEligibilityKind::Exact)
    } else if let Some(index) = builtin {
        let row = exact::DECODERS
            .get(index)
            .ok_or_else(|| Refusal::not_native("missing decoder registration"))?;
        (
            if standalone_flac {
                DecoderPlan::Flac(index)
            } else {
                DecoderPlan::Builtin(index)
            },
            row.eligibility,
        )
    } else {
        let admission = codec
            .and_then(|codec| record::admission(codec, container))
            .ok_or_else(|| {
                Refusal::not_native(if codec_name == Some("aac") {
                    "AAC raw output without a registered byte-exact decoder"
                } else {
                    "an unregistered decoder representation or presentation"
                })
            })?;
        let kind = admission.kind;
        if admission
            .requirements
            .contains(&record::Requirement::OpusMapping0)
            && (admission.codec != coreav_audio::Codec::Opus
                || !opus_mapping0(report, index, channels, input_rate))
        {
            return Err(Refusal::not_native(
                "Opus PCM requires mapping family 0, zero gain and native 48 kHz mono or stereo",
            ));
        }
        (DecoderPlan::Recorded(admission), kind)
    };
    let rate = exact::rate(
        decoded_format,
        output_format,
        channels,
        input_rate,
        output_rate,
    )
    .ok_or_else(|| Refusal::not_native("an unregistered exact raw audio rate conversion"))?;
    Ok(Plan {
        eligibility,
        options: Options {
            stream: Some(index),
            format: decoded_format,
            threads: if wave { 1 } else { command.decoder_threads()? },
            channels: channel_plan.decoder_channels(),
            // Opus is qualified with the whole last packet
            // (docs/design/opus-pcm-eligibility.md).
            trim_last_packet: codec != Some(coreav_audio::Codec::Opus),
            ..Options::default()
        },
        decoder,
        rate,
        input_rate,
        channels: channel_plan,
        output_rate,
        output_format,
        wav_metadata: report.chapters.is_empty()
            && (command.map_metadata != MapMetadata::Default
                || !super::pcm::has_unpreserved_format_metadata(report)),
        mp4_tags_unread: command.map_metadata == MapMetadata::Default
            && super::audio::tags_unread(report, index),
        mp4_tags: if command.muxer == Muxer::Mp4
            && !beside_video
            && command.map_metadata == MapMetadata::Default
        {
            let room = coreav_isobmff::Limits::default().max_retained_bytes;
            super::audio::mp4_tags(report, index, &report.format_tags, room)
        } else {
            (Default::default(), *b"und")
        },
    })
}

struct Bytes<'a>(&'a mut dyn Write);

fn opus_mapping0(report: &Report, index: usize, channels: u16, rate: u32) -> bool {
    rate == 48_000
        && matches!(channels, 1 | 2)
        && report.setups.get(index).is_some_and(|setup| {
            setup.unreadable.is_none()
                && setup.config.as_deref().is_some_and(|config| {
                    coreav_audio::OpusHead::from_config(config).is_ok_and(|head| {
                        head.family() == 0
                            && u16::from(head.channels()) == channels
                            && head.output_gain() == 0
                    })
                })
        })
}

impl Sink for Bytes<'_> {
    fn start(&mut self, _: &OutputFormat) -> Result<(), Error> {
        Ok(())
    }
    fn write(&mut self, samples: &[u8]) -> Result<(), Error> {
        self.0.write_all(samples).map_err(Error::Output)
    }
}

struct Feed<'a> {
    stream: Conversion<'a>,
    rate: u32,
    channels: u16,
}

impl Sink for Feed<'_> {
    fn start(&mut self, format: &OutputFormat) -> Result<(), Error> {
        if format.sample_rate != self.rate
            || format.channels != self.channels
            || format.format != self.stream.input_format()
        {
            return Err(Error::Unsupported(
                "decoder output changed from the exact plan",
            ));
        }
        Ok(())
    }
    fn write(&mut self, samples: &[u8]) -> Result<(), Error> {
        self.stream.write(samples)
    }
}

enum Conversion<'a> {
    S16(RawS16Stream<'a>),
    F32(RawF32Stream<'a>),
}

impl Conversion<'_> {
    fn input_format(&self) -> SampleFormat {
        match self {
            Self::S16(_) => SampleFormat::S16,
            Self::F32(_) => SampleFormat::F32,
        }
    }
    fn write(&mut self, bytes: &[u8]) -> Result<(), Error> {
        match self {
            Self::S16(stream) => stream.write(bytes),
            Self::F32(stream) => stream.write(bytes),
        }
    }
    fn finish(self) -> Result<coreav_audio::raw::RawSummary, Error> {
        match self {
            Self::S16(stream) => stream.finish(),
            Self::F32(stream) => stream.finish(),
        }
    }
}

struct Checked<'a> {
    sink: &'a mut dyn Sink,
    plan: &'a Plan,
}

impl Sink for Checked<'_> {
    fn start(&mut self, format: &OutputFormat) -> Result<(), Error> {
        if format.sample_rate != self.plan.output_rate
            || format.channels != self.plan.channels.output
            || format.format != self.plan.output_format
        {
            return Err(Error::Unsupported("raw output changed from the exact plan"));
        }
        self.sink.start(format)
    }
    fn write(&mut self, samples: &[u8]) -> Result<(), Error> {
        self.sink.write(samples)
    }
}

#[derive(PartialEq, Eq)]
struct Pass {
    decoded: Decoded,
    converted: Option<coreav_audio::raw::RawSummary>,
}

#[derive(PartialEq, Eq)]
enum Decoded {
    Encoded(Summary),
    Pcm(crate::ffprobe::audio::wav::Pcm),
    #[cfg(feature = "aac")]
    Aac {
        packets: u64,
        bytes: u64,
    },
}

enum DecodeError {
    Audio(Error),
    Wave(crate::error::Failure),
}

impl DecodeError {
    fn preflight(self) -> Stop {
        match self {
            Self::Audio(error) => prestart(error),
            Self::Wave(crate::error::Failure::Unsupported(reason)) => Refusal::NotNative(
                crate::fallback::NotNative::property("an unsupported WAVE PCM source", reason),
            )
            .into(),
            Self::Wave(error) => Stop::Failed(WriteFailure::Rejected(error)),
        }
    }

    fn terminal(self) -> WriteFailure {
        match self {
            Self::Audio(error) => audio_failure(error),
            Self::Wave(error) => WriteFailure::Rejected(error),
        }
    }
}

fn conversion<'a>(
    plan: &Plan,
    limits: &Limits,
    sink: &'a mut dyn Sink,
) -> Result<Conversion<'a>, Error> {
    if plan.options.format == SampleFormat::S16 {
        Ok(Conversion::S16(RawS16Stream::new(
            RawS16Format::new(plan.input_rate, plan.channels.output)?,
            RawS16Output::S16 {
                sample_rate: Some(plan.output_rate),
            },
            limits,
            sink,
        )?))
    } else if plan.input_rate == plan.output_rate {
        Ok(Conversion::F32(RawF32Stream::identity(
            plan.input_rate,
            plan.channels.output,
            limits,
            sink,
        )?))
    } else {
        let output = if plan.output_format == SampleFormat::F32 {
            RawF32Output::F32 {
                sample_rate: Some(plan.output_rate),
            }
        } else {
            RawF32Output::S16 {
                sample_rate: Some(plan.output_rate),
            }
        };
        Ok(Conversion::F32(RawF32Stream::new(
            RawF32Format::new(plan.input_rate, plan.channels.output)?,
            output,
            limits,
            sink,
        )?))
    }
}

fn decode(command: &Command, plan: &Plan, sink: &mut dyn Sink) -> Result<Pass, DecodeError> {
    #[cfg(feature = "aac")]
    if plan.eligibility == DecoderEligibilityKind::DecodeTolerance {
        return aac::decode(command, plan, sink);
    }
    if matches!(plan.decoder, DecoderPlan::Pcm(_)) {
        wav::decode(command, plan, sink)
    } else {
        decode_encoded(command, plan, sink).map_err(DecodeError::Audio)
    }
}

fn decode_encoded(command: &Command, plan: &Plan, sink: &mut dyn Sink) -> Result<Pass, Error> {
    let source = BufferedSource::new(command.open_input()?);
    let limits = Limits::default();
    let mut checked = Checked { sink, plan };
    let (decoded, converted) = match plan.rate {
        exact::Implementation::Identity => (
            coreav_audio::decode(source, &plan.options, &limits, &mut checked)?,
            None,
        ),
        exact::Implementation::S16Compatibility | exact::Implementation::F32Compatibility => {
            let stream = conversion(plan, &limits, &mut checked)?;
            let mut feed = Feed {
                stream,
                rate: plan.input_rate,
                channels: plan.channels.output,
            };
            let decoded = coreav_audio::decode(source, &plan.options, &limits, &mut feed)?;
            (decoded, Some(feed.stream.finish()?))
        }
    };
    let valid_decoder = match &plan.decoder {
        DecoderPlan::Pcm(_) | DecoderPlan::Flac(_) => false,
        DecoderPlan::Builtin(index) => exact::DECODERS.get(*index).is_some_and(|row| {
            plan.eligibility == row.eligibility
                && decoded.stream.codec == row.codec
                && decoded.stream.bits_per_sample == Some(row.bits)
                && decoded.timeline.start == 0
                && decoded.timeline.silence.is_empty()
        }),
        DecoderPlan::Recorded(admission) => {
            plan.eligibility == admission.kind
                && decoded.stream.codec == admission.codec
                && (!admission.requirements.contains(&record::Requirement::AacLc)
                    || coreav_audio::Codec::from_name("aac") == Some(decoded.stream.codec))
                && (!admission
                    .requirements
                    .contains(&record::Requirement::OpusMapping0)
                    || decoded.timeline.start == 0 && decoded.timeline.silence.is_empty())
        }
    };
    if !valid_decoder
        || decoded.stream.sample_rate != plan.input_rate
        || decoded.stream.channels != plan.channels.input
        || !decoded.warnings.is_empty()
    {
        return Err(Error::Unsupported(
            "raw audio decoder or presentation differs from its exact registration",
        ));
    }
    Ok(Pass {
        decoded: Decoded::Encoded(decoded),
        converted,
    })
}

fn packet_presentation(command: &Command, plan: &Plan, pass: &Pass) -> Result<(), Stop> {
    let Decoded::Encoded(decoded) = &pass.decoded else {
        return Ok(());
    };
    let mut source = BufferedSource::new(command.open_input().map_err(WriteFailure::from)?);
    let size = source.len().map_err(WriteFailure::from)?;
    let mut probed = crate::ffprobe::probe(&mut source, size, &command.input, None)
        .map_err(WriteFailure::Rejected)?;
    let index = plan
        .options
        .stream
        .ok_or_else(|| Refusal::not_native("raw audio without a selected stream"))?;
    if matches!(&plan.decoder, DecoderPlan::Recorded(admission)
        if admission.requirements.contains(&record::Requirement::OpusMapping0))
        && !opus_mapping0(&probed.report, index, plan.channels.input, plan.input_rate)
    {
        return Err(Refusal::not_native("Opus PCM configuration changed after planning").into());
    }
    let mut payloads = vec![false; probed.report.streams.len()];
    if let Some(payload) = payloads.get_mut(index) {
        *payload = true;
    }
    let mut packets = 0u64;
    let mut samples = 0u64;
    let mut unsupported = false;
    probed
        .packets
        .visit(&payloads, &mut |packet| {
            if packet.stream != index {
                return Ok(true);
            }
            unsupported |= packet.corrupt;
            match &plan.decoder {
                DecoderPlan::Pcm(_) | DecoderPlan::Flac(_) => {
                    unsupported = true;
                }
                DecoderPlan::Builtin(index) => {
                    let Some(row) = exact::DECODERS.get(*index) else {
                        unsupported = true;
                        return Ok(false);
                    };
                    let exact::Presentation::CompletePackets { frames } = row.presentation;
                    unsupported |= packet.discard
                        || !packet.side_data.is_empty()
                        || packet.pts != packet.dts
                        || packets == 0 && packet.pts != Some(0);
                    if let Some(count) = frames(&packet.data) {
                        samples = samples.saturating_add(u64::from(count));
                    } else {
                        unsupported = true;
                    }
                }
                DecoderPlan::Recorded(admission) => {
                    for requirement in &admission.requirements {
                        unsupported |= match requirement {
                            record::Requirement::SupportedMp4Timeline => {
                                packet.pts.is_none() || packet.pts != packet.dts
                            }
                            record::Requirement::Mpeg1Layer3 => !mpeg1_frames(&packet.data),
                            record::Requirement::AacLc => {
                                coreav_audio::Codec::from_name("aac") != Some(decoded.stream.codec)
                            }
                            record::Requirement::OpusMapping0 => {
                                decoded.stream.codec != coreav_audio::Codec::Opus
                                    || decoded.stream.sample_rate != 48_000
                                    || !matches!(decoded.stream.channels, 1 | 2)
                            }
                            record::Requirement::AacSeparablePnsOrNoNoise
                            | record::Requirement::FfmpegAacMp4Timeline => true,
                        };
                    }
                }
            }
            packets = packets.saturating_add(1);
            Ok(true)
        })
        .map_err(WriteFailure::Rejected)?;
    if unsupported
        || packets != decoded.packets
        || matches!(plan.decoder, DecoderPlan::Builtin(_)) && samples != decoded.samples
    {
        return Err(Refusal::not_native(
            "raw audio presentation differs from complete decoded packets",
        )
        .into());
    }
    Ok(())
}

fn mpeg1_frames(mut bytes: &[u8]) -> bool {
    if bytes.is_empty() {
        return false;
    }
    while !bytes.is_empty() {
        let Ok(header) = coreav_audio::mp3::Header::parse(bytes) else {
            return false;
        };
        if header.version != coreav_audio::mp3::Version::Mpeg1 {
            return false;
        }
        let Some(length) = header.frame_bytes() else {
            return false;
        };
        let Some(tail) = bytes.get(length..) else {
            return false;
        };
        bytes = tail;
    }
    true
}

/// Decodes the stream of a [`plan_beside_video`] plan to a spool file next
/// to `output`, and checks it against the source's packets.
#[cfg(feature = "transcode")]
pub(super) fn spool(
    command: &Command,
    plan: &Plan,
    output: &Path,
) -> Result<coreav_transcode::PcmAudio, Stop> {
    let failed = |error| Stop::Failed(crate::transcode::failure(error));
    let mut writer =
        coreav_transcode::PcmWriter::create(output, coreav_transcode::pipeline::MAX_SPOOL_BYTES)
            .map_err(failed)?;
    let pass = decode(command, plan, &mut Bytes(&mut writer)).map_err(DecodeError::preflight)?;
    packet_presentation(command, plan, &pass)?;
    let (Some(stream), Some(codec), Ok(channels)) = (
        plan.options.stream,
        plan.source_codec(),
        u8::try_from(plan.channels.output),
    ) else {
        return Err(Refusal::not_native("PCM of an unregistered source stream").into());
    };
    writer
        .finish(stream, codec, plan.output_rate, channels)
        .map_err(failed)
}

pub(super) fn write(command: &Command, plan: &Plan) -> Result<serde_json::Value, Stop> {
    if (plan.eligibility == DecoderEligibilityKind::DecodeTolerance || command.muxer == Muxer::Mp4)
        && !args::stdout(&command.output)
    {
        match std::fs::symlink_metadata(&command.output) {
            Ok(metadata)
                if !metadata.file_type().is_file() || metadata.permissions().readonly() =>
            {
                return Err(Refusal::not_native(if command.muxer == Muxer::Mp4 {
                    "PCM in MP4 requires a writable regular-file destination"
                } else {
                    "AAC PCM requires a writable regular-file destination"
                })
                .into());
            }
            Err(error) if error.kind() != std::io::ErrorKind::NotFound => {
                return Err(Stop::Failed(audio_failure(Error::Output(error))));
            }
            _ => {}
        }
    }
    let placement = if args::stdout(&command.output) {
        Placement::Now { force: false }
    } else {
        super::check_output(command, Path::new(&command.output))?
    };
    if matches!(plan.decoder, DecoderPlan::Flac(_)) {
        return flac::write(command, plan, placement);
    }
    let mut content = None;
    let before = if command.muxer == Muxer::Mp4 {
        let mut out = std::io::sink();
        let mut tally = mp4::Tally::new(&mut out, None);
        let before = decode(command, plan, &mut tally).map_err(DecodeError::preflight)?;
        content = Some(tally.content());
        before
    } else {
        decode(command, plan, &mut Bytes(&mut std::io::sink())).map_err(DecodeError::preflight)?
    };
    packet_presentation(command, plan, &before)?;
    if command.muxer == Muxer::Mp4 {
        let content = content.ok_or_else(|| Refusal::not_native("missing PCM in MP4 preflight"))?;
        return mp4::write(command, plan, &before, content, placement);
    }
    if command.muxer == Muxer::Wav && matches!(plan.decoder, DecoderPlan::Pcm(_)) {
        return wav::write(command, plan, &before, placement);
    }
    let header = if command.muxer == Muxer::Wav {
        let summary = before
            .converted
            .ok_or_else(|| Refusal::not_native("WAV without a qualified sample count"))?;
        let header = |length| {
            coreav_audio::wav::header(
                summary.output.format,
                summary.output.channels,
                summary.output.sample_rate,
                summary.output.channel_mask,
                length,
            )
        };
        let bytes = summary
            .output_frames
            .checked_mul(u64::from(summary.output.channels) * summary.output.format.bytes() as u64)
            .filter(|bytes| coreav_audio::wav::fits(&header(None), *bytes))
            .ok_or_else(|| Refusal::not_native("WAV output exceeds its size fields"))?;
        let length = (!args::stdout(&command.output)).then_some(bytes);
        let tagged = if plan.eligibility == DecoderEligibilityKind::DecodeTolerance
            && summary.output.format == SampleFormat::S16
            && plan.wav_metadata
        {
            match wav::output_header(summary.output.sample_rate, summary.output.channels, length) {
                Ok(header) => Some(header),
                Err(Error::Unsupported(_)) => None,
                Err(error) => return Err(prestart(error)),
            }
        } else {
            None
        };
        Some(tagged.unwrap_or_else(|| header(length)))
    } else {
        None
    };
    let run = |out: &mut dyn Write| -> Result<serde_json::Value, WriteFailure> {
        if let Some(header) = &header {
            out.write_all(header).map_err(Error::Output)?;
        }
        let after = decode(command, plan, &mut Bytes(out)).map_err(DecodeError::terminal)?;
        if before != after {
            return Err(audio_failure(Error::Invalid(
                "raw audio changed between preflight and execution",
            )));
        }
        Ok(serde_json::Value::Null)
    };
    if args::stdout(&command.output) {
        let mut out = output::media_stdout();
        let result = run(&mut out).map_err(Stop::Failed)?;
        out.flush()
            .map_err(|e| Stop::Failed(audio_failure(Error::Output(e))))?;
        Ok(result)
    } else {
        output::to_file(Path::new(&command.output), placement, run).map_err(Stop::Failed)
    }
}

fn prestart(error: Error) -> Stop {
    match error {
        Error::Unsupported(reason) => Refusal::not_native(reason).into(),
        error => Stop::Failed(audio_failure(error)),
    }
}

fn audio_failure(error: Error) -> WriteFailure {
    match error {
        Error::Output(error) => WriteFailure::Rejected(crate::error::Failure::io(error)),
        error => error.into(),
    }
}

/// The codec that `command` gives the one audio stream of a raw PCM input:
/// `default` without an option for it.
fn effective_codec(command: &Command, default: Codec) -> Codec {
    command
        .codecs
        .iter()
        .rev()
        .find(|(spec, _)| {
            matches!(
                spec,
                args::Spec::All
                    | args::Spec::Index(0)
                    | args::Spec::Kind(crate::ffprobe::args::Kind2::Audio, None | Some(0))
            )
        })
        .map_or(default, |(_, codec)| *codec)
}

/// The whole sample frames of an input, as they arrive.
struct SampleFrames<R> {
    input: R,
    /// The bytes of one sample frame.
    frame: usize,
    bytes: Vec<u8>,
    /// The whole frames in `bytes`, and the end of what was read after them.
    whole: usize,
    end: usize,
}

impl<R: Read> SampleFrames<R> {
    fn new(input: R, format: RawS16Format) -> Self {
        Self {
            input,
            frame: usize::from(format.channels()) * 2,
            bytes: vec![0; 65_536],
            whole: 0,
            end: 0,
        }
    }

    /// The next frames, or `None` at the end of the input.
    fn next(&mut self) -> Result<Option<&[u8]>, Error> {
        let lost = || Error::Invalid("raw PCM read buffer");
        loop {
            self.bytes.copy_within(self.whole..self.end, 0);
            self.end -= self.whole;
            self.whole = 0;
            let room = self.bytes.get_mut(self.end..).ok_or_else(lost)?;
            let count = match self.input.read(room) {
                Err(error) if error.kind() == std::io::ErrorKind::Interrupted => continue,
                result => result.map_err(Error::Output)?,
            };
            if count == 0 {
                return Ok(None);
            }
            self.end += count;
            self.whole = self.end / self.frame * self.frame;
            if self.whole > 0 {
                return self.bytes.get(..self.whole).ok_or_else(lost).map(Some);
            }
        }
    }

    /// Whether the input ended inside a sample frame.
    fn cut(&self) -> bool {
        self.end > self.whole
    }
}

pub(super) fn write_raw(
    command: &Command,
    format: RawS16Format,
) -> Result<serde_json::Value, Stop> {
    command_shape(command)?;
    if command.no_audio || !command.maps.is_empty() {
        return Err(Refusal::not_native("raw PCM with stream mapping or disabled audio").into());
    }
    let (codec, packing) = packing(command);
    if effective_codec(command, codec) != codec
        || command
            .channels
            .is_some_and(|channels| channels != format.channels())
        || exact::channels(format.channels(), format.channels(), Some(16), packing).is_none()
    {
        return Err(Refusal::not_native(
            "raw PCM with an unregistered codec or channel conversion",
        )
        .into());
    }
    let rate = command.sample_rate.unwrap_or(format.rate());
    exact::rate(
        SampleFormat::S16,
        packing,
        format.channels(),
        format.rate(),
        rate,
    )
    .ok_or_else(|| Refusal::not_native("an unregistered exact raw PCM rate conversion"))?;
    let output = if packing == SampleFormat::F32 {
        RawS16Output::F32
    } else {
        RawS16Output::S16 {
            sample_rate: Some(rate),
        }
    };
    let limits = Limits::default();
    RawS16Stream::new(format, output, &limits, &mut Bytes(&mut std::io::sink()))
        .map_err(prestart)?;
    let pipe = args::stdin(&command.input);
    if !pipe {
        let bytes = std::fs::metadata(&command.input)
            .map_err(|e| Stop::Failed(audio_failure(Error::Output(e))))?
            .len();
        coreav_audio::raw::RawS16Plan::new(format, command.sample_rate, bytes, &limits)
            .map_err(prestart)?;
    }
    let input: Box<dyn Read> = if pipe {
        Box::new(crate::stdin::Stdin::lock())
    } else {
        Box::new(
            std::fs::File::open(&command.input)
                .map_err(|e| Stop::Failed(Error::Output(e).into()))?,
        )
    };
    let mut input = SampleFrames::new(input, format);
    let placement = if args::stdout(&command.output) {
        Placement::Now { force: false }
    } else {
        super::check_output(command, Path::new(&command.output))?
    };
    let mut run = |out: &mut dyn Write| -> Result<serde_json::Value, Error> {
        let mut sink = Bytes(out);
        let mut stream = RawS16Stream::new(format, output, &limits, &mut sink)?;
        while let Some(samples) = input.next()? {
            stream.write(samples)?;
        }
        if input.cut() {
            return Err(Error::Invalid("raw PCM input ends inside a sample frame"));
        }
        stream.finish()?;
        Ok(serde_json::Value::Null)
    };
    if args::stdout(&command.output) {
        let mut out = output::media_stdout();
        let result = run(&mut out).map_err(|e| Stop::Failed(audio_failure(e)))?;
        out.flush()
            .map_err(|e| Stop::Failed(audio_failure(Error::Output(e))))?;
        Ok(result)
    } else {
        output::to_file(Path::new(&command.output), placement, |out| {
            run(out).map_err(audio_failure)
        })
        .map_err(Stop::Failed)
    }
}
