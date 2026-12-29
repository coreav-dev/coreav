//! Explicit native encoding preference with unchanged external fallback arguments.

use coreav_transcode::TimeLimit;
use coreav_transcode::native_h264::{NativeH264, RateMode};
use std::num::NonZeroU32;

use super::args::{Codec, Command, Demuxer, Muxer, Spec};
use super::{Refusal, Stop};
use crate::ffprobe::{Report, args::Kind2, model::Value};
use crate::strict_safe::StrictSafe;

#[derive(Clone)]
/// An encode attempt within the original opt-in command's time budget.
pub struct EncodeAttempt {
    /// Native encoding, or the existing encoder on retry.
    pub native: Option<NativeH264>,
    /// The same clock for both attempts.
    pub time: TimeLimit,
}

fn candidate(args: &[String]) -> Option<(Command, NativeH264)> {
    let (command, options) = super::args::native_h264(args).ok()?;
    let encoding = &command.encoding;
    if !command.more_inputs.is_empty()
        || command.hls.is_some()
        || matches!(
            command.demuxer,
            Some(Demuxer::RawVideo(_) | Demuxer::PngFiles(_))
        )
        || !matches!(command.muxer, Muxer::Mp4 | Muxer::Matroska)
        || !command.codecs.iter().any(|(spec, codec)| {
            *codec == Codec::Libx264 && matches!(spec, Spec::Kind(Kind2::Video, None | Some(0)))
        })
        || encoding.bitrate.is_some()
        || encoding.preset.is_some()
        || encoding.profile.is_some()
        || encoding.level.is_some()
        || encoding.filter.is_some()
        || encoding.size.is_some()
        || command.frames.rate.is_some()
        || encoding
            .pixel_format
            .as_deref()
            .is_some_and(|s| s != "yuv420p")
    {
        return None;
    }
    let quality = |text: &str| text.parse::<u8>().ok().filter(|q| (10..=51).contains(q));
    let rate = match (encoding.crf.as_deref(), options.qp.as_deref()) {
        (None, None) => RateMode::Crf(23),
        (Some(text), None) => RateMode::Crf(quality(text)?),
        (None, Some(text)) => RateMode::FixedQp(quality(text)?),
        (Some(_), Some(_)) => return None,
    };
    let idr_interval = match encoding.gop.as_deref() {
        None => NativeH264::DEFAULT_IDR_INTERVAL,
        Some(text) => gop(text)?,
    };
    Some((command, NativeH264 { rate, idr_interval }))
}

/// The `-g` values the existing encoder takes, except 0, which keeps it.
fn gop(text: &str) -> Option<NonZeroU32> {
    let length = text.parse::<NonZeroU32>().ok()?;
    super::encode::keyint(text).map(|_| length)
}

pub(super) fn source(report: &Report, index: usize) -> bool {
    let Some(stream) = report.streams.get(index) else {
        return false;
    };
    let field = |name| {
        stream
            .entries
            .iter()
            .find_map(|(k, v)| (*k == name).then_some(v))
    };
    let dimension = |name, max| matches!(field(name), Some(Value::Int(n)) if (16..=max).contains(n) && n % 2 == 0);
    matches!(field("field_order"), Some(Value::Str(s)) if s == "progressive")
        && matches!(field("pix_fmt"), Some(Value::Str(s)) if s == "yuv420p")
        && dimension("width", 1920)
        && dimension("height", 1080)
        && stream.r_frame_rate().is_some()
}

/// Tries the opt-in encoder without changing the command used on fallback.
pub fn run(
    args: &[String],
    strict_safe: StrictSafe,
    time: TimeLimit,
) -> Result<Option<serde_json::Value>, Stop> {
    if strict_safe.on() {
        return Ok(None);
    }
    let Some((command, native)) = candidate(args) else {
        return Ok(None);
    };
    let attempt = EncodeAttempt {
        native: Some(native),
        time,
    };
    let filtered = command.aac_filter;
    match super::run_command(command, strict_safe, None, None, None, Some(attempt))
        .map_err(|stop| super::filtered_join(filtered, stop))
    {
        Ok(value) => Ok(Some(value)),
        Err(Stop::Refused(Refusal::NotNative(_))) => Ok(None),
        Err(error) => Err(error),
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, clippy::panic)]

    use super::*;

    #[test]
    fn an_expired_retry_with_a_limit_stays_a_timeout() {
        let dir = std::env::temp_dir().join(format!("coreav-trimmed-retry-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let (input, output) = (dir.join("in.mp4"), dir.join("out.mp4"));
        let movie = crate::test_isobmff::av_movie_with(crate::test_isobmff::aac_entry(), false);
        std::fs::write(&input, movie).unwrap();
        let (input, output) = (input.display().to_string(), output.display().to_string());
        let args = [
            "-i", &input, "-an", "-c:v", "libx264", "-t", "1", "-y", &output,
        ];
        let time = TimeLimit::progress(std::time::Duration::ZERO).unwrap();
        let attempt = EncodeAttempt { native: None, time };
        let args = args.map(str::to_owned);
        let result = super::super::run_attempt(&args, StrictSafe::new(false), attempt);
        assert_eq!(std::fs::read_dir(&dir).unwrap().count(), 1);
        std::fs::remove_dir_all(dir).unwrap();
        match result {
            Err(Stop::Failed(failure)) => assert_eq!(failure.to_json()["limit"], "timeout"),
            Err(Stop::Refused(Refusal::NotNative(reason))) => panic!("{}", reason.message),
            _ => panic!("no timeout"),
        }
    }

    #[test]
    fn expired_external_retry_keeps_destination_and_removes_staging() {
        let dir = std::env::temp_dir().join(format!("coreav-native-retry-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let input = dir.join("in.mp4");
        let output = dir.join("out.mp4");
        std::fs::write(
            &input,
            crate::test_isobmff::av_movie_with(crate::test_isobmff::aac_entry(), false),
        )
        .unwrap();
        std::fs::write(&output, b"keep destination").unwrap();
        let mut args = args("-y");
        for arg in &mut args {
            if arg == "in.mp4" {
                *arg = input.to_string_lossy().into_owned();
            } else if arg == "out.mp4" {
                *arg = output.to_string_lossy().into_owned();
            }
        }
        let result = super::super::run_attempt(
            &args,
            StrictSafe::new(false),
            EncodeAttempt {
                native: None,
                time: std::time::Instant::now().into(),
            },
        );
        match result {
            Err(Stop::Failed(failure)) => assert_eq!(failure.to_json()["limit"], "timeout"),
            _ => panic!("the expired external retry must fail with timeout"),
        }
        assert_eq!(std::fs::read(&output).unwrap(), b"keep destination");
        assert_eq!(std::fs::read_dir(&dir).unwrap().count(), 2);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn source_admission_requires_known_progressive_geometry_and_clock() {
        let mut report = Report::default();
        report.streams.push(crate::ffprobe::Stream {
            kind: crate::ffprobe::StreamKind::Video,
            attached_pic: false,
            entries: vec![
                ("width", Value::Int(1920)),
                ("height", Value::Int(1080)),
                ("field_order", Value::Str("progressive".into())),
                ("pix_fmt", Value::Str("yuv420p".into())),
                ("r_frame_rate", Value::Str("30/1".into())),
            ],
            disposition: Vec::new(),
            tags: Vec::new(),
            side_data: Vec::new(),
        });
        assert!(source(&report, 0));
        assert!(!source(&report, 1));
        for (name, value) in [
            ("width", Value::Int(1922)),
            ("height", Value::Int(1082)),
            ("width", Value::Int(14)),
            ("width", Value::Int(17)),
            ("field_order", Value::Str("tt".into())),
            ("field_order", Value::Na),
            ("pix_fmt", Value::Str("yuv420p10le".into())),
            ("pix_fmt", Value::Str("yuv444p".into())),
            ("r_frame_rate", Value::Str("0/0".into())),
        ] {
            let mut changed = report.clone();
            if let Some(stream) = changed.streams.first_mut() {
                for (key, field) in &mut stream.entries {
                    if *key == name {
                        *field = value.clone();
                    }
                }
            }
            assert!(!source(&changed, 0), "{name}: {value:?}");
        }
        for rate in ["25/1", "24000/1001", "30000/1001", "1000/33"] {
            let mut changed = report.clone();
            if let Some(stream) = changed.streams.first_mut() {
                for (name, field) in &mut stream.entries {
                    if *name == "r_frame_rate" {
                        *field = Value::Str(rate.into());
                    }
                }
            }
            assert!(source(&changed, 0), "{rate}");
        }
    }

    fn args(extra: &str) -> Vec<String> {
        format!("-i in.mp4 -an -c:v libx264 {extra} out.mp4")
            .split_whitespace()
            .map(str::to_owned)
            .collect()
    }

    #[test]
    fn integer_quality_modes_map_without_rounding() {
        for q in 10..=51 {
            assert_eq!(
                candidate(&args(&format!("-crf {q}"))).map(|(_, n)| n.rate),
                Some(RateMode::Crf(q))
            );
            assert_eq!(
                candidate(&args(&format!("-qp {q}"))).map(|(_, n)| n.rate),
                Some(RateMode::FixedQp(q))
            );
        }
        assert_eq!(
            candidate(&args("")).map(|(_, n)| n.rate),
            Some(RateMode::Crf(23))
        );
    }

    #[test]
    fn gop_sets_the_idr_interval_and_its_absence_keeps_libx264s_default() {
        let interval = |extra: &str| candidate(&args(extra)).map(|(_, n)| n.idr_interval.get());
        assert_eq!(interval(""), Some(250));
        assert_eq!(NativeH264::DEFAULT_IDR_INTERVAL.get(), 250);
        for g in [1, 2, 3, 12, 250, 251, 100_000, i32::MAX as u32] {
            assert_eq!(interval(&format!("-g {g}")), Some(g), "{g}");
            assert_eq!(interval(&format!("-crf 20 -g {g}")), Some(g), "{g}");
        }
        assert_eq!(interval("-g 12 -g 30"), Some(30));
        assert_eq!(interval("-g 012"), Some(12));
        for line in [
            "-g 12 -i in.mp4 -an -c:v libx264 out.mp4",
            "-i in.mp4 -an -c:v libx264 out.mp4 -g 12",
            "-i in.mp4 -an -c:v libx264 -g 12 a.mp4 b.mp4",
        ] {
            let args: Vec<String> = line.split_whitespace().map(str::to_owned).collect();
            assert!(candidate(&args).is_none(), "{line}");
        }
        let command = super::super::args::parse(&args("-g 12")).unwrap();
        assert_eq!(command.encoding.gop.as_deref(), Some("12"));
        assert!(super::super::args::parse(&args("-qp 23")).is_err());
    }

    #[test]
    fn matroska_selection_keeps_arguments_and_excludes_webm() {
        for suffix in ["out.mp4", "out.mkv", "-f matroska out.bin"] {
            let args: Vec<String> = format!("-i in.mp4 -an -c:v libx264 -crf 23 {suffix}")
                .split_whitespace()
                .map(str::to_owned)
                .collect();
            let before = args.clone();
            assert!(candidate(&args).is_some(), "{suffix}");
            assert_eq!(args, before);
        }
        let webm: Vec<String> = "-i in.mp4 -an -c:v libx264 out.webm"
            .split_whitespace()
            .map(str::to_owned)
            .collect();
        assert!(candidate(&webm).is_none());
    }

    #[test]
    fn unsupported_controls_keep_the_existing_command() {
        for option in [
            "-profile:v high",
            "-profile:v baseline",
            "-bf 1",
            "-b:v 1M",
            "-maxrate 1M",
            "-bufsize 2M",
            "-x264-params cabac=1",
            "-x264opts bframes=1",
            "-tune film",
            "-g 0",
            "-g -1",
            "-g 12.5",
            "-g 1e2",
            "-g +12",
            "-g 2147483648",
            "-g:v 12",
            "-g 12 -keyint_min 12",
            "-level 4.1",
            "-r 25",
            "-preset medium",
            "-pix_fmt yuv420p10le",
            "-pix_fmt yuv444p",
            "-crf 9",
            "-crf 52",
            "-crf 23.5",
            "-qp 0",
            "-qp 52",
            "-qp 23.5",
            "-crf 23 -qp 24",
            "-vf scale=32:32",
            "-s 32x32",
            "-pass 1",
            "-b_strategy 1",
            "-refs 2",
            "-flags +ildct",
            "-force_key_frames 0",
        ] {
            let original = args(option);
            let before = original.clone();
            assert!(candidate(&original).is_none(), "{option}");
            assert_eq!(original, before);
        }
    }

    #[test]
    fn qp_tokens_belong_to_their_option_or_filename() {
        for line in [
            "-i in.mp4 -c:v -qp out.mp4",
            "-qp 23 -i in.mp4 -an -c:v libx264 out.mp4",
            "-i in.mp4 -an -c:v libx264 out.mp4 -qp 23",
        ] {
            let args: Vec<String> = line.split_whitespace().map(str::to_owned).collect();
            assert!(candidate(&args).is_none(), "{line}");
        }
        let named: Vec<String> = "-i -qp -an -c:v libx264 out.mp4"
            .split_whitespace()
            .map(str::to_owned)
            .collect();
        assert!(candidate(&named).is_some_and(
            |(command, native)| command.input == "-qp" && native.rate == RateMode::Crf(23)
        ));
        assert!(super::super::args::parse(&args("-qp 23")).is_err());
    }
}
