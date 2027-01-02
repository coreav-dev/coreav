//! `coreav ffmpeg` command lines that encode the video with `libx264`,
//! run through `coreav transcode`'s pipeline
//! (`docs/design/transcode.md`, "Through `coreav ffmpeg`"): the encoder
//! options read as `ffmpeg` reads them, and the refusals where `ffmpeg`'s
//! defaults would give another output than the pipeline's.

use std::path::{Path, PathBuf};
use std::time::Instant;

use coreav_frame::{Orientation, Rect};
use coreav_isobmff::{BufferedSource, FileSource, Parsed, Rational, Source, parse_box_header};
use coreav_thumbnail::ThumbnailOptions;
use coreav_transcode::aac;
use coreav_transcode::audio::{Application, Bandwidth, OpusOptions, Vbr};
use coreav_transcode::encoder::{
    Constraints, LEVELS, MAX_BITRATE, MAX_KEYINT, MAX_THREADS, PRESETS, PixelShape, Profile,
};
use coreav_transcode::mp3;
use coreav_transcode::{PixelFormat, Rotation};
use coreav_worker::opus::{MIN_BITRATE, SAMPLE_RATES, max_bitrate};

use super::args::{AudioEncoder, Codec, Command, Encoding, whole_micros};
use super::{NotNative, Refusal, Stop, TranscodeJob};
use crate::error::Failure;
use crate::fallback::Reason;
use crate::ffprobe::model::{Unit, Value};
use crate::ffprobe::{Report, Stream};
use crate::output::{self, WriteFailure};
use crate::strict_safe::{Encoder, StrictSafe};
use crate::transcode::{self, Request};

/// Strict-safe mode's refusal (`crate::strict_safe`), as a command that is
/// not native: refused with exit status 4, and never handed to FFmpeg.
fn refused_strict(message: String) -> Refusal {
    Refusal::NotNative(NotNative {
        reason: Reason::Property("strict-safe mode"),
        message,
    })
}

fn refused(option: &str, value: &str, why: &str) -> Refusal {
    Refusal::NotNative(NotNative {
        reason: Reason::Option(option.to_owned(), Some(value.to_owned())),
        message: format!("'{option} {value}' is not supported: {why}"),
    })
}

/// `-b:v`: `ffmpeg`'s number syntax (digits, a fraction, an SI suffix `k`,
/// `M` or `G`) in bits a second, as the kbit/s libx264 receives: divided by
/// 1,000, the remainder dropped.
fn kbps(text: &str) -> Option<u32> {
    u32::try_from(bits(text)? / 1_000).ok()
}

/// `ffmpeg`'s number syntax ([`kbps`]) in bits a second, the fraction of a
/// bit dropped.
pub(super) fn bits(text: &str) -> Option<u128> {
    let (number, scale) = match text.char_indices().last()? {
        (i, 'k' | 'K') => (text.get(..i)?, 1_000u128),
        (i, 'M') => (text.get(..i)?, 1_000_000),
        (i, 'G') => (text.get(..i)?, 1_000_000_000),
        _ => (text, 1),
    };
    let (whole, fraction) = number.split_once('.').unwrap_or((number, ""));
    if whole.is_empty()
        || !whole
            .bytes()
            .chain(fraction.bytes())
            .all(|b| b.is_ascii_digit())
    {
        return None;
    }
    let digits: u128 = format!("{whole}{fraction}").parse().ok()?;
    let ten = 10u128.checked_pow(u32::try_from(fraction.len()).ok()?)?;
    Some(digits.checked_mul(scale)? / ten)
}

const WHOLE: &str = "it must be a number that a 32-bit integer holds";

/// An option's number in `ffmpeg`'s syntax: a decimal, with an exponent or an
/// SI suffix `k`, `M` or `G`. Its expressions are left out.
fn number(text: &str) -> Option<f64> {
    let (digits, scale) = match text.char_indices().last()? {
        (i, 'k' | 'K') => (text.get(..i)?, 1e3),
        (i, 'M') => (text.get(..i)?, 1e6),
        (i, 'G') => (text.get(..i)?, 1e9),
        _ => (text, 1.0),
    };
    let plain = |b: u8| b.is_ascii_digit() || matches!(b, b'.' | b'+' | b'-' | b'e' | b'E');
    let number = digits.bytes().all(plain).then(|| digits.parse::<f64>())?;
    number.ok().map(|n| n * scale).filter(|n| n.is_finite())
}

/// The libopus settings of `command` for the stream `source`, read as
/// `ffmpeg` reads them: without `-ar` the encoder's rate nearest the
/// source's, the higher of two as near.
pub fn opus_options(command: &Command, source: &Stream) -> Result<OpusOptions, Refusal> {
    let entry = |name: &str| source.entries.iter().find(|(key, _)| *key == name);
    let rate = match entry("sample_rate") {
        Some((_, Value::Unit(rate, Unit::Hertz))) => u32::try_from(*rate).ok(),
        _ => None,
    };
    let nearest = rate.and_then(|rate| {
        let mut rates = SAMPLE_RATES;
        rates.reverse();
        rates.into_iter().min_by_key(|r| r.abs_diff(rate))
    });
    let mut options = OpusOptions {
        sample_rate: command.sample_rate.or(nearest),
        channels: command.channels,
        sixteen_bit: matches!(entry("sample_fmt"), Some((_, Value::Str(f))) if f == "s16"),
        surround: true,
        #[cfg(feature = "native-opus-encoder")]
        native: command.native_opus,
        ..OpusOptions::default()
    };
    // A mono source keeps CoreAV's own limit of 510,000 (RFC 6716 section
    // 2.1.1); `ffmpeg` takes 256,000 a channel.
    let mixed = command.channels == Some(1)
        && matches!(entry("channels"), Some((_, Value::Int(channels))) if *channels > 1);
    if let Some(text) = command.encoding.audio_bitrate.as_ref().filter(|_| mixed)
        && bits(text).is_some_and(|bits| bits > 256_000)
    {
        return Err(refused("-b:a", text, "mono Opus takes at most 256k"));
    }
    for &name in super::args::OPUS_OPTIONS {
        // `ffmpeg` reads only the last of a repeated option.
        let given = &command.encoding.opus;
        let Some((_, text)) = given.iter().rev().find(|(option, _)| *option == name) else {
            continue;
        };
        let bad = |why: &str| refused(name, text, why);
        // The bounds apply before the rounding.
        let whole = |low: i32, high: i32| {
            number(text)
                .filter(|n| (f64::from(low)..=f64::from(high)).contains(n))
                .map(|n| n.round_ties_even() as i32)
        };
        match name {
            "-vbr" => {
                options.vbr = match (text.as_str(), whole(0, 2)) {
                    ("off", _) | (_, Some(0)) => Vbr::Off,
                    ("on", _) | (_, Some(1)) => Vbr::On,
                    ("constrained", _) | (_, Some(2)) => Vbr::Constrained,
                    _ => return Err(bad("it must be off, on or constrained")),
                }
            }
            "-application" => {
                options.application = match (text.as_str(), whole(2_048, 2_051)) {
                    ("voip", _) | (_, Some(2_048)) => Application::Voip,
                    ("audio", _) | (_, Some(2_049)) => Application::Audio,
                    ("lowdelay", _) | (_, Some(2_051)) => Application::LowDelay,
                    _ => return Err(bad("it must be voip, audio or lowdelay")),
                }
            }
            "-frame_duration" => {
                // `ffmpeg` keeps the duration in single precision and drops
                // the fraction of a sample.
                options.frame_samples = number(text)
                    .filter(|n| (2.5..=120.0).contains(n))
                    .map(|n| (n as f32 * 48.0) as u32)
                    .filter(|samples| coreav_worker::opus::FRAME_SIZES.contains(samples))
                    .ok_or_else(|| {
                        bad("it must be one of 2.5, 5, 10, 20, 40, 60, 80, 100 or 120")
                    })?;
            }
            "-compression_level" => {
                let level = whole(i32::MIN, i32::MAX).ok_or_else(|| bad(WHOLE))?;
                options.complexity = u8::try_from(level).ok().filter(|l| *l <= 10).unwrap_or(10);
            }
            "-cutoff" => {
                options.bandwidth = match whole(i32::MIN, i32::MAX).ok_or_else(|| bad(WHOLE))? {
                    4_000 => Some(Bandwidth::Narrow),
                    6_000 => Some(Bandwidth::Medium),
                    8_000 => Some(Bandwidth::Wide),
                    12_000 => Some(Bandwidth::SuperWide),
                    20_000 => Some(Bandwidth::Full),
                    _ => None,
                };
            }
            "-fec" => {
                options.fec = match text.to_ascii_lowercase().as_str() {
                    "1" | "true" | "y" | "yes" | "on" | "enable" | "enabled" => true,
                    "0" | "false" | "n" | "no" | "off" | "disable" | "disabled" => false,
                    _ => return Err(bad("it must be on or off")),
                }
            }
            _ => {
                options.packet_loss = whole(0, 100)
                    .and_then(|loss| u8::try_from(loss).ok())
                    .ok_or_else(|| bad("it must be a number from 0 to 100"))?;
            }
        }
    }
    // The speech modes need 10 ms (RFC 6716 section 2.1.4).
    if options.frame_samples < 480 {
        options.application = Application::LowDelay;
    }
    Ok(options)
}

/// An H.264 level as `ffmpeg` takes it: `4`, `4.1` or `41`.
fn h264_level(text: &str) -> Option<u8> {
    let digits = match text.split_once('.') {
        Some((whole, tenth)) if whole.len() == 1 && tenth.len() == 1 => format!("{whole}{tenth}"),
        None if text.len() == 1 => format!("{text}0"),
        None => text.to_owned(),
        Some(_) => return None,
    };
    let level = digits.parse().ok()?;
    LEVELS.contains(&level).then_some(level)
}

/// The MP3 rate control of `-q:a` (`quality`), or else of `-b:a`.
pub(super) fn mp3_mode(quality: Option<&str>, bitrate: Option<u32>) -> Result<mp3::Mode, Refusal> {
    let Some(text) = quality else {
        return Ok(mp3::Mode::Constant(bitrate));
    };
    text.parse::<f32>()
        .ok()
        .filter(|q| (0.0..=9.0).contains(q))
        .map(mp3::Mode::Quality)
        .ok_or_else(|| {
            Refusal::NotNative(NotNative::option(
                "-q:a",
                Some(text),
                "an MP3 quality outside the native numeric range 0 to 9",
            ))
        })
}

/// Checks explicitly named encoders before reading the input.
pub fn preflight(command: &Command, strict_safe: StrictSafe) -> Result<(), Refusal> {
    if command.muxer == super::args::Muxer::Mp3 {
        authorize_audio(AudioEncoder::Libmp3lame, strict_safe)?;
    }
    for (_, codec) in &command.codecs {
        if let Codec::Audio(encoder) = codec {
            authorize_audio(*encoder, strict_safe)?;
        }
    }
    if command.codecs.iter().any(|(_, c)| *c == Codec::Ffv1)
        || !command.codecs.iter().any(|(_, c)| *c == Codec::Libx264)
    {
        return Ok(());
    }
    strict_safe
        .encoder("auto", None)
        .map(|_| ())
        .map_err(refused_strict)
}

fn check_aac(strict_safe: StrictSafe) -> Result<(), Refusal> {
    strict_safe
        .aac("use -c:a copy or libopus")
        .map_err(|message| Refusal::NotNative(NotNative {
            reason: Reason::Property(
                "encoding audio with aac in strict-safe mode (its encoder is the ffmpeg program)",
            ),
            message,
        }))
}

pub(super) fn authorize_audio(
    encoder: AudioEncoder,
    strict_safe: StrictSafe,
) -> Result<(), Refusal> {
    match encoder {
        AudioEncoder::Aac => check_aac(strict_safe),
        AudioEncoder::Libmp3lame => strict_safe.mp3().map_err(refused_strict),
        AudioEncoder::Libopus => strict_safe.sandbox().map_err(refused_strict),
    }
}

/// Checks the selected encoders, including the muxer's defaults, before decoding.
pub fn encoder(job: &TranscodeJob, strict_safe: StrictSafe) -> Result<Encoder, Refusal> {
    if let Some(audio) = job.audio_encoder {
        authorize_audio(audio, strict_safe)?;
    }
    strict_safe.encoder("auto", None).map_err(refused_strict)
}

/// The maximum GOP length FFmpeg gives libx264 for `-g`: the decimal number
/// `text`, and 1 for 0. FFmpeg's other spellings (`1e2`, `10k`) and its
/// negative values, which mean the default, are not taken.
pub(super) fn keyint(text: &str) -> Option<u32> {
    if text.is_empty() || !text.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    let length = text.parse::<u32>().ok()?.max(1);
    (length <= MAX_KEYINT).then_some(length)
}

/// The request for the pipeline from the command's encoder options, its
/// `encoder` and the audio streams it copies, or the one it encodes with
/// libopus or aac (`audio_encoder`).
pub fn request(
    command: &Command,
    job: &TranscodeJob,
    encoder: Encoder,
    strict_safe: StrictSafe,
) -> Result<Request, Refusal> {
    let TranscodeJob {
        audio,
        audio_encoder,
        left_out_covers,
        shape,
        ..
    } = job;
    let Encoding {
        crf,
        bitrate,
        preset,
        gop,
        profile,
        level,
        threads,
        filter,
        size,
        pixel_format,
        mode: _,
        exact_rate,
        audio_bitrate,
        audio_quality,
        opus: _,
        video_quality: _,
    } = &command.encoding;
    if audio_quality.is_some() && *audio_encoder != Some(AudioEncoder::Libmp3lame) {
        return Err(Refusal::not_native(
            "audio quality options beside video encoding",
        ));
    }
    let mut opus = None;
    let mut aac = None;
    let mut mp3 = None;
    match (audio_encoder, audio.as_slice()) {
        (None, _) => {}
        (Some(encoder), [stream]) => {
            let stream = Some(*stream);
            let (range, why) = match encoder {
                AudioEncoder::Libopus => (
                    MIN_BITRATE..=max_bitrate(8),
                    "the Opus bit rate must be from 6k to 256k bits a second for each channel",
                ),
                AudioEncoder::Aac => (
                    aac::MIN_BITRATE..=aac::MAX_BITRATE,
                    "the AAC bit rate must be from 16k to 512k bits a second",
                ),
                AudioEncoder::Libmp3lame => (
                    mp3::MIN_BITRATE..=mp3::MAX_BITRATE,
                    "the MP3 bit rate must be from 8k to 320k bits a second",
                ),
            };
            let bitrate = match audio_bitrate {
                None => None,
                Some(text) => match bits(text).and_then(|b| u32::try_from(b).ok()) {
                    // `-q:a` decides, and the bit rate is not used.
                    Some(b) if audio_quality.is_some() || range.contains(&b) => Some(b),
                    _ => return Err(refused("-b:a", text, why)),
                },
            };
            match encoder {
                AudioEncoder::Libopus => {
                    opus = Some(transcode::OpusRequest {
                        stream,
                        bitrate,
                        options: OpusOptions {
                            surround: true,
                            ..OpusOptions::default()
                        },
                    });
                }
                AudioEncoder::Aac => aac = Some(transcode::AacRequest { stream, bitrate }),
                AudioEncoder::Libmp3lame => {
                    mp3 = Some(mp3::Mp3Audio {
                        stream,
                        mode: mp3_mode(audio_quality.as_deref(), bitrate)?,
                    });
                }
            }
        }
        (Some(encoder), _) => {
            return Err(Refusal::not_native(match encoder {
                AudioEncoder::Libopus => "encoding other than one audio stream with libopus",
                AudioEncoder::Aac => "encoding other than one audio stream with aac",
                AudioEncoder::Libmp3lame => "encoding other than one audio stream with libmp3lame",
            }));
        }
    }
    if let (Some(_), Some(rate)) = (crf, bitrate) {
        return Err(refused(
            "-b:v",
            rate,
            "a bit rate beside -crf is not native",
        ));
    }
    let crf = match crf {
        None => None,
        Some(text) => match text.parse::<f32>() {
            Ok(q) if (0.0..=51.0).contains(&q) => Some(q),
            _ => return Err(refused("-crf", text, "CRF is a number from 0 to 51")),
        },
    };
    let bitrate = match bitrate {
        None => None,
        Some(text) => match kbps(text) {
            Some(k) if (1..=MAX_BITRATE).contains(&k) => Some(k),
            _ => {
                return Err(refused(
                    "-b:v",
                    text,
                    "the bit rate must be from 1k to 2000M bits a second",
                ));
            }
        },
    };
    let preset = match preset {
        None => "medium".to_owned(),
        Some(p) if PRESETS.contains(&p.as_str()) => p.clone(),
        Some(p) => {
            return Err(refused(
                "-preset",
                p,
                "a preset outside the native preset names",
            ));
        }
    };
    let keyint = match gop {
        None => None,
        Some(text) => Some(keyint(text).ok_or_else(|| {
            refused(
                "-g",
                text,
                "the GOP length must be a whole number from 0 to 2147483647",
            )
        })?),
    };
    let constraints = Constraints {
        profile: match profile.as_deref() {
            None => None,
            Some("baseline") => Some(Profile::Baseline),
            Some("main") => Some(Profile::Main),
            Some("high") => Some(Profile::High),
            Some(p) => {
                return Err(refused(
                    "-profile:v",
                    p,
                    "of the profiles only baseline, main and high are native",
                ));
            }
        },
        level: level
            .as_deref()
            .map(|text| h264_level(text).ok_or_else(|| refused("-level", text, "an unknown level")))
            .transpose()?,
        shape: PixelShape::Stream(*shape),
        exact_rate: *exact_rate,
        ffmpeg_rates: true,
    };
    let threads = match threads.as_deref() {
        None | Some("auto" | "0") => None,
        Some(text) => match text.parse::<u32>() {
            Ok(n) if n <= MAX_THREADS => Some(n),
            _ => return Err(refused("-threads", text, "at most 128 encoder threads")),
        },
    };
    let mut crop = None;
    let scale = match (filter, size) {
        (Some(_), Some(s)) => {
            return Err(refused("-s", s, "a size beside -vf is not native"));
        }
        (Some(f), None) => {
            if let Some(rect) = f.strip_prefix("crop=") {
                crop = Some(literal_crop(rect).ok_or_else(|| {
                    refused(
                        "-vf",
                        f,
                        "of the crops only crop=W:H:X:Y in even pixels is native",
                    )
                })?);
                None
            } else {
                let parsed = f
                    .strip_prefix("scale=")
                    .and_then(|wh| transcode::scale(wh).ok());
                Some(parsed.ok_or_else(|| {
                    refused(
                        "-vf",
                        f,
                        "of the filters only one scale=W:H or crop=W:H:X:Y is native",
                    )
                })?)
            }
        }
        (None, Some(s)) => {
            let parsed = s
                .split_once('x')
                .filter(|(w, h)| {
                    [w, h]
                        .iter()
                        .all(|n| !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit()))
                })
                .and_then(|(w, h)| transcode::scale(&format!("{w}:{h}")).ok());
            let parsed =
                parsed.ok_or_else(|| refused("-s", s, "the size must be WxH in pixels"))?;
            if command.muxer == super::args::Muxer::Mp4
                && !command
                    .codecs
                    .iter()
                    .any(|(_, codec)| *codec == Codec::Libx264)
            {
                None
            } else {
                Some(parsed)
            }
        }
        (None, None) => None,
    };
    let pixel_format = match pixel_format.as_deref() {
        None => None,
        Some("yuv420p") => Some(PixelFormat::YUV420P),
        Some(other) => {
            return Err(refused(
                "-pix_fmt",
                other,
                "the frames are not converted; of the pixel formats only yuv420p is native",
            ));
        }
    };
    Ok(Request {
        #[cfg(feature = "native-h264-encoder")]
        native_h264: None,
        matroska_output: command.muxer.matroska(),
        source_metadata: job.source_tags.as_ref().map(|tags| tags.metadata.clone()),
        flv_output: job.flv_tags.clone(),
        crf,
        bitrate,
        preset,
        keyint,
        constraints,
        scale,
        crop,
        rotation: if command.noautorotate {
            Rotation::Keep
        } else {
            Rotation::Applied
        },
        asked_size: job.asked_size,
        no_audio: audio.is_empty(),
        audio_streams: Some(audio.clone()),
        left_out_covers: left_out_covers.clone(),
        enable_first_tracks: true,
        chapters: job.chapters.clone(),
        ffmpeg_brands: true,
        opus,
        aac,
        mp3,
        pcm: None,
        aac_mp4_tail: true,
        start: match (command.input_seek, command.seek) {
            (Some(seconds), _) => Some(coreav_transcode::OutputStart::Input(whole_micros(seconds))),
            (None, seconds) => {
                seconds.map(|s| coreav_transcode::OutputStart::Output(whole_micros(s)))
            }
        },
        limit: limit(command).ok_or(Refusal::not_native("a time CoreAV cannot represent"))?,
        numbered: None,
        first_decoded: 0,
        limits_anew: Default::default(),
        origin_us: 0,
        audio_start: None,
        copied_audio_bit_rate: (audio_encoder.is_none() && job.pcm.is_none()).then(|| {
            audio_bitrate
                .as_deref()
                .and_then(bits)
                .and_then(|b| u32::try_from(b).ok())
                .map_or(
                    coreav_isobmff_write::CopiedAudioBitRate::FromSource,
                    coreav_isobmff_write::CopiedAudioBitRate::Requested,
                )
        }),
        #[cfg(feature = "input-capture")]
        input_capture: None,
        pixel_format,
        frame_size: job.frame_size,
        one_size: true,
        encoder,
        x264: None,
        ffmpeg: None,
        threads,
        time: super::encode_limit()
            .map_err(|_| Refusal::not_native("an encode without a thread for its clock"))?,
        strict_safe,
        reported: Some(command.reported.clone()),
    })
}

/// Where the output ends before its source; the outer `None` is an overflow.
fn limit(command: &Command) -> Option<Option<coreav_transcode::OutputLimit>> {
    use coreav_transcode::OutputLimit;
    if let Some(frames) = command.frames.limit {
        return Some(Some(OutputLimit::Frames(frames)));
    }
    let before = |seek: Option<Rational>, until: Option<Rational>| match until {
        Some(until) => {
            let from = seek.map_or(Rational::from_int(0), whole_micros);
            let less = Rational::new(from.num.checked_neg()?, from.den)?;
            Some(Some(whole_micros(until).checked_add(less)?))
        }
        None => Some(None),
    };
    let until = before(command.seek, command.until)?;
    let input_until = before(command.input_seek, command.input_until)?;
    let duration = command.duration.map(whole_micros).or(until);
    let input_duration = command.input_duration.map(whole_micros).or(input_until);
    Some(match (duration, input_duration) {
        (Some(seconds), _) => Some(OutputLimit::Duration(seconds)),
        (None, Some(seconds)) => Some(OutputLimit::InputDuration(seconds)),
        (None, None) => None,
    })
}

fn literal_crop(text: &str) -> Option<Rect> {
    let mut fields = text.split(':');
    let mut next = || {
        let field = fields.next()?;
        if field.is_empty() || field.len() > 5 || !field.bytes().all(|b| b.is_ascii_digit()) {
            return None;
        }
        let value = field.parse::<u32>().ok()?;
        (value % 2 == 0).then_some(value)
    };
    let (width, height, x, y) = (next()?, next()?, next()?, next()?);
    if fields.next().is_some()
        || !(2..=coreav_transcode::encoder::MAX_SIZE).contains(&width)
        || !(2..=coreav_transcode::encoder::MAX_SIZE).contains(&height)
    {
        return None;
    }
    Some(Rect {
        x,
        y,
        width,
        height,
    })
}

const NOT_COPIED: &str = "copying audio the MP4 writer does not take (AAC, MP3 or Opus as MP4 \
     carries them)";

const ANGLE: &str = "a video shown at an angle that is not a quarter turn, without -noautorotate";

/// The refusals read from the `container` of the input, whose `video` is
/// encoded. Copied `audio` the MP4 writer does not take is refused before
/// the encode, not after it: each copied stream must be AAC or MP3 in an
/// `mp4a` sample entry or Opus in an `Opus` one from MP4/MOV, AAC or Opus
/// from Matroska (`coreav-isobmff-write`'s `remux` and `matroska`); the
/// other audio the writer copies (FLAC, ALAC, AC-3, E-AC-3) is not taken
/// next to an encoded video yet. Matroska output skips that MP4 list: the
/// adapter's mapping check in [`check_source`] refuses what the writer
/// cannot map, with the writer's error, before the encoder starts. The
/// display transform is read whole: without `-noautorotate` the frames are
/// turned and mirrored by it as `ffmpeg` does, except for an angle that is
/// not a quarter turn, which is refused where the track states it. With
/// `-noautorotate` an MP4 source's matrix is written, and a Matroska
/// source's rotation is refused. So is any other projection.
pub(super) fn check_container(
    command: &Command,
    container: coreav_thumbnail::Container,
    video: usize,
    audio: &[usize],
    input: &Path,
) -> Result<(), Stop> {
    let file = FileSource::open(input).map_err(WriteFailure::from)?;
    let refused = |why: &'static str| Err(Refusal::not_native(why).into());
    match container {
        coreav_thumbnail::Container::Mp4 => {
            let Ok(movie) = coreav_isobmff::probe(
                BufferedSource::new(file),
                &coreav_isobmff::Limits::default(),
                &coreav_isobmff::Allowlist::default(),
            ) else {
                return refused("a source whose track matrix could not be read");
            };
            let copied = command.muxer.matroska().is_some()
                || audio.iter().all(|i| {
                    movie.tracks.iter().any(|t| {
                        t.stream_index == *i
                            && matches!(
                                (t.description.codec, &t.description.fourcc.0),
                                (
                                    coreav_isobmff::Codec::Aac | coreav_isobmff::Codec::Mp3,
                                    b"mp4a"
                                ) | (coreav_isobmff::Codec::Opus, b"Opus")
                            )
                    })
                });
            if !copied {
                return refused(NOT_COPIED);
            }
            let Some(track) = movie.tracks.iter().find(|t| t.stream_index == video) else {
                return refused("a source whose track matrix could not be read");
            };
            if track.matrix == coreav_isobmff::IDENTITY_MATRIX {
                return Ok(());
            }
            if command.noautorotate {
                return Ok(());
            }
            if movie.matrix == [0; 9] {
                return refused("a track matrix beside a movie matrix of zeros");
            }
            if Orientation::from_matrix(&track.display_matrix).is_none() {
                return refused(ANGLE);
            }
            Ok(())
        }
        coreav_thumbnail::Container::Matroska => {
            let Ok(segment) = coreav_mkv::probe(
                BufferedSource::new(file),
                &coreav_mkv::Limits::default(),
                &coreav_mkv::Allowlist::any(),
            ) else {
                return refused("a source whose projection could not be read");
            };
            let copied = command.muxer.matroska().is_some()
                || audio.iter().all(|i| {
                    segment.tracks.iter().any(|t| {
                        t.stream_index == *i
                            && matches!(t.codec, coreav_mkv::Codec::Aac | coreav_mkv::Codec::Opus)
                    })
                });
            if !copied {
                return refused(NOT_COPIED);
            }
            let shown = segment
                .tracks
                .iter()
                .find(|t| t.stream_index == video)
                .and_then(|t| t.video.as_ref());
            match shown {
                Some(v) if v.projection_type == 0 && v.pose == [0.0; 3] => Ok(()),
                Some(v) if v.projection_type == 0 && !command.noautorotate => {
                    match Orientation::from_pose(v.pose) {
                        Some(_) => Ok(()),
                        None => refused(ANGLE),
                    }
                }
                _ => refused("a Matroska projection, or a rotation with -noautorotate"),
            }
        }
    }
}

/// The boxes from which the pinned `ffmpeg` takes a stereo or spherical
/// layout, wherever in the file they are, and the compressed movie box, which
/// would hide them.
const LAYOUT_BOXES: [&[u8; 4]; 6] = [b"st3d", b"sv3d", b"uuid", b"vexu", b"hfov", b"cmov"];

/// The Dolby Vision boxes, which the pinned `ffmpeg` writes for a copied
/// stream with `-strict -2` alone.
const DOLBY_VISION_BOXES: [&[u8; 4]; 5] = [b"dvcC", b"dvvC", b"dvwC", b"hvcE", b"avcE"];

/// Whether `-strict -2` may change the copy of an H.264 stream of this MP4
/// file, as [`may_name`] says.
pub(super) fn strict_may_change_a_copy<S: Source>(source: &mut S) -> bool {
    may_name(source, &[&LAYOUT_BOXES[..], &DOLBY_VISION_BOXES].concat())
}

/// Whether an MP4 file may name one of [`LAYOUT_BOXES`], as [`may_name`]
/// says. Matroska states the layout in the track.
fn may_be_spherical<S: Source>(source: &mut S, container: coreav_thumbnail::Container) -> bool {
    container == coreav_thumbnail::Container::Mp4 && may_name(source, &LAYOUT_BOXES)
}

/// Whether an MP4 file names one of `kinds` anywhere outside its media data,
/// holds more there than a movie box may, or cannot be read.
fn may_name<S: Source>(source: &mut S, kinds: &[&[u8; 4]]) -> bool {
    let mut plain = || -> Option<bool> {
        let len = source.len().ok()?;
        let mut left = coreav_isobmff::Limits::default().max_movie_bytes;
        let mut at = 0u64;
        while at < len {
            let room = len.checked_sub(at)?;
            let mut bytes = vec![0; usize::try_from(room.min(32)).ok()?];
            source.read_exact_at(at, &mut bytes).ok()?;
            let Ok(Parsed::Done(header)) = parse_box_header(&bytes, at, room) else {
                return None;
            };
            let end = header.end();
            let size = match &header.kind.0 {
                b"mdat" => header.payload_offset(),
                _ => end,
            }
            .checked_sub(at)?;
            left = left.checked_sub(size.max(32))?;
            bytes.resize(usize::try_from(size).ok()?, 0);
            source.read_exact_at(at, &mut bytes).ok()?;
            if bytes
                .windows(4)
                .any(|word| kinds.iter().any(|kind| word == *kind))
            {
                return Some(false);
            }
            at = end;
        }
        Some(true)
    };
    plain() != Some(true)
}

/// Whether `pts`, sorted, are evenly spaced: one interval above zero
/// between every two. A repeated time is not: `ffmpeg` cannot keep both
/// frames at a constant rate, where the pipeline moves the second one on.
fn evenly_spaced(mut pts: Vec<i64>) -> bool {
    pts.sort_unstable();
    let mut gaps = pts.windows(2).map(|w| match w {
        [a, b] => b.checked_sub(*a),
        _ => None,
    });
    let Some(first) = gaps.next() else {
        return true;
    };
    first.is_some_and(|g| g > 0) && gaps.all(|g| g == first)
}

/// Why FFmpeg's rate or start for a video of these packets is not known well
/// enough for a named `-fps_mode`, with the rate `given` by `-r` and an input
/// `seek`. `cfr` turns either into other numbers of frames. For frames that an
/// edit list hides, FFmpeg's rate also changes with the place of the cut, and
/// it leaves out a frame that starts less than half a tick before the `end` of
/// the edit, which is rounded up here.
fn unclear_with_a_mode(
    packets: &[coreav_thumbnail::StreamPacket],
    codec: coreav_decode::Codec,
    matroska: bool,
    given: bool,
    seek: bool,
    end: Option<i64>,
    time_base: Rational,
) -> Option<&'static str> {
    use coreav_decode::Codec;
    // In seconds. A longer pause anywhere can change FFmpeg's rate.
    const LONGEST_PAUSE: i128 = 5;
    if !matroska {
        let last_tick = end.and_then(|end| end.checked_sub(1));
        let cut = |packet: &coreav_thumbnail::StreamPacket| {
            Some(packet.pts) == last_tick && packet.duration.is_none_or(|ticks| ticks > 1)
        };
        if packets.iter().any(|packet| packet.presented && cut(packet)) {
            return Some(
                "-fps_mode auto, cfr or vfr on a video whose edit list ends as a frame starts",
            );
        }
        let mut shown: Vec<_> = (packets.iter().filter(|packet| packet.presented))
            .map(|packet| i128::from(packet.pts))
            .collect();
        shown.sort_unstable();
        let pause = LONGEST_PAUSE * i128::from(time_base.den);
        let mut pairs = shown.windows(2);
        let long = |pair: &[i128]| matches!(pair, [a, b] if (b - a) * time_base.num > pause);
        if !given && pairs.any(long) {
            return Some(
                "-fps_mode auto, cfr or vfr on a video with a pause of more than 5 seconds \
                 (ffmpeg could take another rate)",
            );
        }
        let hidden = packets.iter().any(|packet| !packet.presented);
        let even = || evenly_spaced(packets.iter().map(|packet| packet.pts).collect());
        return (!given && hidden && !even()).then_some(
            "-fps_mode auto, cfr or vfr on unevenly spaced frames that an edit list hides in part",
        );
    }
    if codec != Codec::H264 && packets.len() <= 3 {
        return Some("-fps_mode auto, cfr or vfr on a Matroska video of one to three frames");
    }
    (codec == Codec::Hevc && super::frames::may_start_before_a_keyframe(packets, seek)).then_some(
        "-fps_mode auto, cfr or vfr on H.265 in Matroska with frames shown before their keyframe",
    )
}

/// Whether `-ss` before `-i` asks for a time before the first frame of `video`.
/// FFmpeg then starts to read the other streams near that frame too.
fn seeks_before_the_video(command: &Command, report: &Report, video: usize) -> bool {
    let start = report.streams.get(video);
    let start = start.and_then(|stream| super::entry_micros(&stream.entries, "start_time"));
    let start = start.and_then(|us| Rational::new(us, 1_000_000));
    command.input_seek.is_some_and(|seek| {
        let sought = super::input_start(report).checked_add(seek);
        let before = sought.and_then(|sought| sought.checked_lt(start?));
        before.unwrap_or(true)
    })
}

/// What [`check_source`] finds out about the frames.
#[derive(Default)]
pub(super) struct Checked {
    pub numbered: Option<coreav_transcode::Numbered>,
    /// The packet that FFmpeg starts to decode at.
    pub first_decoded: usize,
    /// The packets from whose frames on FFmpeg counts a `-t` or `-to` before
    /// `-i` anew.
    pub limits_anew: std::collections::BTreeSet<usize>,
}

/// The refusals where `ffmpeg`'s defaults would change the output: a
/// rotated source without `-noautorotate`, an H.264 picture cropped at its
/// left or top edge (the pinned `ffmpeg` decodes a left crop that is not
/// aligned uncropped, `docs/design/transcode.md`, B9), a source not evenly
/// spaced or whose reordered frames have no composition offsets, without
/// `-fps_mode passthrough`, and a video stream the pipeline would not
/// encode; the copied audio the MP4 writer would fail on after the encode;
/// and, for Matroska output, copied audio the writer cannot map.
pub(super) fn check_source(
    command: &Command,
    report: &Report,
    video: usize,
    audio: &[usize],
    reordered: bool,
    input: &Path,
) -> Result<Checked, Stop> {
    // The Matroska writer refuses an unmappable copied audio description
    // only while writing, which is after the video encoder has run. Ask it
    // first, and keep that refusal: the same error, before any encoder.
    if command.muxer.matroska().is_some() {
        let file = FileSource::open(input).map_err(WriteFailure::from)?;
        if let Err(error) =
            coreav_isobmff_write::mkv_output::copied_audio(&mut BufferedSource::new(file), audio)
        {
            return Err(Stop::from(WriteFailure::Rejected(Failure::Matroska(error))));
        }
    }
    let file = FileSource::open(input).map_err(WriteFailure::from)?;
    let Ok(stream) = coreav_thumbnail::video_stream(
        BufferedSource::new(file),
        &ThumbnailOptions::at(Rational::from_int(0)),
    ) else {
        let start = report.streams.get(video).and_then(Stream::start_pts);
        if !command.encoding.passthrough() && start.is_some_and(|start| start != 0) {
            return Err(Refusal::not_native(
                "a video that does not start at time 0 and whose frames cannot be read, \
                 without -fps_mode passthrough",
            )
            .into());
        }
        // The pipeline reads the stream the same way, and reports its error.
        return Ok(Checked::default());
    };
    if stream.stream_index != video {
        return Err(Refusal::not_native(
            "encoding another video stream than the one with the most pixels",
        )
        .into());
    }
    check_container(command, stream.container, video, audio, input)?;
    let corner_kept = match &stream.stream.config {
        Some(coreav_decode::CodecConfig {
            kind: coreav_decode::ConfigKind::Avcc,
            data,
        }) => crate::ffprobe::video::avc(data, false)
            .is_none_or(|info| info.coded_size.is_none() || info.h264_corner.is_some()),
        _ => true,
    };
    if !corner_kept {
        return Err(Refusal::not_native(
            "an H.264 picture cropped at its left or top edge \
             (ffmpeg's default decode does not apply every such crop)",
        )
        .into());
    }
    if command.experimental {
        let mut source = BufferedSource::new(FileSource::open(input).map_err(WriteFailure::from)?);
        if stream.may_pack_views(&mut source) || may_be_spherical(&mut source, stream.container) {
            return Err(Refusal::not_native(
                "-strict on a video that may be stereo or spherical \
                 (ffmpeg would then write the layout)",
            )
            .into());
        }
    }
    if reordered
        && !command.encoding.passthrough()
        && stream.packets.iter().all(|p| p.dts == Some(p.pts))
    {
        return Err(Refusal::not_native(
            "reordered frames without composition offsets, without -fps_mode passthrough \
             (ffmpeg would take other times for them)",
        )
        .into());
    }
    let mut source = BufferedSource::new(FileSource::open(input).map_err(WriteFailure::from)?);
    let first_decoded = if command.input_seek.is_some() {
        super::frames::encode_start(command, report, &stream, &mut source)
    } else {
        0
    };
    let anew =
        super::frames::limits_anew(command, report, &stream, &mut source, first_decoded, true)?;
    let checked = |numbered, limits_anew| Checked {
        numbered,
        first_decoded,
        limits_anew,
    };
    let late = report.streams.get(video).and_then(Stream::start_pts);
    let even = || {
        let presented = stream.packets.iter().filter(|p| p.presented);
        late.is_none_or(|start| start == 0) && evenly_spaced(presented.map(|p| p.pts).collect())
    };
    let matroska = stream.container == coreav_thumbnail::Container::Matroska;
    let given = command.frames.rate.is_some();
    let chosen = command.beside_mode || command.encoding.mode.numbers();
    if !matroska && !given && !chosen && even() {
        return Ok(checked(None, anew));
    }
    if chosen {
        let (packets, codec) = (&stream.packets, stream.stream.codec);
        let seek = command.input_seek.is_some();
        let end = stream.presentation.and_then(|window| window.end);
        if let Some(reason) =
            unclear_with_a_mode(packets, codec, matroska, given, seek, end, stream.time_base)
        {
            return Err(Refusal::not_native(reason).into());
        }
    }
    let lost = super::frames::lost_at_start(&stream, &mut source);
    let numbered = super::frames::numbered(command, report, &stream, &lost, &anew);
    // Frames after the limit can have times that aren't known.
    let once = || super::frames::numbered(command, report, &stream, &lost, &Default::default());
    let (numbered, anew) = match numbered {
        None if !anew.is_empty() => match once() {
            Some(numbered) => (Some(numbered), Default::default()),
            None => (None, anew),
        },
        numbered => (numbered, anew),
    };
    if let Some(numbered) = &numbered {
        let first = stream.packets.iter().filter(|p| p.presented).map(|p| p.pts);
        let shown_from = stream.presentation.map(|window| window.start);
        let start = report.streams.get(video);
        let start = start.and_then(|s| super::entry_micros(&s.entries, "start_time"));
        let start = start.and_then(|us| Rational::new(us, 1_000_000));
        if !matroska && first.min() < shown_from && start != Some(super::copy_origin(report)) {
            return Err(Refusal::not_native(
                "a video that starts later than its file and inside a frame \
                 (ffmpeg leaves that frame out)",
            )
            .into());
        }
        if !matroska
            && stream.stream.codec == coreav_decode::Codec::Hevc
            && super::frames::may_start_before_a_keyframe(
                &stream.packets,
                command.input_seek.is_some(),
            )
        {
            return Err(Refusal::not_native(
                "H.265 frames that are shown before the keyframe they need \
                 (ffmpeg leaves some of them out)",
            )
            .into());
        }
        let mut file = FileSource::open(input).map_err(WriteFailure::from)?;
        let clear = matroska
            || if given {
                even() || crate::ffprobe::is_fragmented(&mut file).is_ok_and(|is| !is)
            } else {
                crate::ffprobe::listed_rate_is_clear(&mut file, video).unwrap_or(false)
            };
        if !clear {
            return Err(Refusal::not_native(
                "a source whose frames are not evenly spaced and fit no rate clearly, \
                 or are in fragments \
                 (ffmpeg could take another one)",
            )
            .into());
        }
        if (given || chosen)
            && !matroska
            && start
                .is_some_and(|start| super::input_start(report).checked_lt(start).unwrap_or(true))
            && crate::ffprobe::sound_is_read_late(&mut file, video).unwrap_or(true)
        {
            return Err(Refusal::not_native(
                "-fps_mode auto, cfr or vfr, or -r on a video that starts later than sound \
                 without an edit list, beside a long pause (ffmpeg takes another start)",
            )
            .into());
        }
        if !matroska
            && !given
            && !super::frames::rate_is_likely(
                &stream.packets,
                stream.time_base,
                numbered.rate,
                report.listed_rate(video),
            )
        {
            return Err(Refusal::not_native(
                "a source whose rate is far from the distance of its frames \
                 (ffmpeg could take another one)",
            )
            .into());
        }
        return Ok(checked(Some(numbered.clone()), anew));
    }
    if given || chosen {
        return Err(Refusal::not_native(
            "-fps_mode auto, cfr or vfr, or -r on a video whose frames ffmpeg may place \
             at other times, or whose gaps it would fill with very many frames",
        )
        .into());
    }
    let placed = [command.input_until, command.until];
    if matroska
        && (placed.iter().any(Option::is_some)
            || command.input_seek.or(command.seek).is_some()
            || command.input_duration.or(command.duration).is_some()
            || command.frames.limit.is_some())
    {
        return Err(Refusal::not_native(
            "a seek or a limit on a Matroska video of unknown rate, or one that leaves no frame",
        )
        .into());
    }
    if !command.encoding.passthrough() && late.is_some_and(|start| start != 0) {
        return Err(Refusal::not_native(
            "a video of unknown rate that does not start at time 0, without -fps_mode passthrough",
        )
        .into());
    }
    let presented = stream
        .packets
        .iter()
        .filter(|p| p.presented)
        .map(|p| p.pts)
        .collect();
    if !command.encoding.passthrough() && !evenly_spaced(presented) {
        return Err(Refusal::not_native(
            "a source whose frames are not evenly spaced, without -fps_mode passthrough \
             (ffmpeg would move them to times that are not known here)",
        )
        .into());
    }
    Ok(checked(None, anew))
}

/// Encodes `video` and copies `audio` into the command's MP4 output, or
/// encodes the one audio stream with libopus, aac or libmp3lame
/// (`audio_encoder`), or decodes it to PCM (`pcm`).
pub fn write(
    command: &Command,
    report: &Report,
    job: &TranscodeJob,
    encoder: Encoder,
    strict_safe: StrictSafe,
) -> Result<serde_json::Value, Stop> {
    write_inner(
        command,
        report,
        job,
        encoder,
        strict_safe,
        None,
        #[cfg(feature = "native-h264-encoder")]
        None,
    )
}

pub(super) fn write_inner(
    command: &Command,
    report: &Report,
    job: &TranscodeJob,
    encoder: Encoder,
    strict_safe: StrictSafe,
    capture: Option<&Path>,
    #[cfg(feature = "native-h264-encoder")] attempt: Option<super::native_h264::EncodeAttempt>,
) -> Result<serde_json::Value, Stop> {
    let started = Instant::now();
    let mut request = request(command, job, encoder, strict_safe)?;
    let audio = (job.audio.first()).and_then(|&stream| report.streams.get(stream));
    if let (Some(opus), Some(source)) = (request.opus.as_mut(), audio) {
        opus.options = opus_options(command, source)?;
    }
    #[cfg(feature = "native-h264-encoder")]
    if attempt
        .as_ref()
        .is_some_and(|attempt| attempt.native.is_some())
    {
        request.constraints.shape = PixelShape::File;
    }
    if let PixelShape::Stream(Some((h, v))) = request.constraints.shape {
        // FFmpeg reads the terms as signed numbers.
        if h.max(v) > i32::MAX.unsigned_abs() {
            return Err(Refusal::not_native("an encode of a pixel shape past 31 bits").into());
        }
    }
    #[cfg(feature = "native-h264-encoder")]
    let request = Request {
        native_h264: attempt.as_ref().and_then(|attempt| attempt.native),
        time: attempt.map_or(request.time, |attempt| attempt.time),
        ..request
    };
    #[cfg(feature = "input-capture")]
    let request = {
        let mut request = request;
        request.input_capture =
            capture.map(|path| coreav_transcode::capture::Target(path.to_owned()));
        request
    };
    #[cfg(not(feature = "input-capture"))]
    let _ = capture;
    let input = Path::new(&command.input);
    let copied = if job.audio_encoder.is_some() || job.pcm.is_some() {
        &[][..]
    } else {
        &job.audio[..]
    };
    let Checked {
        numbered,
        first_decoded,
        limits_anew,
    } = check_source(command, report, job.video, copied, job.reordered, input)?;
    if numbered.is_some() && job.audio.iter().any(|a| report.unstarted.contains(a)) {
        return Err(Refusal::not_native("a sound track without packets").into());
    }
    if numbered.is_some()
        && (command.beside_mode || command.encoding.mode.numbers())
        && !job.audio.is_empty()
        && seeks_before_the_video(command, report, job.video)
    {
        return Err(Refusal::not_native(
            "-fps_mode auto, cfr or vfr with -ss before -i and sound that starts before the video \
             (ffmpeg leaves that sound out)",
        )
        .into());
    }
    if numbered.is_some()
        && command.frames.limit.is_some()
        && job.audio_encoder.is_some()
        && super::format_name(report).is_some_and(|name| name.contains("mp4"))
    {
        return Err(Refusal::not_native(
            "-frames:v with encoded sound beside video whose frames are not evenly spaced \
             (ffmpeg can end the sound earlier)",
        )
        .into());
    }
    if numbered.is_some()
        && (job.audio_encoder.is_some() || job.pcm.is_some())
        && super::input_start(report) != super::copy_origin(report)
    {
        return Err(Refusal::not_native(
            "encoded sound of an input that starts later than its chapter, subtitle or data track",
        )
        .into());
    }
    let this = std::env::current_exe()
        .map_err(|_| Refusal::not_native("encoding without the path of the running program"))?;
    let path = PathBuf::from(&command.output);
    let placement = super::check_output(command, &path)?;
    let request = Request {
        pcm: job
            .pcm
            .as_ref()
            .map(|plan| super::raw_audio::spool(command, plan, &path))
            .transpose()?,
        origin_us: match numbered {
            None if command.encoding.passthrough() => super::late_start(report),
            _ => 0,
        },
        audio_start: audio
            .filter(|_| job.audio_encoder.is_some())
            .and_then(|audio| super::delay(report, audio)),
        numbered,
        first_decoded,
        limits_anew,
        ..request
    };
    let write = |out: &mut dyn std::io::Write| {
        let file = FileSource::open(input).map_err(WriteFailure::from)?;
        let source = BufferedSource::new(file);
        let summary = transcode::run(&request, Some(&this), source, &path, out)?;
        if let coreav_transcode::Remuxed::OutputMatroska(written) = &summary.remux {
            command.replaced_texts.set(written.replaced_texts);
            let incomplete = job.source_tags.as_ref().is_some_and(|tags| tags.incomplete);
            if written.left_out > 0 || incomplete {
                command.lacks.add(super::LEFT_OUT);
            }
        }
        let document = transcode::document(&summary);
        Ok(match &summary.remux {
            coreav_transcode::Remuxed::Matroska(written) => {
                let tags = job.source_tags.as_ref();
                let incomplete = tags.is_some_and(|tags| tags.incomplete);
                super::note_missing_tags(command, incomplete, written.left_out_tags);
                command.replaced_texts.set(written.replaced_texts);
                document
            }
            coreav_transcode::Remuxed::Mp4(written) => {
                let document = super::with_uncopied(document, &written.uncopied_metadata);
                super::with_too_large(document, written.metadata_too_large)
            }
            _ => document,
        })
    };
    match job.pace {
        None => output::to_file(&path, placement, write),
        Some(pace) => output::to_file_at(&path, placement, started + pace, write),
    }
    .map_err(|failure| match failed(failure, job.audio_encoder) {
        // FFmpeg starts at any keyframe, conceals what it cannot decode and
        // writes the file.
        Stop::Failed(failure)
            if (request.start.is_some() || request.limit.is_some()) && !failure.is_io() =>
        {
            super::handed_over(
                "a seek or limit in a source the transcode pipeline fails on",
                "a seek or limit",
                failure,
            )
        }
        // x264 refuses the times of some rates, which FFmpeg gives it as
        // numbers of a rate.
        Stop::Failed(failure) if request.numbered.is_some() && !failure.is_io() => {
            super::handed_over(
                "unevenly spaced video the transcode pipeline fails on",
                "video whose frames are not evenly spaced",
                failure,
            )
        }
        stop => stop,
    })
}

pub(super) fn failed(failure: WriteFailure, audio_encoder: Option<AudioEncoder>) -> Stop {
    match failure {
        WriteFailure::Rejected(Failure::StrictSafe(message)) => {
            Stop::Refused(refused_strict(message))
        }
        WriteFailure::Rejected(Failure::Unsupported(what)) => {
            Stop::Refused(Refusal::NotNative(NotNative {
                reason: Reason::Property("a source the transcode pipeline does not take"),
                message: format!("not supported by coreav ffmpeg: {what}"),
            }))
        }
        WriteFailure::Rejected(Failure::Decode(object))
            if object.get("kind").and_then(serde_json::Value::as_str)
                == Some("unsupported_feature") =>
        {
            let message = object
                .get("message")
                .and_then(serde_json::Value::as_str)
                .unwrap_or_default();
            Stop::Refused(Refusal::NotNative(NotNative {
                reason: Reason::Property(match audio_encoder {
                    Some(AudioEncoder::Aac) => "an audio stream the AAC encode does not take",
                    Some(AudioEncoder::Libmp3lame) => {
                        "an audio stream the MP3 encode does not take"
                    }
                    _ => "an audio stream the Opus encode does not take",
                }),
                message: format!("not supported by coreav ffmpeg: the audio stream: {message}"),
            }))
        }
        WriteFailure::Rejected(Failure::VideoDecode(e))
            if matches!(
                e.kind,
                coreav_decode::ErrorKind::Unsupported | coreav_decode::ErrorKind::CodecNotAllowed
            ) =>
        {
            Stop::Refused(Refusal::NotNative(NotNative {
                reason: Reason::Property("a video stream no decoder of this build takes"),
                message: format!("not supported by coreav ffmpeg: decoding: {e}"),
            }))
        }
        other => other.into(),
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, clippy::panic)]

    use super::*;
    use crate::test_isobmff::{aac_entry, audio_entry, av_movie_with};

    #[test]
    fn levels_are_read_in_the_three_forms_of_ffmpeg() {
        let read = ["3", "3.0", "30", "4.1", "41", "6.2"].map(h264_level);
        assert_eq!(read, [30, 30, 30, 41, 41, 62].map(Some));
        for text in ["", "7", "3.3", "4.10", "1b", "-3", ".4", "041.", "3,0"] {
            assert_eq!(h264_level(text), None, "{text}");
        }
    }

    #[test]
    fn a_named_mode_is_left_to_ffmpeg_where_its_rate_or_start_is_unclear() {
        use coreav_decode::Codec;
        let judged = |times: &[i64], hidden: usize, codec, matroska, given, duration, end| {
            let packet = |(at, &pts)| coreav_thumbnail::StreamPacket {
                offset: 0,
                size: 0,
                pts,
                time: None,
                dts: None,
                duration,
                keyframe: at == 0,
                presented: at >= hidden,
            };
            let packets: Vec<_> = times.iter().enumerate().map(packet).collect();
            let clock = Rational::new(1, 1000).unwrap();
            unclear_with_a_mode(&packets, codec, matroska, given, false, end, clock).is_some()
        };
        let judge = |times: &[i64], hidden, codec, matroska, given| {
            judged(times, hidden, codec, matroska, given, None, None)
        };
        let (even, uneven) = ([0, 20, 40, 60, 80], [0, 10, 20, 60, 80]);
        for codec in [Codec::H264, Codec::Hevc] {
            assert!(!judge(&even, 2, codec, false, false));
            assert!(!judge(&uneven, 0, codec, false, false));
            assert!(judge(&uneven, 2, codec, false, false));
            assert!(!judge(&uneven, 2, codec, false, true));
        }
        for (pause, far) in [(5000, false), (5001, true)] {
            let times = [0, 20, 20 + pause, 40 + pause];
            assert_eq!(judge(&times, 0, Codec::H264, false, false), far);
            assert!(!judge(&times, 0, Codec::H264, false, true));
            assert!(!judge(&times, 0, Codec::H264, true, false));
            let late = |n: i64| n * 20 + if n < 150 { 0 } else { pause - 20 };
            let times: Vec<_> = (0..300).map(late).collect();
            assert_eq!(judge(&times, 0, Codec::H264, false, false), far);
        }
        let (three, four) = (&even[..3], &even[..4]);
        for codec in [Codec::Hevc, Codec::Vp9] {
            assert!(judge(three, 0, codec, true, false));
            assert!(!judge(four, 0, codec, true, false));
            assert!(!judge(three, 0, codec, false, false));
        }
        assert!(!judge(three, 0, Codec::H264, true, false));
        for given in [false, true] {
            let ends = |duration, end| {
                judged(
                    &even,
                    0,
                    Codec::H264,
                    false,
                    given,
                    Some(duration),
                    Some(end),
                )
            };
            assert!(ends(20, 81));
            assert!(!ends(20, 80));
            assert!(!ends(20, 82));
            assert!(!ends(1, 81));
        }
        let cut = [60, 20, 40, 80, 100];
        assert!(judge(&cut, 0, Codec::Hevc, true, false));
        assert!(!judge(&cut, 0, Codec::H264, true, false));
    }

    #[test]
    fn layout_boxes_are_found_outside_the_media_data() {
        use coreav_thumbnail::Container;
        let atom = |kind: &[u8; 4], body: &[u8]| {
            let size = u32::try_from(body.len() + 8).unwrap();
            [&size.to_be_bytes()[..], kind, body].concat()
        };
        let refused = |parts: &[Vec<u8>]| {
            let bytes = parts.concat();
            may_be_spherical(
                &mut coreav_isobmff::SliceSource::new(&bytes),
                Container::Mp4,
            )
        };
        let (ftyp, mdat) = (atom(b"ftyp", b"isom"), atom(b"mdat", b"uuid st3d"));
        let moov = |body: &[u8]| atom(b"moov", &atom(b"udta", body));
        assert!(!refused(&[ftyp.clone(), mdat.clone(), moov(b"")]));
        for kind in LAYOUT_BOXES {
            let extra = atom(kind, b"");
            assert!(refused(&[
                ftyp.clone(),
                moov(b""),
                mdat.clone(),
                extra.clone()
            ]));
            assert!(refused(&[ftyp.clone(), moov(&extra), mdat.clone()]));
            assert!(refused(&[ftyp.clone(), moov(b""), atom(b"free", &extra)]));
        }
        assert!(refused(&[ftyp.clone(), moov(b""), vec![0, 0, 1, 0]]));
        let most = usize::try_from(coreav_isobmff::Limits::default().max_movie_bytes).unwrap();
        assert!(refused(&[ftyp, moov(b""), atom(b"free", &vec![0; most])]));
    }

    fn geometry(options: &[&str]) -> Result<Request, Refusal> {
        let mut line = vec!["-i", "in.mp4", "-an", "-c:v", "libx264"];
        line.extend_from_slice(options);
        line.push("out.mp4");
        let line: Vec<_> = line.into_iter().map(String::from).collect();
        let command = super::super::args::parse(&line).unwrap();
        let mut video = job(AudioEncoder::Aac);
        video.audio.clear();
        video.audio_encoder = None;
        request(
            &command,
            &video,
            StrictSafe::new(false).encoder("auto", None).unwrap(),
            StrictSafe::new(false),
        )
    }

    #[test]
    fn literal_crop_and_existing_scale_requests() {
        let crop = geometry(&["-vf", "crop=32:24:0:0"]).unwrap();
        assert_eq!(
            crop.crop,
            Some(Rect {
                x: 0,
                y: 0,
                width: 32,
                height: 24
            })
        );
        assert_eq!(crop.scale, None);
        for options in [vec!["-vf", "scale=32:24"], vec!["-s", "32x24"]] {
            let request = geometry(&options).unwrap();
            assert_eq!(request.crop, None);
            assert_eq!(request.scale, Some(transcode::scale("32:24").unwrap()));
        }
        for option in ["-vf", "-filter:v"] {
            for first in ["scale=16:16", "crop=16:16:0:0"] {
                let scaled = geometry(&[option, first, option, "scale=32:24"]).unwrap();
                assert_eq!(scaled.crop, None);
                assert_eq!(scaled.scale, Some(transcode::scale("32:24").unwrap()));
                let cropped = geometry(&[option, first, option, "crop=32:24:16:8"]).unwrap();
                assert_eq!(cropped.scale, None);
                assert_eq!(cropped.crop, literal_crop("32:24:16:8"));
            }
        }
    }

    fn crop_refused(value: &str) {
        match geometry(&["-vf", value]) {
            Err(Refusal::NotNative(refusal)) => {
                assert_eq!(
                    refusal.reason,
                    Reason::Option("-vf".into(), Some(value.into()))
                );
                assert_eq!(
                    refusal.message,
                    format!(
                        "'-vf {value}' is not supported: of the crops only crop=W:H:X:Y in even pixels is native"
                    )
                );
            }
            other => panic!("{value}: {other:?}"),
        }
    }

    #[test]
    fn crop_expressions_are_refused() {
        for value in [
            "crop=iw/2:24:0:0",
            "crop=32:ih/2:0:0",
            "crop=32:24:(iw-ow)/2:0",
            "crop=w=32:h=24:x=0:y=0",
        ] {
            crop_refused(value);
        }
    }

    #[test]
    fn crop_filter_chains_are_refused() {
        for value in [
            "crop=32:24:0:0,scale=16:16",
            "crop=32:24:0:0,hflip",
            "crop=32:24:0:0;crop=16:16:0:0",
        ] {
            crop_refused(value);
        }
        assert!(geometry(&["-vf", "scale=32:24,crop=16:16:0:0"]).is_err());
    }

    #[test]
    fn crop_beside_size_is_refused() {
        match geometry(&["-vf", "crop=32:24:0:0", "-s", "16x16"]) {
            Err(Refusal::NotNative(refusal)) => assert_eq!(
                refusal.message,
                "'-s 16x16' is not supported: a size beside -vf is not native"
            ),
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn odd_crop_dimensions_are_refused() {
        for value in ["crop=31:24:0:0", "crop=32:23:0:0"] {
            crop_refused(value);
        }
    }

    #[test]
    fn odd_crop_offsets_are_refused() {
        for value in ["crop=32:24:1:0", "crop=32:24:0:1"] {
            crop_refused(value);
        }
    }

    #[test]
    fn crop_fields_are_literal_and_bounded() {
        for value in [
            "crop=32:24",
            "crop=32:24:0:0:0",
            "crop=0:24:0:0",
            "crop=32:0:0:0",
            "crop=-2:24:0:0",
            "crop=+32:24:0:0",
            "crop=32.0:24:0:0",
            "crop=16386:24:0:0",
            "crop=32:24:4294967294:0",
            "crop=32:24: 0:0",
            "crop=３２:24:0:0",
        ] {
            crop_refused(value);
        }
        assert!(literal_crop("16384:16384:99998:99998").is_some());
    }

    /// Copied MP4 audio other than AAC, MP3 or Opus is refused before the
    /// encode.
    #[test]
    fn copied_audio_the_mp4_writer_does_not_take_is_refused() {
        let dir = std::env::temp_dir().join(format!("coreav-encode-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let args = ["-i", "in.mp4", "-c:v", "libx264", "-c:a", "copy", "out.mp4"].map(String::from);
        let command = super::super::args::parse(&args).unwrap();
        for (name, entry, taken) in [
            ("aac", aac_entry(), true),
            ("flac", audio_entry(b"fLaC"), false),
            ("alac", audio_entry(b"alac"), false),
            ("ac3", audio_entry(b"ac-3"), false),
            ("pcm", audio_entry(b"sowt"), false),
        ] {
            let path = dir.join(format!("{name}.mp4"));
            std::fs::write(&path, av_movie_with(entry, false)).unwrap();
            let checked =
                check_container(&command, coreav_thumbnail::Container::Mp4, 0, &[1], &path);
            match checked {
                Ok(()) => assert!(taken, "{name}: taken"),
                Err(Stop::Refused(Refusal::NotNative(refusal))) => {
                    assert!(!taken, "{name}: {}", refusal.message);
                    assert!(
                        refusal.message.contains(NOT_COPIED),
                        "{name}: {}",
                        refusal.message
                    );
                }
                Err(_) => panic!("{name}: neither taken nor refused"),
            }
        }
        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// Copied ISO PCM into Matroska is the writer's mapping refusal, raised
    /// from the preflight rather than after an encode.
    #[test]
    fn unmapped_copied_audio_is_refused_before_matroska_encode() {
        let dir = std::env::temp_dir().join(format!("coreav-encode-mkv-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("pcm.mp4");
        std::fs::write(&path, av_movie_with(audio_entry(b"sowt"), false)).unwrap();
        let args = ["-i", "in.mp4", "-c:v", "libx264", "-c:a", "copy", "out.mkv"].map(String::from);
        let command = super::super::args::parse(&args).unwrap();
        let checked = check_source(&command, &Report::default(), 0, &[1], false, &path);
        match checked {
            Err(Stop::Refused(Refusal::NotNative(refusal))) => {
                assert!(
                    refusal
                        .message
                        .contains("an ISO codec without a Matroska mapping"),
                    "{}",
                    refusal.message
                );
            }
            Ok(_) => panic!("expected a refusal before encode"),
            Err(_) => panic!("expected the writer's mapping refusal"),
        }
        std::fs::remove_dir_all(&dir).unwrap();
    }

    fn job(audio_encoder: AudioEncoder) -> TranscodeJob {
        TranscodeJob {
            video: 0,
            audio: vec![1],
            audio_encoder: Some(audio_encoder),
            pcm: None,
            shape: None,
            frame_size: None,
            asked_size: None,
            reordered: false,
            left_out_covers: Vec::new(),
            chapters: coreav_isobmff_write::Chapters::default(),
            flv_tags: None,
            source_tags: None,
            pace: None,
        }
    }

    /// `-b:a` with `-c:a aac`: the AAC request's bit rate, 16k to 512k
    /// bits a second; the encoder's default without it.
    #[test]
    fn aac_lines_request_aac_at_their_bit_rate() {
        let encoder = StrictSafe::new(false).encoder("auto", None).unwrap();
        let request = |rate: Option<&str>, audio_encoder| {
            let mut line = vec!["-i", "in.mkv", "-c:v", "libx264", "-c:a", "aac"];
            line.extend(rate.iter().flat_map(|r| ["-b:a", *r]));
            line.push("out.mp4");
            let line: Vec<String> = line.into_iter().map(String::from).collect();
            let command = super::super::args::parse(&line).unwrap();
            super::request(
                &command,
                &job(audio_encoder),
                encoder,
                StrictSafe::new(false),
            )
        };
        for (rate, bits) in [
            (None, None),
            (Some("96k"), Some(96_000)),
            (Some("16k"), Some(16_000)),
            (Some("512k"), Some(512_000)),
            (Some("128000"), Some(128_000)),
        ] {
            let made = request(rate, AudioEncoder::Aac).unwrap();
            assert_eq!(
                made.aac,
                Some(transcode::AacRequest {
                    stream: Some(1),
                    bitrate: bits
                }),
                "{rate:?}"
            );
            assert_eq!(made.opus, None, "{rate:?}");
        }
        for rate in ["8k", "15999", "513k", "1M", "fast"] {
            match request(Some(rate), AudioEncoder::Aac) {
                Err(Refusal::NotNative(refusal)) => {
                    assert_eq!(
                        refusal.reason,
                        Reason::Option("-b:a".to_owned(), Some(rate.to_owned()))
                    );
                    assert!(refusal.message.contains("16k to 512k"), "{rate}");
                }
                other => panic!("{rate}: {other:?}"),
            }
        }
        // libopus keeps its own range.
        assert!(request(Some("4k"), AudioEncoder::Libopus).is_err());
        assert_eq!(
            request(Some("6k"), AudioEncoder::Libopus).unwrap().opus,
            Some(transcode::OpusRequest {
                stream: Some(1),
                bitrate: Some(6_000),
                options: OpusOptions {
                    surround: true,
                    ..OpusOptions::default()
                },
            })
        );
    }

    /// Strict-safe mode refuses every `-c:a aac` line before the input is
    /// read: its encoder is the `ffmpeg` program.
    #[test]
    fn strict_safe_mode_refuses_aac_lines() {
        for line in [
            "-i in.mkv -c:v libx264 -c:a aac out.mp4",
            "-i in.mkv -c:v copy -acodec aac out.mp4",
        ] {
            let line: Vec<String> = line.split(' ').map(String::from).collect();
            let command = super::super::args::parse(&line).unwrap();
            match preflight(&command, StrictSafe::new(true)) {
                Err(Refusal::NotNative(refusal)) => {
                    assert_eq!(
                        refusal.reason,
                        Reason::Property(
                            "encoding audio with aac in strict-safe mode (its encoder is the ffmpeg program)"
                        )
                    );
                    assert!(
                        refusal.message.contains("use -c:a copy or libopus"),
                        "{}",
                        refusal.message
                    );
                }
                other => panic!("{line:?}: {other:?}"),
            }
        }
    }

    #[test]
    fn strict_safe_mode_checks_resolved_aac_before_selecting_video_encoder() {
        let refusal = encoder(&job(AudioEncoder::Aac), StrictSafe::new(true)).unwrap_err();
        assert!(
            matches!(refusal, Refusal::NotNative(refusal) if refusal.reason == Reason::Property(
                "encoding audio with aac in strict-safe mode (its encoder is the ffmpeg program)"
            ))
        );
    }

    #[test]
    fn all_audio_encoders_follow_the_strict_safe_policy() {
        for encoder in [
            AudioEncoder::Aac,
            AudioEncoder::Libmp3lame,
            AudioEncoder::Libopus,
        ] {
            assert!(authorize_audio(encoder, StrictSafe::new(false)).is_ok());
            assert_eq!(
                authorize_audio(encoder, StrictSafe::new(true)).is_ok(),
                encoder == AudioEncoder::Libopus && coreav_worker::enforces_memory_limit(),
                "{encoder:?}"
            );
        }
    }

    #[test]
    fn bit_rates_are_read_as_libx264_receives_them() {
        for (text, k) in [
            ("1M", Some(1_000)),
            ("1500k", Some(1_500)),
            ("1.5M", Some(1_500)),
            ("1234567", Some(1_234)),
            ("1001", Some(1)),
            ("999", Some(0)),
            ("2.5k", Some(2)),
            ("", None),
            ("k", None),
            ("1e6", None),
            ("-1M", None),
        ] {
            assert_eq!(kbps(text), k, "{text}");
        }
    }

    #[test]
    fn spacing_is_judged_on_sorted_times() {
        assert!(evenly_spaced(vec![0, 2, 1, 3]));
        assert!(evenly_spaced(vec![5]));
        assert!(!evenly_spaced(vec![0, 1, 3]));
    }

    #[test]
    fn repeated_times_are_not_evenly_spaced() {
        assert!(!evenly_spaced(vec![0, 0, 40, 80]));
        assert!(!evenly_spaced(vec![0, 40, 40, 80]));
        assert!(!evenly_spaced(vec![7, 7]));
    }
}
